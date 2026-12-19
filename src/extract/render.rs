//! The renderer: code writes every byte the thread ingest puts, from the verdict, the status
//! table and each record's own text, so the same verdict on the same record gives the same
//! bytes and the server's no-op answers a resend with no commit.
//!
//! An existing record's frontmatter is edited line by line: a changed field's lines are
//! replaced where they stand, a new field goes at the end, and each new quote is appended to
//! `quotes` once. `title`, `question`, `what` and `statement` are never written. The body gets
//! one `## Changes` line per pointer and state or field, a row's outcome in its row, and, for a
//! meeting whose date passed unheld, one line saying so.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{Duration, NaiveDate};
use serde_json::Value;

use super::check::{changes_status, given, sources, Given, Source};
use super::config::Config;
use super::inventory;
use super::tier::{generated, tier, Facts};
use super::verdict::{NewRecord, RecordVerdict, Verdict};
use crate::protocol::{sha256_hex, RecordFile, ABSENT};
use crate::tree::{yaml_options, Doc};
use crate::unit::joins::{FoundBy, Meeting};
use crate::unit::meeting::{row_lines, RowKind};
use crate::unit::Unit;

/// The renderer's version, part of the extractor version: a change to what it writes changes
/// this.
pub const RENDERER_VERSION: u32 = 1;

/// The status code sets for each state the model gives, by record type. A meeting's state is
/// its status, and no state makes a meeting `closed`.
pub const STATUS_TABLE: &[(&str, &str, &str)] = &[
    ("question", "open", "open"),
    ("question", "answered", "answered"),
    ("question", "deferred", "deferred"),
    ("question", "withdrawn", "closed"),
    ("question", "moot", "closed"),
    ("question", "replaced", "superseded"),
    ("commitment", "open", "open"),
    ("commitment", "done", "completed"),
    ("commitment", "deferred", "deferred"),
    ("commitment", "withdrawn", "closed"),
    ("commitment", "replaced", "superseded"),
    ("decision", "open", "open"),
    ("decision", "decided", "decided"),
    ("decision", "deferred", "deferred"),
    ("decision", "withdrawn", "closed"),
    ("decision", "replaced", "superseded"),
    ("meeting", "scheduled", "scheduled"),
    ("meeting", "held", "held"),
    ("meeting", "unconfirmed", "unconfirmed"),
    ("meeting", "cancelled", "cancelled"),
];

/// The status a record of `kind` takes for `state`, or `None` when the type has no such state.
#[must_use]
pub fn status_of(kind: &str, state: &str) -> Option<&'static str> {
    STATUS_TABLE
        .iter()
        .find(|(of, given, _)| *of == kind && *given == state)
        .map(|(_, _, status)| *status)
}

/// The `owner_note` of a new record that names no owner, when the model gives none.
pub const NO_OWNER: &str = "No source names a person who must act";

/// The body line of a meeting whose date passed with no notes, transcript or cancellation of its
/// own stored.
pub const MEETING_PASSED: &str = "Date passed; no source read shows it was held or cancelled.";

/// How long after its source message a new record with no stated date is reviewed.
const REVIEW_DAYS: i64 = 14;

/// The fields written as plain YAML rather than quoted: an enum, or a date.
const PLAIN: &[&str] = &["type", "status", "due", "revisit_by", "date", "as_of"];

/// What one record's change does: which fields it sets, the quotes and lines it appends, and
/// the outcomes it writes in rows. [`apply`] writes it on the record's text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Edit {
    pub path: String,
    /// The SHA-256 of the record as the unit read it, which the put names.
    pub sha256: String,
    pub status: Option<String>,
    pub fields: Vec<(String, Value)>,
    pub quotes: Vec<TieredQuote>,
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

/// The facts of each pointer the unit gives a text for.
fn facts(unit: &Unit) -> BTreeMap<&str, Facts<'_>> {
    let mut facts = BTreeMap::new();
    for cited in &unit.cited {
        facts.insert(cited.pointer.as_str(), Facts::of_cited(cited));
    }
    for message in &unit.messages {
        facts.insert(message.pointer.as_str(), Facts::of_message(message));
    }
    facts
}

