//! What code checks in an answer before anything is written. Each check gives its reasons in
//! words the model can act on, since a refused answer is sent back once with them.
//!
//! 1. The tool input matches the verdict schema ([`super::verdict::parse`]).
//! 2. The verdicts' ids are exactly the given ids, and an evidence-only record's verdict holds
//!    evidence alone.
//! 3. Every quote is in its pointer's text, as `ctx cite verify` normalises both, and every
//!    pointer is a message or a cited excerpt of the unit.
//! 4. A state change names its message and quote, and its message is no older than the
//!    record's first source.
//! 5. A change to a candidate comes from a message the join rules let change it.
//! 6. Every new message is cited by evidence, a new record or a disposition.
//! 7. A new record that quotes only pointers a given record already cites is a duplicate.
//!
//! The eighth check, that every rendered record passes its type's schema, runs on the render
//! ([`super::render::schema_findings`]).

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

use super::inventory;
use super::render::status_of;
use super::tier::Facts;
use super::verdict::{NewRecord, RecordVerdict, Verdict};
use crate::resolve::quote_holds;
use crate::tree::same_name;
use crate::unit::joins::{FoundBy, Meeting};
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
    #[must_use]
    pub fn candidate(&self) -> bool {
        !self.found_by.is_empty()
    }

    fn kind(&self) -> Option<&str> {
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

/// Every pointer a given record cites.
fn cited_by_given<'u>(given: &[Given<'u>]) -> BTreeSet<&'u str> {
    given.iter().flat_map(|given| cites(given.record)).collect()
}

/// The fields a record of `kind` may have changed.
fn changeable(kind: Option<&str>) -> &'static [&'static str] {
    match kind {
        Some("question" | "decision") => &["owner", "waiting_on", "revisit_by", "tracked_by"],
        Some("commitment") => &["owner", "waiting_on", "due", "tracked_by"],
        Some("meeting") => &["date", "attendees"],
        _ => &[],
    }
}

/// Whether `state` moves a record of `kind` whose status is `status` to another status.
#[must_use]
pub fn changes_status(kind: Option<&str>, state: &str, status: Option<&str>) -> bool {
    kind.and_then(|kind| status_of(kind, state))
        .is_some_and(|to| Some(to) != status)
}

/// The reasons code refuses `verdict` for `unit`; empty when it passes. `disposed` names the
/// new messages code disposed of itself, as a filter rule's, which need nothing from the model.
#[must_use]
pub fn check(unit: &Unit, verdict: &Verdict, disposed: &[String]) -> Vec<String> {
    let given = given(unit);
    let sources = sources(unit);
    let mut reasons = Vec::new();
    ids(&given, verdict, &mut reasons);
    for record_verdict in &verdict.records {
        if let Some(given) = given.iter().find(|given| given.id == record_verdict.id) {
            record(unit, given, record_verdict, &sources, &mut reasons);
        }
    }
    let keys: BTreeSet<&str> = verdict
        .new_records
        .iter()
        .map(|new| new.key.as_str())
        .collect();
    if keys.len() != verdict.new_records.len() {
        reasons.push("two new records share one key; give each its own".to_owned());
    }
    let already = cited_by_given(&given);
    for new in &verdict.new_records {
        new_record(new, &given, &already, &sources, &mut reasons);
    }
    for record_verdict in &verdict.records {
        if let Some(replacement) = &record_verdict.superseded_by {
            if !replacement.contains('/') && !keys.contains(replacement.as_str()) {
                reasons.push(format!(
                    "{}: superseded_by names {replacement}, which is neither a record path nor \
                     the key of a new record of this answer",
                    record_verdict.id
                ));
            }
        }
    }
    coverage(unit, verdict, disposed, &mut reasons);
    reasons
}

