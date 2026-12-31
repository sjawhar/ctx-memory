//! What code checks in an answer before anything is written. Each check gives its reasons in
//! words the model can act on, since a refused answer is sent back once with them.
//!
//! 1. The tool input matches the verdict schema ([`super::verdict::parse`]).
//! 2. The verdicts' ids are exactly the given ids, and an evidence-only record's verdict holds
//!    evidence alone.
//! 3. Every quote is in its pointer's text, as `ctx cite verify` normalises both and once the link
//!    marks it dropped are put back ([`super::mend`]), and every
//!    pointer is a message or a cited excerpt of the unit; a second answer loses each part whose
//!    quote is not there ([`without_refused`]); a new record's tier 1 or 2 quotes are
//!    not all too short to count, as the server's write check counts them.
//! 4. A state change names its message and quote, and its message is no older than the
//!    record's first source ([`super::given::written_by`]), nor, when it undoes a settled record's
//!    status, than the newest message of the thread that the record cites and the unit leaves out,
//!    or the newest one of another thread that it cites; a second answer loses a state without
//!    a message or its words, or that undoes a status so ([`without_refused`]); `superseded_by` comes only with the state `replaced`, and names a record
//!    of the unit or a new record of the answer. A decision is replaced only by a decision that is
//!    `decided` once the whole answer is applied; a second answer loses a state `replaced` with no such
//!    decision ([`without_refused`]).
//! 5. A change to a candidate comes from a message the join rules let change it: its state,
//!    fields, rows, the evidence quotes it would take, `superseded_by`, and a link from one of
//!    its rows.
//! 6. Every new message is cited by evidence, a new record or a disposition.
//! 7. A new record that quotes only pointers a given record already cites is a duplicate, which a
//!    second answer loses ([`without_refused`]), and a new record takes
//!    no path a record of the unit holds and no instruction file's name.
//!
//! The eighth check, that every rendered record passes its type's schema, runs on the render
//! ([`crate::records_schema::Validators`]); a second answer loses the state and the field changes of
//! a given record that fails it ([`without_refused`]). A new path the tree already holds is refused
//! once the tree is read. An answer that passes all of these is then checked for whether the messages
//! show each status it gives ([`super::status`]); a second answer loses a status they do not
//! ([`without_refused`]). A verdict loses its state too when the record it names as its replacement
//! loses its status. An answer refused for anything else as well loses nothing: its thread is held,
//! unless only its statuses refused the first answer, which is then written without them, as it is when
//! the second call or the check of its answer would hold the thread.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, NaiveDate, SecondsFormat, Utc};
use serde_json::{json, Value};

use super::given::{cites, given, sources, written_by, Given, Source};
use super::inventory::{self, changeable, changes_status, status_of, unsettled, Shape};
use super::mend::misquotes;
use super::tier::tier;
use super::verdict::{without_unwritten_rows, NewRecord, Reason, RecordVerdict, Verdict};
use crate::extract_toml::Config;
use crate::resolve::{long_enough, quote_holds, quote_starts};
use crate::tree::{instruction_file, same_name};
use crate::unit::joins::{FoundBy, Meeting};
use crate::unit::Unit;

/// How many days after its newest quoted message a new metric's `as_of` may be: a message's day
/// is read in UTC, and the day a source states may be a day ahead of it.
const AS_OF_SLACK_DAYS: i64 = 1;

/// The rule a new record breaks that quotes only messages given records already cite.
const DUPLICATE: &str = "duplicate";

/// The kind of reason an answer is refused for when a quote is not in its message's text. Its `about`
/// is the message's pointer.
const QUOTE: &str = "quote";

/// The kind of reason a state is refused for when an older message would undo a status.
const UNDONE: &str = "undone";

/// The kind of reason a state is refused for when it names no message, or gives no words of it.
const STATE_POINTER: &str = "state-pointer";

/// The kind of reason a record is refused for when, as the answer would write it, it fails its
/// type's schema. Its `about` is the record's path.
pub const RECORD_SCHEMA: &str = "record-schema";

/// The kind of reason a status is refused for when the messages do not show it
/// ([`super::status::refusals`]). Its `about` is the given record's id or the new record's key.
pub const STATUS_UNSUPPORTED: &str = "status-unsupported";

/// The kind of reason a decision's state `replaced` is refused for when its `superseded_by` names no
/// decision that is `decided` once the answer is applied.
const NOT_IN_FORCE: &str = "replacement-not-in-force";

/// The type whose records are replaced only by one in force ([`replaced_by_one_in_force`]).
const DECISION: &str = "decision";

/// The kind of reason a verdict loses its state for when the record its `superseded_by` names loses
/// its status. No check gives it: [`without_refused`] names each such loss by it.
const REPLACEMENT_LOST: &str = "replacement-lost";

