//! Which of one source's records of a fetch its window holds: those the eligibility rule keeps,
//! less what an earlier window delivered unchanged and history that nothing new of its item came
//! with, each version of a message once, and how many of each stream's records each step left
//! out.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use crate::eligibility::Eligibility;
use crate::record::Record;
use crate::store;

/// What one source's records of a fetch put into its window ([`window_records`]).
pub(super) struct WindowRecords {
    pub(super) records: Vec<Record>,
    /// How many of each stream's records were left out because the store already held them.
    pub(super) repeated: BTreeMap<String, usize>,
    /// How many of each stream's records were left out because another record of the fetch
    /// carries the same version of the same message ([`extra_copies`]).
    pub(super) copies: BTreeMap<String, usize>,
    /// How many of each stream's records were left out because they were history that nothing
    /// new of their item came with.
    pub(super) history: BTreeMap<String, usize>,
}

/// The records of `fetched` that go into the window, and how many of each stream's were left
/// out because the store already held them (`held`, in `fetched`'s order), because they were
/// history (`history`, in the same order) that nothing new of their item came with, or because
/// they repeated another.
///
/// A message whose newest delivered version is this one was handed to the agent by an earlier
/// window, so it is not new: a source that reads a stretch of its feed again — a cursor held
/// after a stopped run, a listing restarted from its top — must not hand the agent the same
/// messages as new in every window. Such a message stays in the window, as context and not as
/// a new message, only when a new message of this fetch replies to it, so the reply keeps the
/// text it answers; otherwise it is left out. A changed message has a new version and is new
/// again. A record the source itself sent as context is kept as it is, held or not.
///
/// History is a message that a source names as written more than a day before the time its
/// item is read from, the text of an item opened by then or a review submitted by then, and that
/// no earlier window delivered. It is not new: the source cannot tell an edit of such a text from
/// a change of its item that nobody wrote, such as a deleted branch. It stays in the window as
/// context only when a new message of its item comes with it, so the new message keeps the text it
/// answers; otherwise it is left out.
///
/// Each version of a message is written once ([`extra_copies`]).
///
/// # Errors
///
/// Returns an error when the version of a message the window would hold more than once cannot
/// be serialized.
pub(super) fn window_records(
    fetched: &[Record],
    held: &[bool],
    history: &[bool],
) -> Result<WindowRecords> {
    let new = || {
        fetched
            .iter()
            .zip(held.iter().zip(history))
            .filter(|(record, (held, history))| !**held && !**history && !record.context)
            .map(|(record, _)| record)
    };
    let answered = new()
        .filter_map(|record| record.thread.as_deref())
        .collect::<BTreeSet<_>>();
    let changed = new().map(Record::thread_key).collect::<BTreeSet<_>>();
    let mut repeated = BTreeMap::<String, usize>::new();
    let mut old = BTreeMap::<String, usize>::new();
    let mut records = Vec::with_capacity(fetched.len());
    for (record, (held, history)) in fetched.iter().zip(held.iter().zip(history)) {
        if *history {
            if changed.contains(&record.thread_key()) {
                let mut context = record.clone();
                context.context = true;
                records.push(context);
            } else {
                *old.entry(record.stream.clone()).or_default() += 1;
            }
        } else if !*held || record.context {
            records.push(record.clone());
        } else if answered.contains(record.pointer.as_str()) {
            let mut context = record.clone();
            context.context = true;
            records.push(context);
        } else {
            *repeated.entry(record.stream.clone()).or_default() += 1;
        }
    }
    let extra = extra_copies(&records)?;
    let mut copies = BTreeMap::<String, usize>::new();
    for record in extra.iter().filter_map(|at| records.get(*at)) {
        *copies.entry(record.stream.clone()).or_default() += 1;
    }
    if !extra.is_empty() {
        let mut places = 0..;
        records.retain(|_| places.next().is_some_and(|at| !extra.contains(&at)));
    }
    Ok(WindowRecords {
        records,
        repeated,
        copies,
        history: old,
    })
}

/// The places in `records` of those a window leaves out because another of them carries the
/// same version of the same message ([`store::version_digest`]): every copy after the first,
/// and a context copy beside a new one, so the message is still new. A source can send a message
/// twice in one fetch, as the GitHub source did when its feed listed an issue again that changed
/// while the run paged through the feed. Two versions of a message, an edit between the reads,
/// are both kept: the store keeps every version a window holds, a store rebuilt from the windows
/// included, and a quote taken from either still verifies ([`store::Store::put_all`]); the delta
/// lists the newer once ([`crate::windows::standing`]). Only a message that `records` holds more
/// than once is hashed.
fn extra_copies(records: &[Record]) -> Result<BTreeSet<usize>> {
    let mut copies = BTreeMap::<&str, usize>::new();
    for record in records {
        *copies.entry(record.pointer.as_str()).or_default() += 1;
    }
    let mut versions = Vec::new();
    for (index, record) in records.iter().enumerate() {
        if copies
            .get(record.pointer.as_str())
            .is_some_and(|count| *count > 1)
        {
            let version = (record.pointer.as_str(), store::version_digest(record)?);
            versions.push((index, record.context, version));
        }
    }
    let new = versions
        .iter()
        .filter(|(_, context, _)| !context)
        .map(|(_, _, version)| *version)
        .collect::<BTreeSet<_>>();
    let mut kept = BTreeSet::new();
    Ok(versions
        .into_iter()
        .filter(|(_, context, version)| {
            (*context && new.contains(version)) || !kept.insert(*version)
        })
        .map(|(index, _, _)| index)
        .collect())
}

/// The records of `records` the eligibility rule keeps, a source's context records kept as they
/// are, and how many it refused.
pub(super) fn eligible_records(
    records: Vec<Record>,
    eligibility: &Eligibility,
) -> (Vec<Record>, usize) {
    let before = records.len();
    let kept: Vec<Record> = records
        .into_iter()
        .filter(|record| record.context || eligibility.admits(record))
        .collect();
    let refused = before - kept.len();
    (kept, refused)
}
