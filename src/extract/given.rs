//! The records a unit gives the model, each with the id the answer names it by, and the
//! messages the unit gives a text for. The prompt, the checks and the renderer all read the
//! unit through these.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};

use super::tier::Facts;
use crate::unit::joins::FoundBy;
use crate::unit::{RecordView, Unit};

/// A record the unit gives, with the id the answer names it by.
pub struct Given<'u> {
    pub id: String,
    pub record: &'u RecordView,
    /// How the joins found it, for a candidate of another thread; empty for a record that
    /// cites the thread.
    pub found_by: &'u [FoundBy],
}

impl Given<'_> {
    /// Whether the record is a candidate of another thread, found by a join.
    #[must_use]
    pub fn candidate(&self) -> bool {
        !self.found_by.is_empty()
    }

    /// The record's type.
    #[must_use]
    pub fn kind(&self) -> Option<&str> {
        self.record.kind.as_deref()
    }
}

/// The unit's records and then its candidates, each with its id: `r1`, `r2`, ….
#[must_use]
pub fn given(unit: &Unit) -> Vec<Given<'_>> {
    unit.records
        .iter()
        .map(|record| (record, &[][..]))
        .chain(
            unit.candidates
                .iter()
                .map(|candidate| (&candidate.record, candidate.found_by.as_slice())),
        )
        .enumerate()
        .map(|(index, (record, found_by))| Given {
            id: format!("r{}", index + 1),
            record,
            found_by,
        })
        .collect()
}

/// A pointer's message as the unit gives it: its text and time, the facts its quote's tier is
/// read from, and whether it is a message of the thread.
pub struct Source<'u> {
    pub text: &'u str,
    pub ts: DateTime<Utc>,
    pub facts: Facts<'u>,
    /// Whether it is a message of the thread, rather than a cited excerpt.
    pub own: bool,
}

impl Source<'_> {
    /// Whether a record may quote this message.
    ///
    /// The built-in Calendar source renders an event, and declares its records not verbatim, so
    /// the single writer refuses every quote of one, whatever its tier. Each of the other
    /// built-in sources stores the text its API returned, and an external source declares for
    /// itself what it stores, so a quote of either is written as it always was: a message with
    /// no kind is quoted too, rather than losing the quote on a fact the unit did not give.
    #[must_use]
    pub fn checkable(&self) -> bool {
        self.facts.kind != Some("calendar")
    }
}

/// Every pointer the unit gives a text for: its messages and its cited excerpts.
#[must_use]
pub fn sources(unit: &Unit) -> BTreeMap<&str, Source<'_>> {
    let mut sources = BTreeMap::new();
    for cited in &unit.cited {
        sources.insert(
            cited.pointer.as_str(),
            Source {
                text: &cited.excerpt,
                ts: cited.ts,
                facts: Facts::of_cited(cited),
                own: false,
            },
        );
    }
    for message in &unit.messages {
        sources.insert(
            message.pointer.as_str(),
            Source {
                text: &message.text,
                ts: message.ts,
                facts: Facts::of_message(message),
                own: true,
            },
        );
    }
    sources
}

/// A time at or after `pointer` was written, the earliest `sources` show; none for a Calendar event,
/// which carries the time it starts. A GitHub issue or pull request carries the time of its last
/// change, and closing one with a comment dates it a second after that comment, but it is older than
/// each of its own comments.
#[must_use]
pub fn written_by(sources: &BTreeMap<&str, Source<'_>>, pointer: &str) -> Option<DateTime<Utc>> {
    let source = sources.get(pointer)?;
    if source.facts.kind == Some("calendar") {
        return None;
    }
    sources
        .iter()
        .filter(|(other, _)| {
            other
                .strip_prefix(pointer)
                .is_some_and(|rest| rest.starts_with('/'))
        })
        .map(|(_, own)| own.ts)
        .chain([source.ts])
        .min()
}

/// Every pointer `record` cites: its first source, its quotes of the thread and its other
/// quotes.
pub fn cites(record: &RecordView) -> impl Iterator<Item = &str> {
    record
        .first_source
        .iter()
        .chain(&record.quotes)
        .map(|quote| quote.pointer.as_str())
        .chain(record.other_quotes.iter().map(String::as_str))
}
