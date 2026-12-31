//! The renderer: code writes every byte the thread ingest puts, from the verdict, the record
//! type table and each record's own text, so the same verdict on the same record gives the same
//! bytes and the server's no-op answers a resend with no commit.
//!
//! This module plans what a verdict writes; [`text`] writes an edit on a record's text. `title`,
//! `question`, `what` and `statement` are never written. The body gets one `## Changes` line per
//! pointer and state or field, a row's outcome in its row, and, for a meeting whose date passed
//! unheld, one line saying so.
//!
//! A record makes no quote claim of a Calendar event's words: ctx renders that text from the
//! event, so the single writer can check no quote of it and refuses the whole record. The
//! record cites such a pointer in its `sources` list instead, with the tier the message's
//! quote would take, and quotes every other source as before.

mod text;

use std::collections::BTreeMap;
use std::fmt::Write as _;

use anyhow::{anyhow, Context as _, Result};
use chrono::{Duration, NaiveDate};
use serde_json::{json, Value};

pub use self::text::apply;
use self::text::{field_lines, quote_block, same_quote, source_block};
use super::check::{allowed, Part};
use super::given::{cites, given, sources, Given, Source};
use super::inventory::{self, changes_status, status_of, RecordType, Shape};
use super::tier::{generated, tier};
use super::verdict::{NewRecord, RecordVerdict, Verdict};
use crate::extract_toml::Config;
use crate::protocol::{sha256_hex, RecordFile, ABSENT};
use crate::unit::joins::{normalized as one_line, FoundBy, Meeting};
use crate::unit::Unit;

/// The version of what the extractor does with an answer, kept by hand: what the renderer
/// writes, what the checks refuse and the tier each quote takes. It is part of the extractor
/// version. `tests/extract_rules/golden.rs` records it beside selected render, check and tier
/// outputs and catches changes to those outputs without a bump; other paths still need review.
pub const RENDERER_VERSION: u32 = 8;

/// The `owner` of an item nobody owns, whose `owner_note` says why.
const UNASSIGNED: &str = "unassigned";

/// Whether an answer's `owner` names nobody: it is empty, or the word the record rules have.
fn unowned(owner: &str) -> bool {
    let owner = owner.trim();
    owner.is_empty() || owner.eq_ignore_ascii_case(UNASSIGNED)
}

/// The `owner_note` of a new record that names no owner, when the model gives none.
pub const NO_OWNER: &str = "No source names a person who must act";

/// The body line of a meeting whose date passed with no notes, transcript or cancellation of its
/// own stored.
pub const MEETING_PASSED: &str = "Date passed; no source read shows it was held or cancelled.";

/// How long after its source message a new record with no stated date is reviewed.
const REVIEW_DAYS: i64 = 14;

/// What one record's change does: which fields it sets, the quotes and lines it appends, and
/// the outcomes it writes in rows. [`apply`] writes it on the record's text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edit {
    pub path: String,
    /// The SHA-256 of the record as the unit read it, which the put names.
    pub sha256: String,
    pub status: Option<String>,
    /// Whether `status` is the one the answer's state gives. A rule of code's sets any other: a
    /// meeting whose own notes are stored, or whose date passed, and a metric a newer one supersedes.
    pub stated: bool,
    /// A field set to null is taken out.
    pub fields: Vec<(String, Value)>,
    pub quotes: Vec<TieredQuote>,
    /// Sources the record cites without quoting, each once: a pointer whose source stores no
    /// text a quote can be checked against.
    pub sources: Vec<CitedSource>,
    /// `## Changes` lines, each once.
    pub changes: Vec<String>,
    pub rows: Vec<RowWrite>,
    /// Links appended to a table row's last cell: the row's id and the link.
    pub row_links: Vec<(String, String)>,
    /// Body lines appended once each.
    pub lines: Vec<String>,
}

impl Edit {
    fn new(path: &str, sha256: &str) -> Self {
        Self {
            path: path.to_owned(),
            sha256: sha256.to_owned(),
            ..Self::default()
        }
    }

    fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.fields.is_empty()
            && self.quotes.is_empty()
            && self.sources.is_empty()
            && self.changes.is_empty()
            && self.rows.is_empty()
            && self.row_links.is_empty()
            && self.lines.is_empty()
    }
}

/// A quote as a record holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TieredQuote {
    pub quote: String,
    pub source: String,
    pub tier: u8,
}

/// A source a record cites without quoting: the pointer, and the tier a quote of its message
/// would take. A record writes one of these for a source whose records nothing can check a
/// quote against, so the pointer stays in the record and no words are claimed as checked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CitedSource {
    pub pointer: String,
    pub tier: u8,
}

/// One row outcome: the row's id, the pointer that settles it, and the words after its
/// keyword, `<date>: <outcome> (<pointer>)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowWrite {
    pub id: String,
    pub pointer: String,
    pub text: String,
}

/// A record the change creates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewFile {
    pub path: String,
    pub content: String,
    pub title: String,
}

/// What a verdict writes: the edits of existing records, and the new records.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    pub edits: Vec<Edit>,
    pub new: Vec<NewFile>,
}

/// What the renderer reads of the unit.
struct Reading<'u> {
    sources: BTreeMap<&'u str, Source<'u>>,
    /// The Calendar event of each new meeting that has one ([`events`]), by the meeting's key.
    events: BTreeMap<&'u str, &'u str>,
    config: &'u Config,
    today: NaiveDate,
}

impl Reading<'_> {
    /// The UTC day of `pointer`'s message, or today when the unit has no such message.
    fn day(&self, pointer: &str) -> NaiveDate {
        self.sources
            .get(pointer)
            .map_or(self.today, |source| source.ts.date_naive())
    }

    fn tier(&self, pointer: &str) -> u8 {
        self.sources
            .get(pointer)
            .map_or(1, |source| tier(&source.facts, self.config))
    }

    fn quote(&self, pointer: &str, quote: &str) -> TieredQuote {
        TieredQuote {
            quote: one_line(quote),
            source: pointer.to_owned(),
            tier: self.tier(pointer),
        }
    }

    /// Whether a record may quote `pointer` ([`Source::checkable`]). A pointer the unit gives
    /// no message for may: check 3 refuses a quote of one before the renderer runs, and a
    /// quote the writer cannot resolve is named back to the model rather than dropped here.
    fn checkable(&self, pointer: &str) -> bool {
        self.sources
            .get(pointer)
            .is_none_or(crate::extract::given::Source::checkable)
    }

    /// `pointer` as a record cites it without quoting it.
    fn cited(&self, pointer: &str) -> CitedSource {
        CitedSource {
            pointer: pointer.to_owned(),
            tier: self.tier(pointer),
        }
    }

    fn generated(&self, pointer: &str) -> bool {
        self.sources
            .get(pointer)
            .is_some_and(|source| generated(&source.facts, self.config))
    }
}

/// A status a verdict sets with its message: the message, its quote and the state word, which
/// the record's `## Changes` line names.
#[derive(Clone, Copy)]
struct StatusChange<'v> {
    pointer: &'v str,
    quote: &'v str,
    state: &'v str,
}