/// Check 2: the ids are the given ids, each once.
fn ids(given: &[Given<'_>], verdict: &Verdict, reasons: &mut Vec<String>) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for record_verdict in &verdict.records {
        *counts.entry(record_verdict.id.as_str()).or_default() += 1;
    }
    for given in given {
        match counts.get(given.id.as_str()) {
            None => reasons.push(format!(
                "the answer has no verdict for {} ({}); give every given id one",
                given.id, given.record.path
            )),
            Some(1) => {}
            Some(count) => reasons.push(format!(
                "the answer gives {} ({}) {count} verdicts; give each given id one",
                given.id, given.record.path
            )),
        }
    }
    let known: Vec<&str> = given.iter().map(|given| given.id.as_str()).collect();
    for id in counts.keys().filter(|id| !known.contains(id)) {
        reasons.push(format!(
            "{id} is no given id; the given ids are {}",
            if known.is_empty() {
                "none".to_owned()
            } else {
                known.join(", ")
            }
        ));
    }
}

/// Checks 2 to 5 for one record's verdict.
fn record(
    unit: &Unit,
    given: &Given<'_>,
    verdict: &RecordVerdict,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<String>,
) {
    let id = &given.id;
    let path = &given.record.path;
    let kind = given.kind();
    if inventory::evidence_only(kind) && !verdict.evidence_only() {
        reasons.push(format!(
            "{id} ({path}) is a {} record, whose verdict holds evidence and nothing else",
            kind.unwrap_or("untyped")
        ));
        return;
    }
    for evidence in &verdict.evidence {
        quote(
            sources,
            &evidence.pointer,
            &evidence.quote,
            &format!("{id}'s evidence"),
            reasons,
        );
    }
    if let Some(state) = &verdict.state {
        if kind.and_then(|kind| status_of(kind, state)).is_none() {
            reasons.push(format!(
                "{id} ({path}): {state} is not a state of a {} record",
                kind.unwrap_or("untyped")
            ));
        }
    }
    let status = given.record.status.as_deref();
    let state_changes = verdict
        .state
        .as_deref()
        .is_some_and(|state| changes_status(kind, state, status));
    match verdict.pointed() {
        Some((pointer, words)) => {
            quote(sources, pointer, words, &format!("{id}'s state"), reasons);
            if state_changes {
                older_than_first_source(given, pointer, sources, reasons);
            }
        }
        None if state_changes => reasons.push(format!(
            "{id} ({path}): the state {} differs from the record's status {}, so it needs \
             state_pointer and state_quote",
            verdict.state.as_deref().unwrap_or_default(),
            status.unwrap_or("(none)")
        )),
        None => {}
    }
    let fields = changeable(kind);
    for change in &verdict.changes {
        quote(
            sources,
            &change.pointer,
            &change.quote,
            &format!("{id}'s {} change", change.field),
            reasons,
        );
        if !fields.contains(&change.field.as_str()) {
            reasons.push(format!(
                "{id} ({path}): a {} record's {} is not a field a verdict changes",
                kind.unwrap_or("untyped"),
                change.field
            ));
        }
        field_value(unit, id, &change.field, &change.value, reasons);
    }
    let rows: Vec<&str> = given
        .record
        .rows
        .iter()
        .flatten()
        .map(|row| row.id.as_str())
        .collect();
    for row in &verdict.rows {
        quote(
            sources,
            &row.pointer,
            &row.quote,
            &format!("{id}'s row {}", row.row),
            reasons,
        );
        if !rows.contains(&row.row.as_str()) {
            reasons.push(format!("{id} ({path}) has no row {}", row.row));
        }
    }
    if given.candidate() {
        candidate(given, verdict, state_changes, sources, reasons);
    }
}

/// Check 3 for one quote.
fn quote(
    sources: &BTreeMap<&str, Source<'_>>,
    pointer: &str,
    words: &str,
    what: &str,
    reasons: &mut Vec<String>,
) {
    match sources.get(pointer) {
        None => reasons.push(format!(
            "{what}: {pointer} is no message or cited excerpt of the unit"
        )),
        Some(source) if !quote_holds(source.text, words) => reasons.push(format!(
            "{what}: the quote \"{words}\" is not in the text of {pointer}; copy it word for word"
        )),
        Some(_) => {}
    }
}