/// The reasons code refuses `verdict` for `unit`; empty when it passes. `disposed` names the
/// new messages code disposed of itself, as a filter rule's, which need nothing from the model.
#[must_use]
pub fn check(unit: &Unit, verdict: &Verdict, disposed: &[String], config: &Config) -> Vec<Reason> {
    let given = given(unit);
    let sources = sources(unit);
    let mut reasons = Vec::new();
    ids(&given, verdict, &mut reasons);
    let keys: BTreeSet<&str> = verdict
        .new_records
        .iter()
        .map(|new| new.key.as_str())
        .collect();
    if keys.len() != verdict.new_records.len() {
        reasons.push(Reason::new(
            "key",
            "new_records",
            "two new records share one key; give each its own",
        ));
    }
    let replaceable = replaceable(unit, &given, &keys);
    let decided = decided_after(&given, verdict);
    for record_verdict in &verdict.records {
        if let Some(given) = given.iter().find(|given| given.id == record_verdict.id) {
            record(
                unit,
                given,
                record_verdict,
                &sources,
                &replaceable,
                &mut reasons,
            );
            replaced_by_one_in_force(given, record_verdict, &replaceable, &decided, &mut reasons);
        }
    }
    let already: BTreeSet<&str> = given.iter().flat_map(|given| cites(given.record)).collect();
    for new in &verdict.new_records {
        new_record(new, &given, &already, &sources, config, &mut reasons);
    }
    coverage(unit, verdict, disposed, &mut reasons);
    reasons
}

/// `answer` without what `reasons` refuse, when they are nothing but parts whose quotes are not in
/// their messages' text ([`without_misquotes`]), duplicates ([`new_record`]),
/// states that undo a status ([`undone_by_an_older_message`]), states without a message or its words,
/// decisions replaced by none in force ([`replaced_by_one_in_force`]), statuses the messages do not
/// show ([`STATUS_UNSUPPORTED`]), and given records that fail their type's schema as the answer would
/// write them; none otherwise. The messages a duplicate quotes are
/// ones given records already cite, so each new one among them that the answer does not dispose of
/// is, as `already-recorded`. A given record that loses its state keeps its status
/// ([`without_state`]), and a new one whose status is refused takes its type's unsettled state
/// ([`unsettled`]). A verdict that names any of them as its replacement loses its state too
/// ([`without_replaced`]); the reasons beside the answer name each such verdict.
#[must_use]
pub fn without_refused(
    unit: &Unit,
    answer: &Value,
    reasons: &[Reason],
) -> Option<(Value, Vec<Reason>)> {
    let is_refused = |kind: &str, about: &str| {
        reasons
            .iter()
            .any(|reason| reason.kind == kind && reason.about == about)
    };
    let records = given(unit);
    let droppable = |reason: &Reason| match reason.kind {
        QUOTE | DUPLICATE | UNDONE | STATE_POINTER | NOT_IN_FORCE | STATUS_UNSUPPORTED => true,
        RECORD_SCHEMA => records
            .iter()
            .any(|given| given.record.path == reason.about),
        _ => false,
    };
    if reasons.is_empty() || !reasons.iter().all(droppable) {
        return None;
    }
    let refused: BTreeMap<&str, (&str, &str)> = records
        .iter()
        .filter_map(|given| {
            let path = given.record.path.as_str();
            let why = if is_refused(RECORD_SCHEMA, path) {
                RECORD_SCHEMA
            } else {
                [UNDONE, STATE_POINTER, NOT_IN_FORCE, STATUS_UNSUPPORTED]
                    .into_iter()
                    .find(|kind| is_refused(kind, &given.id))?
            };
            Some((given.id.as_str(), (path, why)))
        })
        .collect();
    // A new record that goes must leave no link to it, which only its key tells from a wrong one.
    let mut answer = without_unwritten_rows(answer.clone());
    // The paths of given records and the keys of new ones that do not get the status the answer gives.
    let mut lost: BTreeSet<String> = BTreeSet::new();
    for verdict in answer.get_mut("records")?.as_array_mut()? {
        let id = said(verdict, "id")?;
        if let Some((path, why)) = refused.get(id.as_str()) {
            if said(verdict, "state").is_some() {
                lost.insert((*path).to_owned());
            }
            without_state(verdict, why)?;
        }
    }
    let new_records = answer.get_mut("new_records")?.as_array_mut()?;
    let mut pointers: Vec<Value> = Vec::new();
    new_records.retain(|new| {
        let duplicate = said(new, "key").filter(|key| is_refused(DUPLICATE, key));
        let Some(key) = duplicate else {
            return true;
        };
        lost.insert(key);
        let quotes = new.get("quotes").and_then(Value::as_array);
        pointers.extend(
            quotes
                .into_iter()
                .flatten()
                .filter_map(|quote| quote.get("pointer").cloned()),
        );
        false
    });
    for new in new_records {
        let refused = said(new, "key").filter(|key| is_refused(STATUS_UNSUPPORTED, key));
        let Some(key) = refused else {
            continue;
        };
        let (kind, state) = (said(new, "type")?, said(new, "state")?);
        let left = unsettled(&kind, &state);
        if left != state {
            lost.insert(key);
            new.as_object_mut()?.insert("state".to_owned(), json!(left));
        }
    }
    // After the states: the words of one refused for more than its quote are evidence by now.
    if reasons.iter().any(|reason| reason.kind == QUOTE) {
        without_misquotes(unit, &mut answer, &records, &mut lost)?;
    }
    let resting = without_replaced(answer.get_mut("records")?.as_array_mut()?, &records, lost)?;
    let dispositions = answer.get_mut("dispositions")?.as_array_mut()?;
    for message in unit.messages.iter().filter(|message| message.new) {
        let pointer = message.pointer.as_str();
        let is_it = |value: &Value| value.as_str() == Some(pointer);
        if pointers.iter().any(is_it)
            && !dispositions
                .iter()
                .any(|disposition| disposition.get("pointer").is_some_and(is_it))
        {
            dispositions.push(json!({"pointer": pointer, "reason": "already-recorded"}));
        }
    }
    Some((answer, resting))
}