/// What `verdict` writes on `unit`'s records, and the records it creates. `today` decides
/// whether a meeting's date has passed.
///
/// # Errors
///
/// Returns an error when a date of the verdict is not a date.
pub fn plan(unit: &Unit, verdict: &Verdict, config: &Config, today: NaiveDate) -> Result<Plan> {
    let sources = sources(unit);
    let reading = Reading {
        events: events(unit, &sources, verdict),
        sources,
        config,
        today,
    };
    let given = given(unit);
    let new_paths = verdict
        .new_records
        .iter()
        .map(|new| Ok((new.key.as_str(), new_path(new)?)))
        .collect::<Result<BTreeMap<&str, String>>>()?;
    let mut edits: Vec<Edit> = Vec::new();
    for record_verdict in &verdict.records {
        let Some(given) = given.iter().find(|given| given.id == record_verdict.id) else {
            continue;
        };
        if inventory::evidence_only(given.record.kind.as_deref()) {
            continue;
        }
        let edit = record_edit(&reading, given, record_verdict, &new_paths);
        if !edit.is_empty() {
            edits.push(edit);
        }
    }
    for new in &verdict.new_records {
        let Some(from) = &new.from_row else { continue };
        let Some(given) = given.iter().find(|given| given.id == from.id) else {
            continue;
        };
        let Some(path) = new_paths.get(new.key.as_str()) else {
            continue;
        };
        let link = format!("[[{}]]", stem(path));
        let row_link = (from.row.clone(), link);
        if let Some(edit) = edits.iter_mut().find(|edit| edit.path == given.record.path) {
            edit.row_links.push(row_link);
        } else {
            let mut edit = Edit::new(&given.record.path, &given.record.sha256);
            edit.row_links.push(row_link);
            edits.push(edit);
        }
    }
    let superseded = supersede(unit, verdict, &new_paths, &mut edits);
    let mut new = Vec::with_capacity(verdict.new_records.len());
    for record in &verdict.new_records {
        let path = new_paths
            .get(record.key.as_str())
            .cloned()
            .ok_or_else(|| anyhow!("new record {} has no path", record.key))?;
        new.push(new_file(
            &reading,
            record,
            path,
            superseded.get(record.key.as_str()).map(String::as_str),
        )?);
    }
    Ok(Plan { edits, new })
}

/// The edit one record's verdict makes.
fn record_edit(
    reading: &Reading<'_>,
    given: &Given<'_>,
    verdict: &RecordVerdict,
    new_paths: &BTreeMap<&str, String>,
) -> Edit {
    let record = given.record;
    let kind = record.kind.as_deref();
    let mut edit = Edit::new(&record.path, &record.sha256);
    let mut stated: Option<StatusChange<'_>> = None;
    if inventory::shape(kind) == Some(Shape::Meeting) {
        meeting_status(reading, given, verdict, &mut edit, &mut stated);
    } else if let Some(state) = verdict.state.as_deref() {
        if changes_status(kind, state, record.status.as_deref()) {
            edit.status = kind
                .and_then(|kind| status_of(kind, state))
                .map(str::to_owned);
            edit.stated = edit.status.is_some();
            stated = verdict.pointed().map(|(pointer, quote)| StatusChange {
                pointer,
                quote,
                state,
            });
        }
    }
    // A candidate takes a quote only from a message that may change its rows: any other
    // evidence bears on it, but writing it would make the record cite this thread, and so
    // escape the candidate rule from the thread's next run on.
    let mut quotes: Vec<(&str, &str)> = verdict
        .evidence
        .iter()
        .filter(|evidence| evidence.bears != "none")
        .filter(|evidence| {
            !given.candidate() || allowed(given, &evidence.pointer, Part::Row, &reading.sources)
        })
        .map(|evidence| (evidence.pointer.as_str(), evidence.quote.as_str()))
        .collect();
    if let Some(StatusChange {
        pointer,
        quote,
        state,
    }) = stated
    {
        quotes.push((pointer, quote));
        edit.changes
            .push(change_line(reading.day(pointer), state, quote, pointer));
    }
    for change in &verdict.changes {
        if change.field == "owner" {
            // The note says why nobody owns the item, so it goes when somebody does.
            let nobody = change.value.as_str().is_some_and(unowned);
            let (owner, note) = if nobody {
                let day = reading.day(&change.pointer);
                let note = format!("No owner since {day}: {}", one_line(&change.quote));
                (json!(UNASSIGNED), json!(note))
            } else {
                (change.value.clone(), Value::Null)
            };
            edit.fields.push(("owner".to_owned(), owner));
            edit.fields.push(("owner_note".to_owned(), note));
        } else {
            edit.fields
                .push((change.field.clone(), change.value.clone()));
        }
        quotes.push((&change.pointer, &change.quote));
        edit.changes.push(change_line(
            reading.day(&change.pointer),
            &change.field,
            &change.quote,
            &change.pointer,
        ));
    }
    if let Some(replacement) = &verdict.superseded_by {
        let path = new_paths
            .get(replacement.as_str())
            .cloned()
            .unwrap_or_else(|| replacement.clone());
        edit.fields
            .push(("superseded_by".to_owned(), Value::String(path)));
    }
    for row in &verdict.rows {
        quotes.push((&row.pointer, &row.quote));
        edit.rows.push(RowWrite {
            id: row.row.clone(),
            pointer: row.pointer.clone(),
            text: format!(
                "{}: {} ({})",
                reading.day(&row.pointer),
                cell_text(&row.outcome),
                row.pointer
            ),
        });
    }
    // A quote of a source that stores no text to check it against is written as a citation of
    // that source alone: the words stay out of the record, and the pointer stays in it.
    for (pointer, quote) in quotes {
        if !reading.checkable(pointer) {
            let cited = reading.cited(pointer);
            if !edit.sources.contains(&cited) {
                edit.sources.push(cited);
            }
            continue;
        }
        let tiered = reading.quote(pointer, quote);
        if !edit.quotes.iter().any(|known| same_quote(known, &tiered)) {
            edit.quotes.push(tiered);
        }
    }
    edit
}