/// Check 4's age rule: the state's message is no older than the record's first source.
fn older_than_first_source(
    given: &Given<'_>,
    pointer: &str,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<String>,
) {
    let Some(first) = &given.record.first_source else {
        return;
    };
    if let (Some(state), Some(raised)) = (sources.get(pointer), sources.get(first.pointer.as_str()))
    {
        if state.ts < raised.ts {
            reasons.push(format!(
                "{} ({}): the state's message {pointer} is older than the record's first source \
                 {}, so it cannot settle what that message raised",
                given.id, given.record.path, first.pointer
            ));
        }
    }
}

/// A field change's value: a date for a date field, a list for a list field, text otherwise; a
/// `tracked_by` item must be one the unit's context names.
fn field_value(unit: &Unit, id: &str, field: &str, value: &Value, reasons: &mut Vec<String>) {
    match field {
        "due" | "revisit_by" | "date" => {
            if value
                .as_str()
                .and_then(|day| day.parse::<NaiveDate>().ok())
                .is_none()
            {
                reasons.push(format!("{id}'s {field} change must be a date, YYYY-MM-DD"));
            }
        }
        "waiting_on" | "tracked_by" | "attendees" => {
            let Some(items) = value
                .as_array()
                .filter(|items| items.iter().all(Value::is_string))
            else {
                reasons.push(format!("{id}'s {field} change must be a list of text"));
                return;
            };
            if field == "tracked_by" {
                let context = unit
                    .context
                    .as_ref()
                    .and_then(|context| serde_json::to_string(context).ok())
                    .unwrap_or_default();
                for item in items.iter().filter_map(Value::as_str) {
                    if !context.contains(item) {
                        reasons.push(format!(
                            "{id}'s tracked_by names {item}, which the unit's context does not"
                        ));
                    }
                }
            }
        }
        _ => {
            if value.as_str().is_none_or(|text| text.trim().is_empty()) {
                reasons.push(format!("{id}'s {field} change must be text"));
            }
        }
    }
}

/// What a candidate's verdict changes, and so what its message must be let change.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Part {
    State,
    Field,
    DateOrAttendees,
    Row,
}

/// Check 5: a change to a candidate needs a message of this thread that the join rules let
/// change it.
fn candidate(
    given: &Given<'_>,
    verdict: &RecordVerdict,
    state_changes: bool,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<String>,
) {
    let mut asked: Vec<(&str, Part, String)> = Vec::new();
    if state_changes {
        if let Some(pointer) = &verdict.state_pointer {
            asked.push((pointer, Part::State, "status".to_owned()));
        }
    }
    for change in &verdict.changes {
        let part = if matches!(change.field.as_str(), "date" | "attendees") {
            Part::DateOrAttendees
        } else {
            Part::Field
        };
        asked.push((&change.pointer, part, change.field.clone()));
    }
    for row in &verdict.rows {
        asked.push((&row.pointer, Part::Row, format!("row {}", row.row)));
    }
    for (pointer, part, what) in asked {
        if !allowed(given, pointer, part, sources) {
            reasons.push(format!(
                "{} ({}) is a record of another thread, and {pointer} may not change its {what}: \
                 a candidate changes only by the message that found it, by its owner, raised_by \
                 or waiting_on, or, for a meeting, by its own meeting's notes (a later meeting's \
                 set only its rows)",
                given.id, given.record.path
            ));
        }
    }
}

fn allowed(
    given: &Given<'_>,
    pointer: &str,
    part: Part,
    sources: &BTreeMap<&str, Source<'_>>,
) -> bool {
    let Some(source) = sources.get(pointer).filter(|source| source.own) else {
        return false;
    };
    let found = given.found_by.iter().any(|found| match found {
        FoundBy::Author { message } | FoundBy::Reference { message } => message == pointer,
        FoundBy::Series { .. } => false,
    });
    let record = given.record;
    let named = source.facts.author.is_some_and(|author| {
        record
            .owner
            .iter()
            .chain(record.raised_by.iter())
            .chain(record.waiting_on.iter())
            .any(|person| same_name(person, author))
    });
    let series = |meeting: Meeting| {
        given.found_by.iter().any(|found| {
            matches!(found, FoundBy::Series { message, meeting: of, .. } if message == pointer && *of == meeting)
        })
    };
    let general = found || named;
    match part {
        Part::Field => general,
        Part::State | Part::DateOrAttendees => general || series(Meeting::Own),
        Part::Row => general || series(Meeting::Own) || series(Meeting::Earlier),
    }
}