/// What the renderer reads of the unit.
struct Reading<'u> {
    sources: BTreeMap<&'u str, Source<'u>>,
    facts: BTreeMap<&'u str, Facts<'u>>,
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
        self.facts
            .get(pointer)
            .map_or(1, |facts| tier(facts, self.config))
    }

    fn quote(&self, pointer: &str, quote: &str) -> TieredQuote {
        TieredQuote {
            quote: one_line(quote),
            source: pointer.to_owned(),
            tier: self.tier(pointer),
        }
    }

    fn generated(&self, pointer: &str) -> bool {
        self.facts
            .get(pointer)
            .is_some_and(|facts| generated(facts, self.config))
    }
}

/// What `verdict` writes on `unit`'s records, and the records it creates. `today` decides
/// whether a meeting's date has passed.
///
/// # Errors
///
/// Returns an error when a date of the verdict is not a date.
pub fn plan(unit: &Unit, verdict: &Verdict, config: &Config, today: NaiveDate) -> Result<Plan> {
    let reading = Reading {
        sources: sources(unit),
        facts: facts(unit),
        config,
        today,
    };
    let given = given(unit);
    let new_paths: BTreeMap<&str, String> = verdict
        .new_records
        .iter()
        .map(|new| (new.key.as_str(), new_path(new)))
        .collect();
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
        let link = format!("[[{}]]", stem(&new_path(new)));
        let row_link = (from.row.clone(), link);
        if let Some(edit) = edits.iter_mut().find(|edit| edit.path == given.record.path) {
            edit.row_links.push(row_link);
        } else {
            let mut edit = Edit::new(&given.record.path, &given.record.sha256);
            edit.row_links.push(row_link);
            edits.push(edit);
        }
    }
    let superseded = supersede(unit, verdict, &mut edits);
    let mut new = Vec::with_capacity(verdict.new_records.len());
    for record in &verdict.new_records {
        new.push(new_file(
            &reading,
            record,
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
    // The state's message, its quote and the state word, when the verdict changes the status.
    let mut stated: Option<(&str, &str, &str)> = None;
    let pointed = verdict
        .state_pointer
        .as_deref()
        .zip(verdict.state_quote.as_deref());
    if kind == Some("meeting") {
        meeting_status(reading, given, verdict, &mut edit, &mut stated);
    } else if let Some(state) = verdict.state.as_deref() {
        if changes_status(kind, state, record.status.as_deref()) {
            edit.status = kind
                .and_then(|kind| status_of(kind, state))
                .map(str::to_owned);
            if let Some((pointer, quote)) = pointed {
                stated = Some((pointer, quote, state));
            }
        }
    }
    let mut quotes: Vec<(&str, &str)> = verdict
        .evidence
        .iter()
        .filter(|evidence| evidence.bears != "none")
        .map(|evidence| (evidence.pointer.as_str(), evidence.quote.as_str()))
        .collect();
    if let Some((pointer, quote, state)) = stated {
        quotes.push((pointer, quote));
        edit.changes
            .push(change_line(reading.day(pointer), state, quote, pointer));
    }
    for change in &verdict.changes {
        edit.fields
            .push((change.field.clone(), change.value.clone()));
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
    for (pointer, quote) in quotes {
        let tiered = reading.quote(pointer, quote);
        if !edit.quotes.iter().any(|known| same_quote(known, &tiered)) {
            edit.quotes.push(tiered);
        }
    }
    edit
}

/// A meeting's status by code's rule: `cancelled` when a message cancels it, `held` when its
/// own notes or transcript are stored, `unconfirmed` with its body line when its date passed
/// with neither, and never `closed`. A candidate found only as an earlier meeting of its series
/// keeps its status: a later meeting's notes set its rows only.
fn meeting_status<'v>(
    reading: &Reading<'_>,
    given: &Given<'_>,
    verdict: &'v RecordVerdict,
    edit: &mut Edit,
    stated: &mut Option<(&'v str, &'v str, &'v str)>,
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
    let pointed = verdict
        .state_pointer
        .as_deref()
        .zip(verdict.state_quote.as_deref());
    let cites = record
        .first_source
        .iter()
        .map(|quote| quote.pointer.as_str())
        .chain(record.quotes.iter().map(|quote| quote.pointer.as_str()))
        .chain(record.other_quotes.iter().map(String::as_str));
    let own_notes = cites.into_iter().any(|pointer| reading.generated(pointer))
        || given.found_by.iter().any(|found| {
            matches!(found, FoundBy::Series { message, meeting: Meeting::Own, .. } if reading.generated(message))
        });
    let passed = record
        .date
        .as_deref()
        .and_then(|day| day.parse::<NaiveDate>().ok())
        .is_some_and(|day| day < reading.today);
    let (status, line, passed_line): (&str, Option<(&'v str, &'v str, &'v str)>, bool) =
        match verdict.state.as_deref() {
            Some("cancelled") if pointed.is_some() => (
                "cancelled",
                pointed.map(|(pointer, quote)| (pointer, quote, "cancelled")),
                false,
            ),
            _ if own_notes && present != Some("cancelled") => (
                "held",
                pointed
                    .filter(|_| verdict.state.as_deref() == Some("held"))
                    .map(|(pointer, quote)| (pointer, quote, "held")),
                false,
            ),
            _ if passed && matches!(present, None | Some("scheduled" | "open")) => {
                ("unconfirmed", None, true)
            }
            Some(state @ ("scheduled" | "unconfirmed")) => (
                state,
                pointed.map(|(pointer, quote)| (pointer, quote, state)),
                false,
            ),
            _ => return,
        };
    if present != Some(status) {
        edit.status = Some(status.to_owned());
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
    edits: &mut Vec<Edit>,
) -> BTreeMap<&'v str, String> {
    let mut superseded = BTreeMap::new();
    for series in &unit.series {
        let minted: Vec<(&str, String, &str)> = verdict
            .new_records
            .iter()
            .filter(|new| new.kind == "metric" && new.name.as_deref() == Some(series.name.as_str()))
            .filter_map(|new| {
                new.as_of
                    .as_deref()
                    .map(|as_of| (new.key.as_str(), new_path(new), as_of))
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

/// The folder a new record of `kind` goes in.
fn folder(kind: &str) -> &'static str {
    match kind {
        "question" => "questions",
        "commitment" => "commitments",
        "decision" => "decisions",
        "meeting" => "meetings",
        _ => "metrics",
    }
}

fn new_path(new: &NewRecord) -> String {
    format!("{}/{}.md", folder(&new.kind), new.key)
}

/// A path without its `.md`, as a wikilink names it.
fn stem(path: &str) -> &str {
    path.strip_suffix(".md").unwrap_or(path)
}

/// The new record `new`, rendered from its type's template.
fn new_file(
    reading: &Reading<'_>,
    new: &NewRecord,
    superseded_by: Option<&str>,
) -> Result<NewFile> {
    let path = new_path(new);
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
    let status = match (new.kind.as_str(), superseded_by) {
        ("metric", Some(_)) => "superseded",
        ("metric", None) => "current",
        (kind, _) => status_of(kind, &new.state).ok_or_else(|| {
            anyhow!(
                "new record {}: {} is no state of a {kind}",
                new.key,
                new.state
            )
        })?,
    };
    let mut fields = vec![
        ("type", Value::String(new.kind.clone())),
        ("status", Value::String(status.to_owned())),
        ("title", Value::String(one_line(&new.title))),
    ];
    let no_date = typed_fields(new, stated, source_day, &mut fields);
    if let Some(by) = superseded_by {
        fields.push(("superseded_by", Value::String(by.to_owned())));
    }
    let mut front: Vec<String> = fields
        .iter()
        .flat_map(|(name, value)| field_lines(name, value))
        .collect();
    let quotes: Vec<TieredQuote> = new
        .quotes
        .iter()
        .map(|quote| reading.quote(&quote.pointer, &quote.quote))
        .collect();
    front.extend(quote_block(&quotes, 2));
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

/// The fields of a new record that its type has, after its type, status and title: the item,
/// its date, owner and who it waits on; a meeting's date, attendees and event; a metric's
/// value. A question, commitment or decision with no stated date is reviewed 14 days after its
/// source message, which the answer names so its body can say so.
fn typed_fields(
    new: &NewRecord,
    stated: Option<NaiveDate>,
    source_day: NaiveDate,
    fields: &mut Vec<(&'static str, Value)>,
) -> Option<NaiveDate> {
    let text = |value: &str| Value::String(value.to_owned());
    match new.kind.as_str() {
        "question" | "commitment" | "decision" => {
            let (item_field, date_field) = match new.kind.as_str() {
                "question" => ("question", "revisit_by"),
                "commitment" => ("what", "due"),
                _ => ("statement", "revisit_by"),
            };
            let review = source_day + Duration::days(REVIEW_DAYS);
            fields.push((item_field, text(new.item.trim())));
            fields.push((date_field, text(&stated.unwrap_or(review).to_string())));
            let owner = new
                .owner
                .as_deref()
                .map(str::trim)
                .filter(|owner| !owner.is_empty());
            if let Some(owner) = owner {
                fields.push(("owner", text(owner)));
            } else {
                let note = new
                    .owner_note
                    .as_deref()
                    .map(str::trim)
                    .filter(|note| !note.is_empty())
                    .unwrap_or(NO_OWNER);
                fields.push(("owner", text("unassigned")));
                fields.push(("owner_note", text(&one_line(note))));
            }
            if !new.waiting_on.is_empty() {
                fields.push(("waiting_on", strings(&new.waiting_on)));
            }
            return stated.is_none().then_some(review);
        }
        "meeting" => {
            fields.push(("date", text(&stated.unwrap_or(source_day).to_string())));
            fields.push(("attendees", strings(&new.attendees)));
            if let Some(event) = &new.event {
                let id = event.rsplit('/').next().unwrap_or(event);
                fields.push(("event", text(event)));
                fields.push(("series", text(id.split('_').next().unwrap_or(id))));
            }
        }
        _ => {
            fields.push(("name", text(new.name.as_deref().unwrap_or_default())));
            fields.push(("value", new.value.clone().unwrap_or(Value::Null)));
            fields.push(("unit", text(new.unit.as_deref().unwrap_or_default())));
            fields.push(("as_of", text(new.as_of.as_deref().unwrap_or_default())));
        }
    }
    None
}

fn strings(items: &[String]) -> Value {
    Value::Array(items.iter().cloned().map(Value::String).collect())
}

/// `text` as one line: each run of whitespace one space.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` as it fits in a table cell: one line, with no `|`.
fn cell_text(text: &str) -> String {
    one_line(&text.replace('|', "/"))
}

fn change_line(day: NaiveDate, what: &str, quote: &str, pointer: &str) -> String {
    format!("- {day} {what}: \"{}\" ({pointer})", one_line(quote))
}

/// A YAML scalar: plain for an enum or a date, the literal `unassigned` and a number, and
/// double-quoted otherwise, which YAML reads as JSON writes it.
fn scalar(name: &str, value: &Value) -> String {
    match value {
        Value::String(text)
            if PLAIN.contains(&name) || (name == "owner" && text == "unassigned") =>
        {
            text.clone()
        }
        Value::String(text) => serde_json::to_string(text).unwrap_or_default(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// The lines of one top-level field.
fn field_lines(name: &str, value: &Value) -> Vec<String> {
    match value {
        Value::Array(items) => {
            let mut lines = vec![format!("{name}:")];
            lines.extend(items.iter().map(|item| format!("  - {}", scalar("", item))));
            lines
        }
        other => vec![format!("{name}: {}", scalar(name, other))],
    }
}

/// A `quotes:` block, its items indented by `indent`.
fn quote_block(quotes: &[TieredQuote], indent: usize) -> Vec<String> {
    let mut lines = vec!["quotes:".to_owned()];
    lines.extend(quote_items(quotes, indent));
    lines
}

fn quote_items(quotes: &[TieredQuote], indent: usize) -> Vec<String> {
    let pad = " ".repeat(indent);
    quotes
        .iter()
        .flat_map(|quote| {
            [
                format!(
                    "{pad}- quote: {}",
                    serde_json::to_string(&quote.quote).unwrap_or_default()
                ),
                format!(
                    "{pad}  source: {}",
                    serde_json::to_string(&quote.source).unwrap_or_default()
                ),
                format!("{pad}  tier: {}", quote.tier),
            ]
        })
        .collect()
}

fn same_quote(left: &TieredQuote, right: &TieredQuote) -> bool {
    left.source == right.source && one_line(&left.quote) == one_line(&right.quote)
}

/// A record's text split at its frontmatter: the frontmatter's lines, and the body.
fn split(raw: &str) -> Result<(Vec<String>, String)> {
    let Some(rest) = raw.strip_prefix("---\n") else {
        bail!("the record has no frontmatter");
    };
    let end = if rest.starts_with("---\n") || rest == "---" {
        0
    } else {
        rest.find("\n---\n")
            .map(|at| at + 1)
            .or_else(|| rest.strip_suffix("\n---").map(|front| front.len() + 1))
            .ok_or_else(|| anyhow!("the record's frontmatter never closes"))?
    };
    let front = rest.get(..end).unwrap_or_default();
    let body = rest
        .get(end..)
        .and_then(|after| after.strip_prefix("---"))
        .map(|after| after.strip_prefix('\n').unwrap_or(after))
        .unwrap_or_default();
    Ok((front.lines().map(str::to_owned).collect(), body.to_owned()))
}

/// Whether a frontmatter line starts a top-level field, and its name.
fn key_of(line: &str) -> Option<&str> {
    let (name, _) = line.split_once(':')?;
    (!name.is_empty()
        && !line.starts_with([' ', '\t', '-', '#'])
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '_' | '-')))
    .then_some(name)
}

/// The lines of the field `name`: its key line and every line under it.
fn block(front: &[String], name: &str) -> Option<std::ops::Range<usize>> {
    let start = front.iter().position(|line| key_of(line) == Some(name))?;
    let end = front
        .iter()
        .enumerate()
        .skip(start + 1)
        .find(|(_, line)| {
            !(line.starts_with([' ', '\t'])
                || line.starts_with("- ")
                || line.as_str() == "-"
                || line.is_empty())
        })
        .map_or(front.len(), |(index, _)| index);
    // Trailing blank lines belong to no field.
    let mut end = end;
    while end > start + 1 && front.get(end - 1).is_some_and(String::is_empty) {
        end -= 1;
    }
    Some(start..end)
}

/// Sets the field `name` to `lines`, where it stands or at the end.
fn set_field(front: &mut Vec<String>, name: &str, lines: Vec<String>) {
    match block(front, name) {
        Some(range) => {
            front.splice(range, lines);
        }
        None => front.extend(lines),
    }
}

/// Appends `quotes` the record does not hold yet to its `quotes` list.
fn append_quotes(front: &mut Vec<String>, quotes: &[TieredQuote]) -> Result<()> {
    let text = front.join("\n");
    let parsed = if text.trim().is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        yaml_value(&text).context("reading the record's frontmatter")?
    };
    let text_of =
        |value: Option<&Value>| value.and_then(Value::as_str).unwrap_or_default().to_owned();
    let listed: Vec<TieredQuote> = parsed
        .get("quotes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|item| TieredQuote {
            quote: text_of(item.get("quote")),
            source: text_of(item.get("source")),
            tier: item
                .get("tier")
                .and_then(Value::as_u64)
                .and_then(|tier| u8::try_from(tier).ok())
                .unwrap_or(1),
        })
        .collect();
    let singular = parsed.get("source").map(|source| TieredQuote {
        quote: text_of(parsed.get("quote")),
        source: text_of(Some(source)),
        tier: 1,
    });
    let fresh: Vec<TieredQuote> = quotes
        .iter()
        .filter(|quote| {
            !listed
                .iter()
                .chain(singular.iter())
                .any(|known| same_quote(known, quote))
        })
        .cloned()
        .collect();
    if fresh.is_empty() {
        return Ok(());
    }
    match block(front, "quotes") {
        Some(range)
            if front
                .get(range.start)
                .is_some_and(|line| line.trim_end() == "quotes:") =>
        {
            let indent = front
                .get(range.start + 1..range.end)
                .and_then(|lines| {
                    lines
                        .iter()
                        .find(|line| line.trim_start().starts_with('-'))
                        .map(|line| line.len() - line.trim_start().len())
                })
                .unwrap_or(2);
            let at = range.end;
            front.splice(at..at, quote_items(&fresh, indent));
        }
        // A list written inline is written again as a block, with the new quotes after.
        Some(range) => {
            let mut all = listed;
            all.extend(fresh);
            front.splice(range, quote_block(&all, 2));
        }
        None => front.extend(quote_block(&fresh, 2)),
    }
    Ok(())
}

/// `edit` written on the record text `raw`. A record that already holds everything the edit
/// writes comes back byte for byte.
///
/// # Errors
///
/// Returns an error when the record has no frontmatter, or its frontmatter does not parse.
pub fn apply(raw: &str, edit: &Edit) -> Result<String> {
    let (original_front, body) = split(raw)?;
    let mut front = original_front.clone();
    if let Some(status) = &edit.status {
        set_field(
            &mut front,
            "status",
            field_lines("status", &Value::String(status.clone())),
        );
    }
    for (name, value) in &edit.fields {
        let lines = field_lines(name, value);
        let current =
            block(&front, name).and_then(|range| front.get(range).map(<[String]>::to_vec));
        if current.as_deref() != Some(lines.as_slice()) {
            set_field(&mut front, name, lines);
        }
    }
    if !edit.quotes.is_empty() {
        append_quotes(&mut front, &edit.quotes)?;
    }
    let new_body = edit_body(&body, edit)?;
    if front == original_front && new_body == body {
        return Ok(raw.to_owned());
    }
    let front_text = if front == original_front {
        raw.strip_prefix("---\n")
            .and_then(|rest| rest.get(..rest.len() - body.len()))
            .map_or_else(|| format!("{}\n---\n", front.join("\n")), str::to_owned)
    } else {
        format!("{}\n---\n", front.join("\n"))
    };
    Ok(format!("---\n{front_text}{new_body}"))
}

/// The body with the edit's rows, row links, lines and `## Changes` lines written in.
fn edit_body(body: &str, edit: &Edit) -> Result<String> {
    let mut lines: Vec<String> = body.lines().map(str::to_owned).collect();
    let mut changed = false;
    if !edit.rows.is_empty() || !edit.row_links.is_empty() {
        let rows = row_lines(body)?;
        let mut writes: Vec<(usize, RowKind, Result<&RowWrite, &str>)> = Vec::new();
        for write in &edit.rows {
            if let Some(row) = rows.iter().find(|row| row.id == write.id) {
                writes.push((row.line, row.kind, Ok(write)));
            }
        }
        for (id, wikilink) in &edit.row_links {
            if let Some(row) = rows
                .iter()
                .find(|row| row.id == *id && row.kind == RowKind::Table)
            {
                writes.push((row.line, row.kind, Err(wikilink.as_str())));
            }
        }
        // From the bottom up, so a line inserted under a row moves no row above it.
        writes.sort_by_key(|write| std::cmp::Reverse(write.0));
        for (at, kind, write) in writes {
            changed |= match write {
                Ok(write) => write_outcome(&mut lines, at, kind, write),
                Err(wikilink) => {
                    let held = lines.get(at).is_some_and(|row| row.contains(wikilink));
                    !held && end_cell(&mut lines, at, &format!(" {wikilink}"))
                }
            };
        }
    }
    for extra in &edit.lines {
        if !lines.iter().any(|line| line == extra) {
            if lines.last().is_some_and(|line| !line.is_empty()) {
                lines.push(String::new());
            }
            lines.push(extra.clone());
            changed = true;
        }
    }
    let fresh: Vec<String> = edit
        .changes
        .iter()
        .filter(|change| !lines.iter().any(|line| line == *change))
        .cloned()
        .collect();
    if !fresh.is_empty() {
        changed = true;
        append_changes(&mut lines, fresh);
    }
    if !changed {
        return Ok(body.to_owned());
    }
    Ok(format!("{}\n", lines.join("\n")))
}

/// Appends `fresh` to the body's `## Changes` section, which it starts at the end when the body
/// has none.
fn append_changes(lines: &mut Vec<String>, fresh: Vec<String>) {
    let Some(heading) = lines
        .iter()
        .position(|line| line.trim_end() == "## Changes")
    else {
        if lines.last().is_some_and(|line| !line.is_empty()) {
            lines.push(String::new());
        }
        lines.push("## Changes".to_owned());
        lines.push(String::new());
        lines.extend(fresh);
        return;
    };
    let next = lines
        .iter()
        .enumerate()
        .skip(heading + 1)
        .find(|(_, line)| line.starts_with('#'))
        .map_or(lines.len(), |(index, _)| index);
    let mut at = next;
    while at > heading + 1 && lines.get(at - 1).is_some_and(String::is_empty) {
        at -= 1;
    }
    lines.splice(at..at, fresh);
}

/// Writes `write`'s outcome in the row at line `at`: as one indented line under a numbered row,
/// or at the end of a table row's last cell; whether the body changed.
fn write_outcome(lines: &mut Vec<String>, at: usize, kind: RowKind, write: &RowWrite) -> bool {
    let marker = format!("({})", write.pointer);
    if kind == RowKind::Table {
        let held = lines
            .get(at)
            .is_some_and(|row| row.contains("; outcome ") && row.contains(&marker));
        return !held && end_cell(lines, at, &format!("; outcome {}", write.text));
    }
    let mut under = at + 1;
    while lines
        .get(under)
        .is_some_and(|next| !next.is_empty() && next.starts_with(char::is_whitespace))
    {
        under += 1;
    }
    let written = lines.get(at + 1..under).is_some_and(|below| {
        below
            .iter()
            .any(|line| line.trim_start().starts_with("Outcome ") && line.contains(&marker))
    });
    if written {
        return false;
    }
    lines.insert(under, format!("   Outcome {}", write.text));
    true
}

/// Appends `addition` to the end of the last cell of the table row at line `at`; whether the
/// row changed.
fn end_cell(lines: &mut [String], at: usize, addition: &str) -> bool {
    let Some(row) = lines.get_mut(at) else {
        return false;
    };
    let trimmed = row.trim_end();
    let open = trimmed.strip_suffix('|').unwrap_or(trimmed).trim_end();
    *row = format!("{open}{addition} |");
    true
}

/// YAML text as JSON, read as ctx reads a record's frontmatter.
///
/// # Errors
///
/// Returns an error when the text is not YAML.
pub fn yaml_value(text: &str) -> Result<Value> {
    serde_saphyr::from_str_with_options(text, yaml_options()).map_err(Into::into)
}

/// What the tree's schema for its type finds wrong with the record `content`; each schema is
/// `(type, YAML text)`. A record of a type with no schema has nothing found.
///
/// # Errors
///
/// Returns an error when a schema is not YAML or does not build.
pub fn schema_findings(content: &str, schemas: &[(String, String)]) -> Result<Vec<String>> {
    let doc = Doc::from_text("record.md".into(), content.to_owned());
    if doc.front_error.is_some() {
        return Ok(vec!["the frontmatter does not parse".to_owned()]);
    }
    let Some(kind) = doc.front.kind.as_deref() else {
        return Ok(Vec::new());
    };
    let Some((_, text)) = schemas.iter().find(|(of, _)| of == kind) else {
        return Ok(Vec::new());
    };
    let schema = yaml_value(text).with_context(|| format!("parsing the {kind} schema"))?;
    let validator = jsonschema::draft202012::options()
        .should_validate_formats(true)
        .build(&schema)
        .map_err(|error| anyhow!("building the {kind} schema: {error}"))?;
    let instance = doc.frontmatter_json()?;
    Ok(validator
        .iter_errors(&instance)
        .map(|error| {
            let at = error.instance_path().to_string();
            format!("{} {error}", if at.is_empty() { "/" } else { &at })
        })
        .collect())
}

/// The index page that links a thread's new records, and its title: one page per GitHub
/// repository and per Slack channel, and one a month for every other source, by the month of
/// the thread's newest message (`YYYY-MM`).
#[must_use]
pub fn container_page(thread_key: &str, month: &str) -> (String, String) {
    let safe = |text: &str| -> String {
        text.chars()
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | '-') {
                    character
                } else {
                    '-'
                }
            })
            .collect()
    };
    let (scheme, rest) = thread_key.split_once(':').unwrap_or(("source", thread_key));
    match scheme {
        "github" => {
            let repository = rest.split(['#', '@']).next().unwrap_or(rest);
            (
                format!("indexes/github-{}.md", safe(&repository.replace('/', "-"))),
                format!("GitHub {repository}: records the thread ingest added"),
            )
        }
        "slack" => {
            let channel = rest.split('/').next().unwrap_or(rest);
            (
                format!("indexes/slack-{}.md", safe(channel)),
                format!("Slack {channel}: records the thread ingest added"),
            )
        }
        _ => {
            let (name, label) = match scheme {
                "gmail" => ("gmail", "Gmail"),
                "drive" => ("drive", "Drive"),
                "gcal" | "calendar" => ("calendar", "Calendar"),
                other => (other, other),
            };
            (
                format!("indexes/{}-{month}.md", safe(name)),
                format!("{label} {month}: records the thread ingest added"),
            )
        }
    }
}

/// A page as the change read it: its path, and its text and SHA-256 when the tree holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Page {
    pub path: String,
    pub text: Option<String>,
    pub sha256: Option<String>,
}

/// The puts that link `new` from the container `page` titled `title`, appending each link
/// line once; and, when the page is new, `index.md`'s put that links the page.
///
/// # Errors
///
/// Returns an error when the page is new and the tree has no `index.md` to link it from.
pub fn link_puts(
    new: &[NewFile],
    page: &Page,
    title: &str,
    index: &Page,
) -> Result<Vec<RecordFile>> {
    if new.is_empty() {
        return Ok(Vec::new());
    }
    let lines: Vec<String> = new
        .iter()
        .map(|file| format!("- [[{}]] — {}", stem(&file.path), file.title))
        .collect();
    // An existing page takes the lines it lacks; a new one links them, and `index.md` links it.
    let appended = |text: &str, sha256: &str, path: &str, lines: &[String]| {
        let content = append_lines(text, lines);
        (content != text).then(|| RecordFile {
            content,
            expect_sha256: Some(sha256.to_owned()),
            path: path.to_owned(),
        })
    };
    if let (Some(text), Some(sha256)) = (&page.text, &page.sha256) {
        return Ok(appended(text, sha256, &page.path, &lines)
            .into_iter()
            .collect());
    }
    let (Some(index_text), Some(index_sha256)) = (&index.text, &index.sha256) else {
        bail!(
            "the tree has no index.md to link the new page {} from",
            page.path
        );
    };
    let mut puts = vec![RecordFile {
        content: format!(
            "---\ntype: index\ntitle: {}\n---\n# {title}\n\n{}\n",
            serde_json::to_string(title).unwrap_or_default(),
            lines.join("\n")
        ),
        expect_sha256: Some(ABSENT.to_owned()),
        path: page.path.clone(),
    }];
    puts.extend(appended(
        index_text,
        index_sha256,
        &index.path,
        &[format!("- [[{}]]", stem(&page.path))],
    ));
    Ok(puts)
}

/// `text` with each of `lines` it does not hold appended.
fn append_lines(text: &str, lines: &[String]) -> String {
    let held: BTreeSet<&str> = text.lines().collect();
    let fresh: Vec<&String> = lines
        .iter()
        .filter(|line| !held.contains(line.as_str()))
        .collect();
    if fresh.is_empty() {
        return text.to_owned();
    }
    let mut appended = text.to_owned();
    if !appended.is_empty() && !appended.ends_with('\n') {
        appended.push('\n');
    }
    for line in fresh {
        appended.push_str(line);
        appended.push('\n');
    }
    appended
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