/// Takes away each part of `answer` whose quote is not in its message's text: an evidence entry, a
/// field change, a row's outcome, a state, a new record's quote, and a new record left with none.
/// `lost` gains the path of each given record that loses its state and the key of each new record that
/// goes. A new message that only such a part cites is then cited by nothing, which the next check
/// refuses.
fn without_misquotes(
    unit: &Unit,
    answer: &mut Value,
    given: &[Given<'_>],
    lost: &mut BTreeSet<String>,
) -> Option<()> {
    let sources = sources(unit);
    let holds = |entry: &Value, pointer: &str, quote: &str| {
        let words = said(entry, pointer).zip(said(entry, quote));
        !words.is_some_and(|(pointer, quote)| {
            sources
                .get(pointer.as_str())
                .is_some_and(|source| misquotes(source.text, &quote))
        })
    };
    for verdict in answer.get_mut("records")?.as_array_mut()? {
        for part in ["evidence", "changes", "rows"] {
            if let Some(entries) = verdict.get_mut(part).and_then(Value::as_array_mut) {
                entries.retain(|entry| holds(entry, "pointer", "quote"));
            }
        }
        if !holds(verdict, "state_pointer", "state_quote") {
            let id = said(verdict, "id")?;
            if said(verdict, "state").is_some() {
                lost.insert(
                    given
                        .iter()
                        .find(|given| given.id == id)?
                        .record
                        .path
                        .clone(),
                );
            }
            for field in ["state", "state_pointer", "state_quote", "superseded_by"] {
                verdict.as_object_mut()?.remove(field);
            }
        }
    }
    answer
        .get_mut("new_records")?
        .as_array_mut()?
        .retain_mut(|new| {
            let Some(quotes) = new.get_mut("quotes").and_then(Value::as_array_mut) else {
                return true;
            };
            let given = quotes.len();
            quotes.retain(|entry| holds(entry, "pointer", "quote"));
            let goes = quotes.is_empty() && given > 0;
            if goes {
                lost.extend(said(new, "key"));
            }
            !goes
        });
    Some(())
}

/// Takes the state away ([`without_state`]) from each of `verdicts` whose `superseded_by` names one of
/// `lost`, the paths of given records and the keys of new ones that do not get the status the answer
/// gives, and then from each that names such a verdict's own record, and so on: a record is replaced
/// only by one that is in force. The reasons name each verdict, with what it named. None when a state
/// gives words that would be lost with it.
fn without_replaced(
    verdicts: &mut [Value],
    given: &[Given<'_>],
    mut lost: BTreeSet<String>,
) -> Option<Vec<Reason>> {
    let mut reasons = Vec::new();
    while let Some(verdict) = verdicts.iter_mut().find(|verdict| {
        said(verdict, "superseded_by").is_some_and(|replacement| lost.contains(&replacement))
    }) {
        let (id, replacement) = (said(verdict, "id")?, said(verdict, "superseded_by")?);
        without_state(verdict, REPLACEMENT_LOST)?;
        let path = &given.iter().find(|given| given.id == id)?.record.path;
        lost.insert(path.clone());
        reasons.push(Reason::new(
            REPLACEMENT_LOST,
            &id,
            format!("{id} ({path}): {replacement}, its replacement, does not get its status"),
        ));
    }
    Some(reasons)
}

/// The text of `field` in `value`; none when it is absent, null or empty, as a field that holds
/// nothing is in the tool's input.
fn said(value: &Value, field: &str) -> Option<String> {
    let text = value.get(field)?.as_str()?;
    (!text.is_empty()).then(|| text.to_owned())
}

/// Takes away `verdict`'s state and the `superseded_by` that comes only with it, refused for `why`: with
/// them go the field changes the same message gives when an older message undid the status, and every
/// field change when the record failed its schema. The words of what goes stay as evidence. A new
/// record that was to replace this one is written all the same, and this one stays in force until a
/// later message or a settle pass finds it replaced. None when nothing goes, or when the state gives
/// a message without words, or words without a message, that no evidence or change of the verdict
/// writes: they would be lost.
fn without_state(verdict: &mut Value, why: &str) -> Option<()> {
    let pointer = said(verdict, "state_pointer");
    let quote = said(verdict, "state_quote");
    let mut went = false;
    for field in ["state", "state_pointer", "state_quote", "superseded_by"] {
        went |= said(verdict, field).is_some();
        verdict.as_object_mut()?.remove(field);
    }
    let mut words: Vec<(String, String)> = pointer.clone().zip(quote.clone()).into_iter().collect();
    if let Some(changes) = verdict.get_mut("changes").and_then(Value::as_array_mut) {
        changes.retain(|change| {
            let by = said(change, "pointer");
            let goes = match why {
                RECORD_SCHEMA => true,
                UNDONE => by == pointer,
                _ => false,
            };
            if goes {
                went = true;
                words.extend(by.zip(said(change, "quote")));
            }
            !goes
        });
    }
    // What the state gave of its message: both parts are evidence now, and one alone must be written.
    let holds = |entry: &Value| match (&pointer, &quote) {
        (Some(_), None) => said(entry, "pointer") == pointer,
        (None, Some(_)) => said(entry, "quote") == quote,
        _ => true,
    };
    let changed = verdict
        .get("changes")
        .and_then(Value::as_array)
        .is_some_and(|changes| changes.iter().any(holds));
    let evidence = verdict.get_mut("evidence")?.as_array_mut()?;
    // An evidence entry that bears nothing is not written (`render`), so it holds no words.
    let written = |entry: &Value| said(entry, "bears").as_deref() != Some("none");
    for (pointer, quote) in words {
        let held = |entry: &Value| {
            written(entry)
                && said(entry, "pointer").as_ref() == Some(&pointer)
                && said(entry, "quote").as_ref() == Some(&quote)
        };
        if !evidence.iter().any(held) {
            evidence.push(json!({"pointer": pointer, "quote": quote, "bears": "progress"}));
        }
    }
    let kept = pointer.is_some() == quote.is_some()
        || changed
        || evidence.iter().any(|entry| written(entry) && holds(entry));
    (went && kept).then_some(())
}

/// What `superseded_by` may name: a record the unit gives, a current value of one of its
/// series, or a new record of this answer by its key.
fn replaceable<'u>(
    unit: &'u Unit,
    given: &[Given<'u>],
    keys: &BTreeSet<&'u str>,
) -> BTreeSet<&'u str> {
    given
        .iter()
        .map(|given| given.record.path.as_str())
        .chain(
            unit.series
                .iter()
                .flat_map(|series| &series.current)
                .map(|current| current.path.as_str()),
        )
        .chain(keys.iter().copied())
        .collect()
}

/// The decisions that are `decided` once `verdict` is applied, each as `superseded_by` names it: a
/// given one by its path, a new one by its key.
fn decided_after<'v>(given: &'v [Given<'_>], verdict: &'v Verdict) -> BTreeSet<&'v str> {
    let status = |given: &'v Given<'_>| {
        let state = verdict
            .records
            .iter()
            .find(|verdict| verdict.id == given.id)
            .and_then(|verdict| verdict.state.as_deref());
        match state {
            Some(state) => status_of(DECISION, state),
            None => given.record.status.as_deref(),
        }
    };
    given
        .iter()
        .filter(|given| given.kind() == Some(DECISION) && status(given) == Some("decided"))
        .map(|given| given.record.path.as_str())
        .chain(
            verdict
                .new_records
                .iter()
                .filter(|new| new.kind == DECISION)
                .filter(|new| status_of(DECISION, &new.state) == Some("decided"))
                .map(|new| new.key.as_str()),
        )
        .collect()
}