/// Checks 3 and 7 for a new record, and what its type needs.
fn new_record(
    new: &NewRecord,
    given: &[Given<'_>],
    already: &BTreeSet<&str>,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<String>,
) {
    let key = &new.key;
    for words in &new.quotes {
        quote(
            sources,
            &words.pointer,
            &words.quote,
            &format!("new record {key}"),
            reasons,
        );
    }
    if !new.quotes.is_empty()
        && new
            .quotes
            .iter()
            .all(|words| already.contains(words.pointer.as_str()))
    {
        reasons.push(format!(
            "new record {key} quotes only pointers that given records already cite; give a \
             verdict on that record instead of a new one"
        ));
    }
    let state_fits = if new.kind == "metric" {
        new.state == "current"
    } else {
        status_of(&new.kind, &new.state).is_some()
    };
    if !state_fits {
        reasons.push(format!(
            "new record {key}: {} is not a state of a new {}",
            new.state, new.kind
        ));
    }
    match new.kind.as_str() {
        "metric" => {
            if new.name.is_none()
                || new.value.is_none()
                || new.unit.is_none()
                || new.as_of.is_none()
            {
                reasons.push(format!(
                    "new record {key}: a metric gives its name, value, unit and as_of"
                ));
            }
        }
        "meeting" if new.attendees.is_empty() => reasons.push(format!(
            "new record {key}: a meeting record is minted only with its attendees, from its \
             Calendar event or its source"
        )),
        _ => {}
    }
    if let Some(from) = &new.from_row {
        let row_of = given
            .iter()
            .find(|given| given.id == from.id)
            .filter(|given| {
                given.kind() == Some("meeting")
                    && given
                        .record
                        .rows
                        .iter()
                        .flatten()
                        .any(|row| row.id == from.row)
            });
        if row_of.is_none() || new.kind != "commitment" {
            reasons.push(format!(
                "new record {key}: from_row names {} {}, which is no action row of a given \
                 meeting record, or the record is not a commitment",
                from.id, from.row
            ));
        }
    }
}

/// Check 6: every new message is cited by evidence, a new record or a disposition, and every
/// disposition names a message of the thread.
fn coverage(unit: &Unit, verdict: &Verdict, disposed: &[String], reasons: &mut Vec<String>) {
    let mut cited: BTreeSet<&str> = disposed.iter().map(String::as_str).collect();
    for record_verdict in &verdict.records {
        cited.extend(
            record_verdict
                .evidence
                .iter()
                .map(|evidence| evidence.pointer.as_str()),
        );
        cited.extend(record_verdict.state_pointer.as_deref());
        cited.extend(
            record_verdict
                .changes
                .iter()
                .map(|change| change.pointer.as_str()),
        );
        cited.extend(record_verdict.rows.iter().map(|row| row.pointer.as_str()));
    }
    for new in &verdict.new_records {
        cited.extend(new.quotes.iter().map(|words| words.pointer.as_str()));
    }
    let messages: BTreeSet<&str> = unit
        .messages
        .iter()
        .map(|message| message.pointer.as_str())
        .collect();
    for disposition in &verdict.dispositions {
        if messages.contains(disposition.pointer.as_str()) {
            cited.insert(&disposition.pointer);
        } else {
            reasons.push(format!(
                "the disposition names {}, which is no message of the thread",
                disposition.pointer
            ));
        }
    }
    for message in unit.messages.iter().filter(|message| message.new) {
        if !cited.contains(message.pointer.as_str()) {
            reasons.push(format!(
                "the new message {} has no evidence, new record or disposition; give it one",
                message.pointer
            ));
        }
    }
}
