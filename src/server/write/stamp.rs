//! A change's thread stamp: what makes one an entry the server can write, what the store must
//! hold for one with no puts, the entry it writes, and the trailers it puts on the commit
//! ([`crate::ledger`]).

use anyhow::Result;
use chrono::Utc;

use crate::context::Context;
use crate::ledger::{self, Entry, Outcome, ENTRY_VERSION};
use crate::protocol::{Committed, Finding, ThreadStamp};
use crate::redact::credentials_in;
use crate::store::Store;
use crate::windows::WindowId;

/// What a stamp with no puts covers: the window it names, or, for a release, the newest window
/// of the thread's stored messages, which the server reads.
pub(super) enum Covers {
    Window(String),
    Newest,
}

/// A `written` stamp on a change that puts or deletes, with the window it covers.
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
pub(super) fn checked(stamp: ThreadStamp, files: usize) -> Result<Checked, String> {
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
    match (stamp.outcome, stamp.covered_through.clone()) {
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

/// The window a stamp covers, once the store agrees with it: its thread holds a stored message;
/// a window it names is no later than the thread's newest stored window; and a release names
/// the thread version the server computes, and covers that newest window.
///
/// # Errors
///
/// Returns an error when the store cannot be read.
pub(super) fn covered(
    context: &Context,
    stamp: &ThreadStamp,
    covers: Covers,
) -> Result<std::result::Result<String, Contradicted>> {
    let store = Store::load(context.data()?, context.state()?)?;
    let Some(stored) = crate::unit::held(context, &store, &stamp.key)? else {
        return Ok(Err(Contradicted::Caller(format!(
            "the store holds no message of thread {}, so its stamp names no thread",
            stamp.key
        ))));
    };
    Ok(match covers {
        Covers::Newest => {
            if stamp.version == stored.version {
                stored.newest_window.ok_or_else(|| {
                    Contradicted::Caller(format!(
                        "the store holds no message of thread {} in a window, so there is \
                         nothing to release",
                        stamp.key
                    ))
                })
            } else {
                Err(Contradicted::Stale(format!(
                    "thread {} changed since its version {} was read: the server's version is \
                     {}; read the thread again before releasing it",
                    stamp.key, stamp.version, stored.version
                )))
            }
        }
        Covers::Window(window) => {
            if stored
                .newest_window
                .as_deref()
                .is_none_or(|newest| window.as_str() > newest)
            {
                Err(Contradicted::Caller(format!(
                    "the thread stamp covers {window}, after the newest window of thread {}'s \
                     stored messages ({}), so it covers messages that do not exist",
                    stamp.key,
                    stored.newest_window.as_deref().unwrap_or("none")
                )))
            } else {
                Ok(window)
            }
        }
    })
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
/// ([`covered`]). The write lease is checked once more, after the store read, which can take a
/// while, and before the entry is written; the caller checked it before this call.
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
    let covered_through = match covered(context, &stamp, covers)? {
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
/// # Errors
///
/// Returns an error when the ledger cannot be written.
pub(super) fn write_committed(
    context: &Context,
    stamped: &Stamped,
    committed: &Committed,
    by: &str,
) -> Result<Entry> {
    let changed = committed.changes.iter().any(|change| change.changed);
    let written = entry(
        stamped.stamp.clone(),
        stamped.covered_through.clone(),
        if changed {
            Outcome::Written
        } else {
            Outcome::Unchanged
        },
        changed.then(|| committed.commit.clone()),
        by,
    );
    ledger::write(context.data()?, &written)?;
    Ok(written)
}