/// A meeting's status by code's rule: `cancelled` when a message cancels it, `held` when a
/// message the answer quotes says it was or its own notes or transcript are stored,
/// `unconfirmed` with its body line when its date passed with neither, and never `closed`. One
/// already `unconfirmed` becomes `held` only from a message its record does not cite yet. A
/// candidate found only as an earlier meeting of its series keeps its status: a later
/// meeting's notes set its rows only.
fn meeting_status<'v>(
    reading: &Reading<'_>,
    given: &Given<'_>,
    verdict: &'v RecordVerdict,
    edit: &mut Edit,
    stated: &mut Option<StatusChange<'v>>,
) {
    let record = given.record;
    let earlier_only = given.candidate()
        && !given.found_by.iter().any(|found| {
            matches!(
                found,
                FoundBy::Series {
                    meeting: Meeting::Own,
                    ..
                }
            ) || !matches!(found, FoundBy::Series { .. })
        });
    if earlier_only {
        return;
    }
    let present = record.status.as_deref();
    let pointed = verdict.pointed();
    let said = |state: &'v str| {
        pointed.map(|(pointer, quote)| StatusChange {
            pointer,
            quote,
            state,
        })
    };
    // The meeting's own notes or transcript: the store's answer for what the record cites, or
    // this thread's message when join 3 found the meeting as that message's own.
    // A message that an `unconfirmed` meeting's record already cites does not make it `held` or
    // `scheduled`: a transcript of one person and eleven seconds is stored, and shows no meeting.
    // The cost is that notes filled in later under a pointer the record cites are missed.
    let judged = |pointer: &str| {
        present == Some("unconfirmed") && cites(record).any(|cited| cited == pointer)
    };
    let own_notes = (record.notes_stored == Some(true) && present != Some("unconfirmed"))
        || given.found_by.iter().any(|found| {
            matches!(found, FoundBy::Series { message, meeting: Meeting::Own, .. }
                if reading.generated(message) && !judged(message))
        });
    let passed = record
        .date
        .as_deref()
        .and_then(|day| day.parse::<NaiveDate>().ok())
        .is_some_and(|day| day < reading.today);
    // A held meeting whose own notes are stored keeps `held`: no state the model gives, however
    // well quoted, demotes it.
    if own_notes && present == Some("held") {
        return;
    }
    let held_by_notes = own_notes && present != Some("cancelled");
    let state = verdict.state.as_deref().filter(|state| {
        *state == "cancelled" || !pointed.is_some_and(|(pointer, _)| judged(pointer))
    });
    let (status, line, passed_line): (&str, Option<StatusChange<'v>>, bool) = match state {
        Some("cancelled") if pointed.is_some() => ("cancelled", said("cancelled"), false),
        Some("held") if pointed.is_some() => ("held", said("held"), false),
        _ if held_by_notes => ("held", None, false),
        _ if passed && matches!(present, None | Some("scheduled" | "open")) => {
            ("unconfirmed", None, true)
        }
        Some(state @ ("scheduled" | "unconfirmed")) => (state, said(state), false),
        _ => return,
    };
    if present != Some(status) {
        edit.status = Some(status.to_owned());
        edit.stated = line.is_some() && !(held_by_notes && status == "held");
        *stated = line;
    }
    if passed_line {
        edit.lines.push(MEETING_PASSED.to_owned());
    }
}

