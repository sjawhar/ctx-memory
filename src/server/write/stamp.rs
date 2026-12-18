//! A change's thread stamp: what makes one an entry the server can write, the entry it writes,
//! and the trailers it puts on the commit ([`crate::ledger`]).

use anyhow::Result;
use chrono::Utc;

use crate::context::Context;
use crate::ledger::{self, Entry, Outcome};
use crate::protocol::{Committed, Finding, ThreadStamp};
use crate::redact::credentials_in;
use crate::store::Store;
use crate::windows::WindowId;

/// Why `stamp`, on a change that names `files` records, is no entry the server can write, or
/// `None` when it is one. A `written` stamp names at least one record and the others none; a
/// `filtered` or `released` one says why and the others do not; and every outcome but
/// `released` names the window it covered, which a release leaves to the server.
pub(super) fn refusal(stamp: &ThreadStamp, files: usize) -> Option<String> {
    let outcome = stamp.outcome.name();
    for (field, value) in [
        ("key", Some(stamp.key.as_str())),
        ("version", Some(stamp.version.as_str())),
        ("extractor", Some(stamp.extractor.as_str())),
        ("reason", stamp.reason.as_deref()),
        ("covered_through", stamp.covered_through.as_deref()),
    ] {
        let Some(value) = value else {
            continue;
        };
        if value.trim().is_empty() {
            return Some(format!("the thread stamp's {field} is empty"));
        }
        if value.chars().any(char::is_control) {
            return Some(format!(
                "the thread stamp's {field} holds a control character, and it goes into the \
                 commit and the ledger as one line"
            ));
        }
    }
    match (stamp.outcome, files) {
        (Outcome::Written, 0) => {
            return Some(
                "a change stamped written puts or deletes at least one record; stamp a change \
                 with no puts unchanged, filtered or released"
                    .to_owned(),
            )
        }
        (Outcome::Unchanged | Outcome::Filtered | Outcome::Released, 1..) => {
            return Some(format!(
                "a change stamped {outcome} names no record: only a written change puts or \
                 deletes"
            ))
        }
        _ => {}
    }
    match (stamp.outcome.needs_reason(), &stamp.reason) {
        (true, None) => return Some(format!("a change stamped {outcome} says why, in reason")),
        (false, Some(_)) => {
            return Some(format!(
                "only a filtered or released stamp names a reason, and this one is {outcome}"
            ))
        }
        _ => {}
    }
    match (stamp.outcome, stamp.covered_through.as_deref()) {
        (Outcome::Released, Some(_)) => Some(
            "a released stamp names no covered_through: a release covers the newest window of \
             the thread's stored messages, which the server reads"
                .to_owned(),
        ),
        (Outcome::Released, None) => None,
        (_, None) => Some(format!(
            "a change stamped {outcome} names covered_through, the newest window its unit held"
        )),
        (_, Some(window)) => WindowId::parse(window)
            .err()
            .map(|error| format!("the thread stamp's covered_through is no window id: {error:#}")),
    }
}

/// One finding for each kind of credential the stamp carries: it goes into the commit's
/// trailers and the ledger on the share, as the session goes into the commit. `shown` is the
/// path the finding names.
pub(super) fn credential_findings(stamp: &ThreadStamp, shown: &str) -> Result<Vec<Finding>> {
    let mut findings = Vec::new();
    for text in [
        Some(stamp.key.as_str()),
        Some(stamp.version.as_str()),
        Some(stamp.extractor.as_str()),
        stamp.reason.as_deref(),
        stamp.covered_through.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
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

/// The newest window of the thread `key`'s stored messages, which a release covers, or `None`
/// when the store holds none of its messages in a window.
fn newest_window(context: &Context, key: &str) -> Result<Option<String>> {
    let store = Store::load(context.data()?, context.state()?)?;
    Ok(store
        .thread_stored(key)?
        .into_iter()
        .filter_map(|stored| stored.window)
        .max())
}

/// The entry a stamped change with no puts writes, written: its outcome as stamped, no commit,
/// and for a release the newest window of the thread's stored messages. A release of a thread
/// the store holds no message of in a window is the caller's error, answered as `Err` within.
///
/// # Errors
///
/// Returns an error when the store or the ledger cannot be read or written.
pub(super) fn write_outcome(
    context: &Context,
    stamp: &ThreadStamp,
) -> Result<std::result::Result<Entry, String>> {
    let covered_through = match stamp.outcome {
        Outcome::Released => match newest_window(context, &stamp.key)? {
            Some(window) => window,
            None => {
                return Ok(Err(format!(
                    "the store holds no message of thread {} in a window, so there is nothing \
                     to release",
                    stamp.key
                )))
            }
        },
        _ => stamp.covered_through.clone().unwrap_or_default(),
    };
    let entry = Entry {
        thread_key: stamp.key.clone(),
        thread_version: stamp.version.clone(),
        extractor_version: stamp.extractor.clone(),
        covered_through,
        outcome: stamp.outcome,
        commit: None,
        reason: stamp.reason.clone(),
        at: Utc::now(),
    };
    ledger::write(context.data()?, &entry)?;
    Ok(Ok(entry))
}

/// The entry a stamped change that the server answered as committed writes, written: `written`
/// with its commit when a record changed, and `unchanged` when every record already held what
/// it wrote.
///
/// # Errors
///
/// Returns an error when the ledger cannot be written.
pub(super) fn write_committed(
    context: &Context,
    stamp: &ThreadStamp,
    committed: &Committed,
) -> Result<Entry> {
    let changed = committed.changes.iter().any(|change| change.changed);
    let entry = Entry {
        thread_key: stamp.key.clone(),
        thread_version: stamp.version.clone(),
        extractor_version: stamp.extractor.clone(),
        covered_through: stamp.covered_through.clone().unwrap_or_default(),
        outcome: if changed {
            Outcome::Written
        } else {
            Outcome::Unchanged
        },
        commit: changed.then(|| committed.commit.clone()),
        reason: None,
        at: Utc::now(),
    };
    ledger::write(context.data()?, &entry)?;
    Ok(entry)
}
