//! A change's thread stamp: what makes one an entry the server can write, what the store must
//! hold for it, the entry it writes, and the trailers it puts on the commit ([`crate::ledger`]).

use anyhow::Result;
use chrono::Utc;

use crate::context::Context;
use crate::ledger::{self, Entry, Outcome, ENTRY_VERSION};
use crate::protocol::{Committed, Finding, ThreadStamp};
use crate::redact::credentials_in;
use crate::store::Store;
use crate::unit::Held;
use crate::windows::WindowId;

/// What a stamp with no puts covers: the window it names, or, for a release, the newest window
/// of the thread's stored messages, which the server reads.
pub(super) enum Covers {
    Window(String),
    Newest,
}

/// A `written` stamp on a change that puts or deletes, with the window it covers. The window is
/// taken out of the stamp, so only this holds it.
pub(super) struct Stamped {
    pub(super) stamp: ThreadStamp,
    pub(super) covered_through: String,
}

/// A stamp checked to be an entry the server can write.
pub(super) enum Checked {
    /// On a change that puts or deletes: written once the change commits.
    Written(Stamped),
    /// On a change with no puts: written at once, once the store agrees.
    Recorded(ThreadStamp, Covers),
}

/// Why the store refuses a stamp with no puts, or why it was not written.
pub(super) enum Contradicted {
    /// The caller's mistake: a thread the store holds no message of, or a window after its
    /// newest stored one. Answered 400.
    Caller(String),
    /// A release that read the thread before messages arrived. Answered 409.
    Stale(String),
    /// This copy lost the write lease before it wrote. Answered 503.
    Unheld(String),
}