/// The metric series rule: in each series of the unit, the newest current value supersedes
/// every older current one, with `superseded_by` and no text. A new value older than the
/// newest is itself superseded; the map answers those, by key, with what supersedes them.
fn supersede<'v>(
    unit: &Unit,
    verdict: &'v Verdict,
    new_paths: &BTreeMap<&str, String>,
    edits: &mut Vec<Edit>,
) -> BTreeMap<&'v str, String> {
    let mut superseded = BTreeMap::new();
    for series in &unit.series {
        let minted: Vec<(&str, String, &str)> = verdict
            .new_records
            .iter()
            .filter(|new| {
                inventory::of(&new.kind).is_some_and(|kind| kind.shape == Shape::Metric)
                    && new.name.as_deref() == Some(series.name.as_str())
            })
            .filter_map(|new| {
                let path = new_paths.get(new.key.as_str())?.clone();
                new.as_of
                    .as_deref()
                    .map(|as_of| (new.key.as_str(), path, as_of))
            })
            .collect();
        if minted.is_empty() && series.current.len() < 2 {
            continue;
        }
        let newest = series
            .current
            .iter()
            .map(|current| (current.as_of.as_str(), current.path.as_str()))
            .chain(
                minted
                    .iter()
                    .map(|(_, path, as_of)| (*as_of, path.as_str())),
            )
            .max();
        let Some((newest_as_of, newest_path)) = newest else {
            continue;
        };
        for current in &series.current {
            if current.as_of.as_str() < newest_as_of {
                let mut edit = Edit::new(&current.path, &current.sha256);
                edit.status = Some("superseded".to_owned());
                edit.fields.push((
                    "superseded_by".to_owned(),
                    Value::String(newest_path.to_owned()),
                ));
                edits.retain(|known| known.path != current.path);
                edits.push(edit);
            }
        }
        for (key, _, as_of) in &minted {
            if *as_of < newest_as_of {
                superseded.insert(*key, newest_path.to_owned());
            }
        }
    }
    superseded
}

/// Where the new record `new` goes: its type's folder and its key.
///
/// # Errors
///
/// Returns an error when its type is not one the table lets the model mint.
fn new_path(new: &NewRecord) -> Result<String> {
    inventory::new_path(&new.kind, &new.key)
        .ok_or_else(|| anyhow!("new record {}: a {} is not minted", new.key, new.kind))
}

/// A path without its `.md`, as a wikilink names it.
pub(crate) fn stem(path: &str) -> &str {
    path.strip_suffix(".md").unwrap_or(path)
}

/// How many days a new meeting's stated date may be from the day its event starts, in UTC: a source
/// may state the day of another zone.
const EVENT_SLACK_DAYS: i64 = 1;