/// Check 2: the ids are the given ids, each once.
fn ids(given: &[Given<'_>], verdict: &Verdict, reasons: &mut Vec<Reason>) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for record_verdict in &verdict.records {
        *counts.entry(record_verdict.id.as_str()).or_default() += 1;
    }
    for given in given {
        match counts.get(given.id.as_str()) {
            None => reasons.push(Reason::new(
                "id",
                &given.id,
                format!(
                    "the answer has no verdict for {} ({}); give every given id one",
                    given.id, given.record.path
                ),
            )),
            Some(1) => {}
            Some(count) => reasons.push(Reason::new(
                "id",
                &given.id,
                format!(
                    "the answer gives {} ({}) {count} verdicts; give each given id one",
                    given.id, given.record.path
                ),
            )),
        }
    }
    let known: Vec<&str> = given.iter().map(|given| given.id.as_str()).collect();
    for id in counts.keys().filter(|id| !known.contains(id)) {
        let list = if known.is_empty() {
            "none".to_owned()
        } else {
            known.join(", ")
        };
        reasons.push(Reason::new(
            "id",
            *id,
            format!("{id} is no given id; the given ids are {list}"),
        ));
    }
}

/// Checks 2 to 5 for one record's verdict.
fn record(
    unit: &Unit,
    given: &Given<'_>,
    verdict: &RecordVerdict,
    sources: &BTreeMap<&str, Source<'_>>,
    replaceable: &BTreeSet<&str>,
    reasons: &mut Vec<Reason>,
) {
    let id = &given.id;
    let path = &given.record.path;
    let kind = given.kind();
    if inventory::evidence_only(kind) && !verdict.evidence_only() {
        reasons.push(Reason::new(
            "evidence-only",
            id,
            format!(
                "{id} ({path}) is a {} record, whose verdict holds evidence and nothing else: leave \
                 every field but id and evidence empty",
                kind.unwrap_or("untyped")
            ),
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
            reasons.push(Reason::new(
                "state",
                id,
                format!(
                    "{id} ({path}): {state} is not a state of a {} record",
                    kind.unwrap_or("untyped")
                ),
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
                undone_by_an_older_message(unit, given, verdict, pointer, sources, reasons);
            }
        }
        None if state_changes => reasons.push(Reason::new(
            STATE_POINTER,
            id,
            format!(
                "{id} ({path}): the state {} differs from the record's status {}, so it needs \
                 state_pointer and state_quote{}",
                verdict.state.as_deref().unwrap_or_default(),
                status.unwrap_or("(none)"),
                if given.candidate() {
                    ", of a message that may change a candidate"
                } else {
                    ""
                }
            ),
        )),
        None if verdict.state_pointer.is_some() || verdict.state_quote.is_some() => {
            reasons.push(Reason::new(
                STATE_POINTER,
                id,
                format!(
                    "{id} ({path}): state_pointer and state_quote go together: give both, or \
                     leave both empty"
                ),
            ));
        }
        None => {}
    }
    if let Some(replacement) = &verdict.superseded_by {
        superseded_by(id, path, verdict, replacement, replaceable, reasons);
    }
    changes_and_rows(unit, given, verdict, sources, reasons);
    if given.candidate() {
        candidate(given, verdict, state_changes, sources, reasons);
    }
}

/// Checks 3 and 2 for one verdict's field changes and row outcomes: each quote is in its
/// message, each field is one a verdict of the record's type changes, with a value of its kind,
/// and each row is one the record holds.
fn changes_and_rows(
    unit: &Unit,
    given: &Given<'_>,
    verdict: &RecordVerdict,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<Reason>,
) {
    let id = &given.id;
    let path = &given.record.path;
    let kind = given.kind();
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
            reasons.push(Reason::new(
                "field",
                id,
                format!(
                    "{id} ({path}): a {} record's {} is not a field a verdict changes",
                    kind.unwrap_or("untyped"),
                    change.field
                ),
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
            reasons.push(Reason::new(
                "row",
                id,
                format!("{id} ({path}) has no row {}", row.row),
            ));
        }
    }
}

/// Check 4's rule for `superseded_by`: it comes only with the state `replaced`, and names a
/// record of the unit, a current value of one of its series, or a new record of the answer,
/// never the record itself.
fn superseded_by(
    id: &str,
    path: &str,
    verdict: &RecordVerdict,
    replacement: &str,
    replaceable: &BTreeSet<&str>,
    reasons: &mut Vec<Reason>,
) {
    if verdict.state.as_deref() != Some("replaced") {
        reasons.push(Reason::new(
            "superseded-by",
            id,
            format!(
                "{id} ({path}): superseded_by comes only with the state replaced, which the \
                 verdict does not give"
            ),
        ));
    }
    if replacement == path {
        reasons.push(Reason::new(
            "superseded-by",
            id,
            format!("{id} ({path}): superseded_by names {replacement}, the record itself"),
        ));
    } else if !replaceable.contains(replacement) {
        reasons.push(Reason::new(
            "superseded-by",
            id,
            format!(
                "{id} ({path}): superseded_by names {replacement}, which is neither a record \
                 the unit gives, a current value of one of its series, nor the key of a new \
                 record of this answer"
            ),
        ));
    }
}

/// Check 4's rule for a decision given as `replaced`: its `superseded_by` names one of `decided`, the
/// decisions that are so once the answer is applied. A name that [`superseded_by`] refuses gives no
/// second reason, and a decision that is superseded already loses no force by its answer.
fn replaced_by_one_in_force(
    given: &Given<'_>,
    verdict: &RecordVerdict,
    replaceable: &BTreeSet<&str>,
    decided: &BTreeSet<&str>,
    reasons: &mut Vec<Reason>,
) {
    let kind = given.kind();
    if kind != Some(DECISION)
        || verdict.state.as_deref() != Some("replaced")
        || !changes_status(kind, "replaced", given.record.status.as_deref())
    {
        return;
    }
    let (id, path) = (&given.id, given.record.path.as_str());
    let why = match verdict.superseded_by.as_deref() {
        None => "superseded_by names none".to_owned(),
        Some(name) if name != path && replaceable.contains(name) && !decided.contains(name) => {
            format!("{name} is not")
        }
        _ => return,
    };
    reasons.push(Reason::new(
        NOT_IN_FORCE,
        id,
        format!(
            "{id} ({path}): a decision is replaced only by a decision that is decided once this \
             answer is applied, and {why}. Name one that is, or leave state, state_pointer, \
             state_quote and superseded_by empty, so the record keeps its status, and keep the words \
             as evidence"
        ),
    ));
}

/// Check 3 for one quote.
fn quote(
    sources: &BTreeMap<&str, Source<'_>>,
    pointer: &str,
    words: &str,
    what: &str,
    reasons: &mut Vec<Reason>,
) {
    match sources.get(pointer) {
        None => reasons.push(Reason::new(
            "pointer",
            pointer,
            format!("{what}: {pointer} is no message or cited excerpt of the unit"),
        )),
        Some(source) if !quote_holds(source.text, words) => {
            let fix = match quote_starts(source.text, words) {
                Some(start) => format!(
                    "the text goes on otherwise after \"{start}\". Quote only words that stand \
                     together in it, inside one speaker's turn"
                ),
                None => "copy it word for word".to_owned(),
            };
            reasons.push(Reason::new(
                QUOTE,
                pointer,
                format!("{what}: the quote \"{words}\" is not in the text of {pointer}; {fix}"),
            ));
        }
        Some(_) => {}
    }
}

/// Check 4's age rule: the state's message is no older than the record's first source, as
/// [`written_by`] times it.
fn older_than_first_source(
    given: &Given<'_>,
    pointer: &str,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<Reason>,
) {
    let Some(first) = &given.record.first_source else {
        return;
    };
    if let (Some(state), Some(raised)) = (sources.get(pointer), written_by(sources, &first.pointer))
    {
        if state.ts < raised {
            reasons.push(Reason::new(
                "first-source",
                &given.id,
                format!(
                    "{} ({}): the state's message {pointer} is older than the record's first \
                     source {}, so it cannot settle what that message raised",
                    given.id, given.record.path, first.pointer
                ),
            ));
        }
    }
}

/// Check 4's rule for a settled record: what a message says is undone only by a later one. No message
/// older than the newest one of the thread that the record cites and the unit leaves out, or than the
/// newest one of another thread that it cites, makes it `open` or `deferred`, or `decided` once it was
/// superseded or closed: threads are read in any order, so an older one may be read last. The message
/// that heads the thread is older than every other one of it, whatever time it bears. Against another
/// thread, a GitHub issue or pull request with no comment has only the time of its last change, so its
/// words pass as that new.
fn undone_by_an_older_message(
    unit: &Unit,
    given: &Given<'_>,
    verdict: &RecordVerdict,
    pointer: &str,
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<Reason>,
) {
    let status = given.record.status.as_deref();
    let undoes = match verdict.state.as_deref() {
        Some("open" | "deferred") => true,
        Some("decided") => matches!(status, Some("superseded" | "closed")),
        _ => false,
    };
    if !undoes {
        return;
    }
    let written = written_by(sources, pointer);
    let older = |than: &DateTime<Utc>| written.is_some_and(|written| written < *than);
    let unseen = given
        .record
        .newest_unseen
        .filter(|unseen| pointer == unit.thread_key || older(unseen))
        .map(|unseen| {
            (
                "this thread the record rests on and you are not given",
                unseen,
            )
        });
    let newer = unseen.or_else(|| {
        let elsewhere = given.record.newest_elsewhere.filter(older)?;
        Some(("another thread the record rests on", elsewhere))
    });
    let Some((rests_on, at)) = newer else {
        return;
    };
    reasons.push(Reason::new(
        UNDONE,
        &given.id,
        format!(
            "{} ({}): the state's message {pointer} is older than a message of {rests_on}, of {}, \
             so it cannot undo the record's status {}; name a message of that time or later that \
             does, or give the state that status is",
            given.id,
            given.record.path,
            at.to_rfc3339_opts(SecondsFormat::Secs, true),
            status.unwrap_or("(none)")
        ),
    ));
}

/// A field change's value: a date for a date field, a list for a list field, text otherwise; a
/// `tracked_by` item must be the reference of an item the unit's context answer gives.
fn field_value(unit: &Unit, id: &str, field: &str, value: &Value, reasons: &mut Vec<Reason>) {
    let refuse = |detail: String| Reason::new("field-value", id, detail);
    match field {
        "due" | "revisit_by" | "date" => {
            if value
                .as_str()
                .and_then(|day| day.parse::<NaiveDate>().ok())
                .is_none()
            {
                reasons.push(refuse(format!(
                    "{id}'s {field} change must be a date, YYYY-MM-DD"
                )));
            }
        }
        "waiting_on" | "tracked_by" | "attendees" => {
            let Some(items) = value
                .as_array()
                .filter(|items| items.iter().all(Value::is_string))
            else {
                reasons.push(refuse(format!(
                    "{id}'s {field} change must be a list of text"
                )));
                return;
            };
            if field == "tracked_by" {
                let references: Vec<&str> = unit
                    .context
                    .as_ref()
                    .filter(|context| context.unavailable.is_none())
                    .into_iter()
                    .flat_map(|context| &context.items)
                    .map(|item| item.reference.as_str())
                    .collect();
                for item in items.iter().filter_map(Value::as_str) {
                    if !references.contains(&item) {
                        reasons.push(Reason::new(
                            "tracked-by",
                            id,
                            format!(
                                "{id}'s tracked_by names {item}, which is the reference of no \
                                 item the unit's context answer gives"
                            ),
                        ));
                    }
                }
            }
        }
        _ => {
            if value.as_str().is_none_or(|text| text.trim().is_empty()) {
                reasons.push(refuse(format!("{id}'s {field} change must be text")));
            }
        }
    }
}

/// What a candidate's verdict changes, and so what its message must be let change.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Part {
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
    reasons: &mut Vec<Reason>,
) {
    let mut asked: Vec<(&str, Part, String)> = Vec::new();
    // A change of status that names no message is refused as that alone (check 4).
    let names_none = state_changes && verdict.state_pointer.is_none();
    if !names_none && (state_changes || verdict.superseded_by.is_some()) {
        let what = if state_changes {
            "status"
        } else {
            "superseded_by"
        };
        asked.push((
            verdict.state_pointer.as_deref().unwrap_or_default(),
            Part::State,
            what.to_owned(),
        ));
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
    // An evidence quote is added to the record's quotes, so it is a write like any other.
    for evidence in verdict
        .evidence
        .iter()
        .filter(|evidence| evidence.bears != "none")
    {
        asked.push((&evidence.pointer, Part::Row, "quotes".to_owned()));
    }
    for (pointer, part, what) in asked {
        if !allowed(given, pointer, part, sources) {
            reasons.push(not_allowed(given, pointer, &what));
        }
    }
}

fn not_allowed(given: &Given<'_>, pointer: &str, what: &str) -> Reason {
    let by = if pointer.is_empty() {
        "no message".to_owned()
    } else {
        pointer.to_owned()
    };
    Reason::new(
        "candidate",
        &given.id,
        format!(
            "{} ({}) is a record of another thread, and {by} may not change its {what}: a \
             candidate changes only by a message that found it, by its owner, raised_by or \
             waiting_on, or, for a meeting, by its own meeting's notes (a later meeting's set \
             only its rows)",
            given.id, given.record.path
        ),
    )
}

/// Whether the message `pointer` of this thread may change `part` of the candidate `given`:
/// a message that found it by join 1 or join 2, a message of its owner, `raised_by` or a
/// person it waits on, or, for a meeting, its own meeting's notes, whose rows a later meeting's
/// notes may set too.
pub(super) fn allowed(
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

/// Checks 3, 5 and 7 for a new record, and what its type needs.
fn new_record(
    new: &NewRecord,
    given: &[Given<'_>],
    already: &BTreeSet<&str>,
    sources: &BTreeMap<&str, Source<'_>>,
    config: &Config,
    reasons: &mut Vec<Reason>,
) {
    let key = &new.key;
    let refuse = |kind: &'static str, detail: String| Reason::new(kind, key, detail);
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
        reasons.push(refuse(
            DUPLICATE,
            format!(
                "new record {key} quotes only pointers that given records already cite; give a \
                 verdict on that record instead of a new one"
            ),
        ));
    }
    short_quotes(new, sources, config, reasons);
    unquotable(new, sources, reasons);
    let Some(record_type) = inventory::of(&new.kind) else {
        return;
    };
    if status_of(record_type.name, &new.state).is_none() {
        reasons.push(refuse(
            "state",
            format!(
                "new record {key}: {} is not a state of a new {}",
                new.state, new.kind
            ),
        ));
    }
    if let Some(path) = inventory::new_path(&new.kind, key) {
        if let Some(taken) = given.iter().find(|given| given.record.path == path) {
            reasons.push(refuse(
                "path-taken",
                format!(
                    "new record {key}: {path} is {} of the unit; give it a verdict instead, or \
                     choose another key",
                    taken.id
                ),
            ));
        }
        if let Some(name) = instruction_file(&path) {
            reasons.push(refuse(
                "instruction-file",
                format!(
                    "new record {key}: {path} is named {name}, which an agent reads as its \
                     instructions and no record may take; choose another key"
                ),
            ));
        }
    }
    match record_type.shape {
        Shape::Metric => metric(new, sources, reasons),
        Shape::Meeting if new.attendees.is_empty() => reasons.push(refuse(
            "attendees",
            format!(
                "new record {key}: a meeting record is minted only with its attendees, from its \
                 Calendar event or its source"
            ),
        )),
        _ => {}
    }
    let decides = matches!(
        record_type.shape,
        Shape::Item {
            decided_by: true,
            ..
        }
    );
    if new.decided_by.is_some() && !decides {
        reasons.push(refuse(
            "decided-by",
            format!(
                "new record {key}: only a decision names who decided, and this is a {}",
                new.kind
            ),
        ));
    }
    if let Some(from) = &new.from_row {
        from_row(new, from, given, sources, reasons);
    }
}

/// A new record's tier 1 or 2 quotes are not all too short to count, as the server's write
/// check counts a quote: a record that ranks at those tiers needs one quote that bears it out.
fn short_quotes(
    new: &NewRecord,
    sources: &BTreeMap<&str, Source<'_>>,
    config: &Config,
    reasons: &mut Vec<Reason>,
) {
    let verbatim: Vec<&str> = new
        .quotes
        .iter()
        .filter(|words| {
            sources
                .get(words.pointer.as_str())
                .is_some_and(|source| tier(&source.facts, config) <= 2)
        })
        .map(|words| words.quote.as_str())
        .collect();
    if !verbatim.is_empty() && !verbatim.iter().any(|words| long_enough(words)) {
        reasons.push(Reason::new(
            "short-quote",
            &new.key,
            format!(
                "new record {}: every quote of a person's own words is too short to count; quote \
                 at least three words, or twelve letters and digits",
                new.key
            ),
        ));
    }
}

/// A new record whose type needs a verbatim quote ([`crate::schema::NEEDS_QUOTE`]) quotes at
/// least one message a record may quote ([`Source::checkable`]). The renderer writes no quote
/// of a Calendar event, so a record whose every quote is of one would carry no quote, which
/// the server's write check refuses as `unquoted`; the model can quote the message that
/// raised it instead.
fn unquotable(new: &NewRecord, sources: &BTreeMap<&str, Source<'_>>, reasons: &mut Vec<Reason>) {
    if !crate::schema::NEEDS_QUOTE.contains(&new.kind.as_str()) || new.quotes.is_empty() {
        return;
    }
    let checkable = new.quotes.iter().any(|words| {
        sources
            .get(words.pointer.as_str())
            .is_none_or(Source::checkable)
    });
    if !checkable {
        reasons.push(Reason::new(
            "unquotable",
            &new.key,
            format!(
                "new record {}: a {} needs a quote a source stores word for word, and each of \
                 its quotes is of a Calendar event, whose text ctx renders; quote the message \
                 that raised it",
                new.key, new.kind
            ),
        ));
    }
}

/// A new metric gives its name, value, unit and `as_of`, and its `as_of` is no later than the
/// day after its newest quoted message.
fn metric(new: &NewRecord, sources: &BTreeMap<&str, Source<'_>>, reasons: &mut Vec<Reason>) {
    let key = &new.key;
    let (Some(_), Some(_), Some(_), Some(as_of)) = (&new.name, &new.value, &new.unit, &new.as_of)
    else {
        reasons.push(Reason::new(
            "metric",
            key,
            format!(
                "new record {key}: a metric gives its name, value, unit and as_of, none of them \
                 empty; the unit of a plain count is what it counts"
            ),
        ));
        return;
    };
    let newest = new
        .quotes
        .iter()
        .filter_map(|words| sources.get(words.pointer.as_str()))
        .map(|source| source.ts.date_naive())
        .max();
    let (Ok(as_of), Some(newest)) = (as_of.parse::<NaiveDate>(), newest) else {
        return;
    };
    if as_of > newest + Duration::days(AS_OF_SLACK_DAYS) {
        reasons.push(Reason::new(
            "as-of",
            key,
            format!(
                "new record {key}: as_of {as_of} is after the newest message it quotes, of \
                 {newest}; a metric is as of the day a source states it"
            ),
        ));
    }
}

/// A `from_row` names an action row of a given meeting record and mints a commitment; on a
/// candidate, one of the new record's quotes is from a message that may change its rows.
fn from_row(
    new: &NewRecord,
    from: &super::verdict::FromRow,
    given: &[Given<'_>],
    sources: &BTreeMap<&str, Source<'_>>,
    reasons: &mut Vec<Reason>,
) {
    let key = &new.key;
    let meeting = given
        .iter()
        .find(|given| given.id == from.id)
        .filter(|given| {
            inventory::shape(given.kind()) == Some(Shape::Meeting)
                && given
                    .record
                    .rows
                    .iter()
                    .flatten()
                    .any(|row| row.id == from.row)
        });
    let mints_from_row = matches!(
        inventory::shape(Some(&new.kind)),
        Some(Shape::Item { from_row: true, .. })
    );
    let Some(meeting) = meeting.filter(|_| mints_from_row) else {
        reasons.push(Reason::new(
            "from-row",
            key,
            format!(
                "new record {key}: from_row names {} {}, which is no action row of a given \
                 meeting record, or the record is not a commitment",
                from.id, from.row
            ),
        ));
        return;
    };
    if meeting.candidate()
        && !new
            .quotes
            .iter()
            .any(|words| allowed(meeting, &words.pointer, Part::Row, sources))
    {
        let by = new
            .quotes
            .first()
            .map_or("", |words| words.pointer.as_str());
        reasons.push(not_allowed(meeting, by, &format!("row {}", from.row)));
    }
}

/// Check 6: every new message is cited by evidence, a new record or a disposition, and every
/// disposition names a message of the thread.
fn coverage(unit: &Unit, verdict: &Verdict, disposed: &[String], reasons: &mut Vec<Reason>) {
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
            reasons.push(Reason::new(
                "disposition",
                &disposition.pointer,
                format!(
                    "the disposition names {}, which is no message of the thread",
                    disposition.pointer
                ),
            ));
        }
    }
    for message in unit.messages.iter().filter(|message| message.new) {
        if !cited.contains(message.pointer.as_str()) {
            reasons.push(Reason::new(
                "uncited",
                &message.pointer,
                format!(
                    "the new message {} has no evidence, new record or disposition; give it one",
                    message.pointer
                ),
            ));
        }
    }
}