/// The stamp's fields that go into the commit and the ledger, by name.
fn fields(stamp: &ThreadStamp) -> [(&'static str, Option<&str>); 5] {
    [
        ("key", Some(stamp.key.as_str())),
        ("version", Some(stamp.version.as_str())),
        ("extractor", Some(stamp.extractor.as_str())),
        ("reason", stamp.reason.as_deref()),
        ("covered_through", stamp.covered_through.as_deref()),
    ]
}

/// `stamp`, on a change that names `files` records, as an entry the server can write, or why it
/// is none. A `written` stamp names at least one record and the others none; a `filtered` or
/// `released` one says why and the others do not; and every outcome but `released` names the
/// window it covered, which a release leaves to the server.
pub(super) fn checked(mut stamp: ThreadStamp, files: usize) -> Result<Checked, String> {
    let outcome = stamp.outcome.name();
    for (field, value) in fields(&stamp) {
        let Some(value) = value else {
            continue;
        };
        if value.trim().is_empty() {
            return Err(format!("the thread stamp's {field} is empty"));
        }
        if value.chars().any(char::is_control) {
            return Err(format!(
                "the thread stamp's {field} holds a control character, and it goes into the \
                 commit and the ledger as one line"
            ));
        }
    }
    match (stamp.outcome, files) {
        (Outcome::Written, 0) => {
            return Err(
                "a change stamped written puts or deletes at least one record; stamp a change \
                 with no puts unchanged, filtered or released"
                    .to_owned(),
            )
        }
        (Outcome::Unchanged | Outcome::Filtered | Outcome::Released, 1..) => {
            return Err(format!(
                "a change stamped {outcome} names no record: only a written change puts or \
                 deletes"
            ))
        }
        _ => {}
    }
    match (stamp.outcome.needs_reason(), &stamp.reason) {
        (true, None) => return Err(format!("a change stamped {outcome} says why, in reason")),
        (false, Some(_)) => {
            return Err(format!(
                "only a filtered or released stamp names a reason, and this one is {outcome}"
            ))
        }
        _ => {}
    }
    // The window moves out of the stamp into what covers it, so one value holds it.
    match (stamp.outcome, stamp.covered_through.take()) {
        (Outcome::Released, Some(_)) => Err(
            "a released stamp names no covered_through: a release covers the newest window of \
             the thread's stored messages, which the server reads"
                .to_owned(),
        ),
        (Outcome::Released, None) => Ok(Checked::Recorded(stamp, Covers::Newest)),
        (_, None) => Err(format!(
            "a change stamped {outcome} names covered_through, the newest window its unit held"
        )),
        (Outcome::Written, Some(window)) => match WindowId::parse(&window) {
            Err(error) => Err(no_window(&error)),
            Ok(_) => Ok(Checked::Written(Stamped {
                stamp,
                covered_through: window,
            })),
        },
        (Outcome::Unchanged | Outcome::Filtered, Some(window)) => match WindowId::parse(&window) {
            Err(error) => Err(no_window(&error)),
            Ok(_) => Ok(Checked::Recorded(stamp, Covers::Window(window))),
        },
    }
}

/// Why a stamp's `covered_through` is no window id.
fn no_window(error: &anyhow::Error) -> String {
    format!("the thread stamp's covered_through is no window id: {error:#}")
}

/// The thread `key` as the store holds it, or why a stamp naming it names nothing: the store
/// holds no message of it.
fn held_thread(context: &Context, key: &str) -> Result<std::result::Result<Held, String>> {
    let store = Store::load(context.data()?, context.state()?)?;
    Ok(crate::unit::held(&store, key)?.ok_or_else(|| {
        format!("the store holds no message of thread {key}, so its stamp names no thread")
    }))
}

/// Whether the store agrees that a stamp of the thread `key` covers `window`: the thread holds a
/// stored message, and `window` is no later than its newest stored window. The refusal says
/// why, and is always the caller's mistake.
///
/// # Errors
///
/// Returns an error when the store cannot be read.
pub(super) fn agrees(
    context: &Context,
    key: &str,
    window: &str,
) -> Result<std::result::Result<(), String>> {
    let held = match held_thread(context, key)? {
        Ok(held) => held,
        Err(why) => return Ok(Err(why)),
    };
    let newest = held.newest_window();
    if newest.is_none_or(|newest| window > newest) {
        return Ok(Err(format!(
            "the thread stamp covers {window}, after the newest window of thread {key}'s stored \
             messages ({}), so it covers messages that do not exist",
            newest.unwrap_or("none")
        )));
    }
    Ok(Ok(()))
}

/// The window a release of `stamp` covers, the newest of its thread's stored messages, once the
/// store agrees with it: the thread holds a message in a window, and the stamp names the thread
/// version the server computes. It refuses only as the caller's mistake or as stale.
///
/// # Errors
///
/// Returns an error when the store cannot be read or the eligibility rule cannot be built.
fn released(
    context: &Context,
    stamp: &ThreadStamp,
) -> Result<std::result::Result<String, Contradicted>> {
    let held = match held_thread(context, &stamp.key)? {
        Ok(held) => held,
        Err(why) => return Ok(Err(Contradicted::Caller(why))),
    };
    let version = held.version(context)?;
    if stamp.version != version {
        return Ok(Err(Contradicted::Stale(format!(
            "thread {} changed since its version {} was read: the server's version is {version}; \
             read the thread again before releasing it",
            stamp.key, stamp.version
        ))));
    }
    Ok(held.newest_window().map(str::to_owned).ok_or_else(|| {
        Contradicted::Caller(format!(
            "the store holds no message of thread {} in a window, so there is nothing to release",
            stamp.key
        ))
    }))
}

/// One finding for each kind of credential the stamp carries: it goes into the commit's
/// trailers and the ledger on the share, as the session goes into the commit. `shown` is the
/// path the finding names.
pub(super) fn credential_findings(stamp: &ThreadStamp, shown: &str) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for (_, text) in fields(stamp) {
        let Some(text) = text else {
            continue;
        };
        for name in credentials_in(text)? {
            findings.push(Finding {
                kind: "credential".to_owned(),
                path: shown.to_owned(),
                detail: format!(
                    "the thread stamp holds what has the shape of {name}; a credential never \
                     goes into the graph or its ledger: take it out, and revoke it if it is real"
                ),
            });
        }
    }
    Ok(findings)
}