/// The Calendar event of each new meeting of `verdict` that has one, by the meeting's key: the event
/// its `event` names, or the one ctx matched the notes or the transcript to that its `event` names. A
/// message may speak of several meetings, so only the answer says which one it is of, and a quote
/// says nothing of it. A meeting whose stated day is more than one day from the event's start has
/// none, and neither has one of two that name the same event, since the event is one meeting.
fn events<'u>(
    unit: &'u Unit,
    sources: &BTreeMap<&'u str, Source<'u>>,
    verdict: &'u Verdict,
) -> BTreeMap<&'u str, &'u str> {
    let named = |new: &'u NewRecord| {
        let pointer = new.event.as_deref()?;
        let (event, start) = match unit.events.get(pointer) {
            Some(matched) => (matched.event.as_str(), matched.start),
            None => sources
                .get(pointer)
                .filter(|source| source.facts.kind == Some("calendar"))
                .map(|source| (pointer, source.ts))?,
        };
        let stated = new.date.as_deref().map(str::parse::<NaiveDate>);
        let near = match stated {
            Some(Ok(day)) => (start.date_naive() - day).num_days().abs() <= EVENT_SLACK_DAYS,
            Some(Err(_)) => false,
            None => true,
        };
        near.then_some((new.key.as_str(), event))
    };
    let named: Vec<(&str, &str)> = verdict
        .new_records
        .iter()
        .filter(|new| inventory::shape(Some(&new.kind)) == Some(Shape::Meeting))
        .filter_map(named)
        .collect();
    named
        .iter()
        .filter(|(_, event)| named.iter().filter(|(_, other)| other == event).count() == 1)
        .copied()
        .collect()
}

/// The new record `new`, at `path`, rendered from its type's template.
fn new_file(
    reading: &Reading<'_>,
    new: &NewRecord,
    path: String,
    superseded_by: Option<&str>,
) -> Result<NewFile> {
    let record_type = inventory::of(&new.kind)
        .ok_or_else(|| anyhow!("new record {}: {} is no record type", new.key, new.kind))?;
    let source_day = new
        .quotes
        .first()
        .map_or(reading.today, |quote| reading.day(&quote.pointer));
    let stated = new
        .date
        .as_deref()
        .map(|day| {
            day.parse::<NaiveDate>()
                .with_context(|| format!("new record {}: {day} is not a date", new.key))
        })
        .transpose()?;
    let status = match (record_type.shape, superseded_by) {
        (Shape::Metric, Some(_)) => "superseded",
        _ => status_of(record_type.name, &new.state).ok_or_else(|| {
            anyhow!(
                "new record {}: {} is no state of a {}",
                new.key,
                new.state,
                record_type.name
            )
        })?,
    };
    let mut fields = vec![
        ("type", Value::String(new.kind.clone())),
        ("status", Value::String(status.to_owned())),
        ("title", Value::String(one_line(&new.title))),
    ];
    let event = reading.events.get(new.key.as_str()).copied();
    let no_date = typed_fields(new, record_type, (stated, source_day), event, &mut fields);
    if let Some(by) = superseded_by {
        fields.push(("superseded_by", Value::String(by.to_owned())));
    }
    let mut front: Vec<String> = fields
        .iter()
        .flat_map(|(name, value)| field_lines(name, value))
        .collect();
    // A quote the writer cannot check is written as a citation of its source: a new record
    // whose every quote is of such a source carries its sources list and no quotes list.
    let quotes: Vec<TieredQuote> = new
        .quotes
        .iter()
        .filter(|quote| reading.checkable(&quote.pointer))
        .map(|quote| reading.quote(&quote.pointer, &quote.quote))
        .collect();
    let mut cited: Vec<CitedSource> = Vec::new();
    for quote in &new.quotes {
        if reading.checkable(&quote.pointer) {
            continue;
        }
        let source = reading.cited(&quote.pointer);
        if !cited.contains(&source) {
            cited.push(source);
        }
    }
    if !quotes.is_empty() {
        front.extend(quote_block(&quotes, 2));
    }
    if !cited.is_empty() {
        front.extend(source_block(&cited, 2));
    }
    let mut body = format!("{}\n", new.item.trim());
    if let Some(day) = no_date {
        let _ = write!(body, "\nNo date stated; review by {day}\n");
    }
    Ok(NewFile {
        content: format!("---\n{}\n---\n{body}", front.join("\n")),
        title: one_line(&new.title),
        path,
    })
}

/// The fields of a new record that its type has, after its type, status and title: an item's
/// statement, date, owner and who it waits on; a meeting's date, attendees and `event`; a
/// metric's value. An item with no stated date is reviewed 14 days after its source message,
/// which the answer names so its body can say so.
fn typed_fields(
    new: &NewRecord,
    record_type: &RecordType,
    (stated, source_day): (Option<NaiveDate>, NaiveDate),
    event: Option<&str>,
    fields: &mut Vec<(&'static str, Value)>,
) -> Option<NaiveDate> {
    let text = |value: &str| Value::String(value.to_owned());
    match record_type.shape {
        Shape::Item {
            item,
            date,
            decided_by,
            ..
        } => {
            let review = source_day + Duration::days(REVIEW_DAYS);
            fields.push((item, text(new.item.trim())));
            fields.push((date, text(&stated.unwrap_or(review).to_string())));
            let owner = new
                .owner
                .as_deref()
                .map(str::trim)
                .filter(|owner| !unowned(owner));
            if let Some(owner) = owner {
                fields.push(("owner", text(owner)));
            } else {
                let note = new
                    .owner_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|note| !note.is_empty())
                    .unwrap_or(NO_OWNER);
                fields.push(("owner", text(UNASSIGNED)));
                fields.push(("owner_note", text(&one_line(note))));
            }
            if !new.waiting_on.is_empty() {
                fields.push(("waiting_on", strings(&new.waiting_on)));
            }
            if let Some(by) = new.decided_by.as_deref().filter(|_| decided_by) {
                fields.push(("decided_by", text(by.trim())));
            }
            return stated.is_none().then_some(review);
        }
        Shape::Meeting => {
            fields.push(("date", text(&stated.unwrap_or(source_day).to_string())));
            fields.push(("attendees", strings(&new.attendees)));
            if let Some(event) = event {
                let id = event.rsplit('/').next().unwrap_or(event);
                fields.push(("event", text(event)));
                fields.push(("series", text(id.split('_').next().unwrap_or(id))));
            }
        }
        Shape::Metric => {
            fields.push(("name", text(new.name.as_deref().unwrap_or_default())));
            fields.push(("value", new.value.clone().unwrap_or(Value::Null)));
            fields.push(("unit", text(new.unit.as_deref().unwrap_or_default())));
            fields.push(("as_of", text(new.as_of.as_deref().unwrap_or_default())));
        }
        Shape::Page => {}
    }
    None
}

fn strings(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

/// `text` as it fits in a table cell: one line, with no `|`.
fn cell_text(text: &str) -> String {
    one_line(&text.replace('|', "/"))
}

fn change_line(day: NaiveDate, what: &str, quote: &str, pointer: &str) -> String {
    format!("- {day} {what}: \"{}\" ({pointer})", one_line(quote))
}

/// The puts of `plan` on the records' texts `texts`, by path, each as the unit read it: an
/// edit that leaves its record as it is puts nothing.
///
/// # Errors
///
/// Returns an error when a record the plan edits has no text, or an edit does not apply.
pub fn record_puts(plan: &Plan, texts: &BTreeMap<String, String>) -> Result<Vec<RecordFile>> {
    let mut puts = Vec::new();
    for edit in &plan.edits {
        let raw = texts
            .get(&edit.path)
            .ok_or_else(|| anyhow!("no text was read for {}", edit.path))?;
        let written = apply(raw, edit).with_context(|| format!("rendering {}", edit.path))?;
        if written != *raw {
            puts.push(RecordFile {
                content: written,
                expect_sha256: Some(edit.sha256.clone()),
                path: edit.path.clone(),
            });
        }
    }
    for file in &plan.new {
        puts.push(RecordFile {
            content: file.content.clone(),
            expect_sha256: Some(ABSENT.to_owned()),
            path: file.path.clone(),
        });
    }
    Ok(puts)
}

/// Whether `raw` is the record the unit read: its SHA-256 is `sha256`.
#[must_use]
pub fn is_read(raw: &str, sha256: &str) -> bool {
    sha256_hex(raw.as_bytes()) == sha256
}