/// The trailers a stamped change's commit carries after its session: the thread that made it
/// and the extractor's version.
pub(super) fn trailers(stamp: &ThreadStamp) -> String {
    format!(
        "\nCtx-Thread: {}\nCtx-Extractor: {}",
        stamp.key, stamp.extractor
    )
}

/// The entry `stamp` makes, written now by `by`.
fn entry(
    stamp: ThreadStamp,
    covered_through: String,
    outcome: Outcome,
    commit: Option<String>,
    by: &str,
) -> Entry {
    Entry {
        version: ENTRY_VERSION,
        thread_key: stamp.key,
        thread_version: stamp.version,
        extractor_version: stamp.extractor,
        covered_through,
        outcome,
        commit,
        reason: stamp.reason,
        by: by.to_owned(),
        at: Utc::now(),
    }
}

/// The entry a stamped change with no puts writes, written once the store agrees with it
/// ([`agrees`], [`released`]). The write lease is checked once more, after the store read,
/// which can take a while, and before the entry is written; the caller checked it before this
/// call.
///
/// # Errors
///
/// Returns an error when the store or the ledger cannot be read or written.
pub(super) fn write_outcome(
    context: &Context,
    stamp: ThreadStamp,
    covers: Covers,
    by: &str,
    hold: impl Fn() -> Result<()>,
) -> Result<std::result::Result<Entry, Contradicted>> {
    let agreed = match covers {
        Covers::Window(window) => agrees(context, &stamp.key, &window)?
            .map(|()| window)
            .map_err(Contradicted::Caller),
        Covers::Newest => released(context, &stamp)?,
    };
    let covered_through = match agreed {
        Ok(window) => window,
        Err(contradicted) => return Ok(Err(contradicted)),
    };
    if let Err(error) = hold() {
        return Ok(Err(Contradicted::Unheld(format!("{error:#}"))));
    }
    let outcome = stamp.outcome;
    let written = entry(stamp, covered_through, outcome, None, by);
    ledger::write(context.data()?, &written)?;
    Ok(Ok(written))
}

/// The entry a stamped change that the server answered as committed writes, written by `by`:
/// `written` with its commit when a record changed, and `unchanged` when every record already
/// held what it wrote.
///
/// A change sent again after its commit landed, as a client sends a request safe to send again,
/// reads `changed` with every changed record marked `sent-again`, and `main`'s commit may be
/// another writer's by then. Its first send's entry stands when it is this stamp's, `written`
/// with the same versions and window, so the resend means what the first send meant; with no
/// such entry, it is `written` with no commit, since the one that published the records is not
/// known here.
///
/// # Errors
///
/// Returns an error when the ledger cannot be read or written.
pub(super) fn write_committed(
    context: &Context,
    stamped: &Stamped,
    committed: &Committed,
    by: &str,
) -> Result<Entry> {
    let data = context.data()?;
    let changed: Vec<_> = committed
        .changes
        .iter()
        .filter(|change| change.changed)
        .collect();
    let resent = !changed.is_empty()
        && changed.iter().all(|change| {
            change
                .kept
                .iter()
                .any(|kept| kept == super::transaction::SENT_AGAIN)
        });
    if resent {
        if let Some(first) = ledger::read(data, &stamped.stamp.key)? {
            if first.outcome == Outcome::Written
                && first.thread_version == stamped.stamp.version
                && first.extractor_version == stamped.stamp.extractor
                && first.covered_through == stamped.covered_through
            {
                return Ok(first);
            }
        }
    }
    let written = entry(
        stamped.stamp.clone(),
        stamped.covered_through.clone(),
        if changed.is_empty() {
            Outcome::Unchanged
        } else {
            Outcome::Written
        },
        (!changed.is_empty() && !resent).then(|| committed.commit.clone()),
        by,
    );
    ledger::write(data, &written)?;
    Ok(written)
}
