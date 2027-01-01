//! `ctx settle`: closes an open record once the items it tracks are settled and the model reads
//! that they settle it.
//!
//! The tree's `[settle]` table ([`SettleConfig`]) maps a record type and the status of an item it
//! tracks, as the context source answers it, to the record's new status. A record tracks the
//! items its own text names: the subjects its body and its frontmatter name, its provenance
//! (`source`, `sources`, `quote`, `quotes`) left out and no thread it cites read
//! ([`Scope::Tracked`]). A record that tracks nothing is read against the GitHub items its
//! provenance cites, where it was raised ([`Scope::Raised`]), when each of them is a pull request, or
//! an issue whose closer wrote there as they closed it.
//! A commitment or a question can close only when each of those items has a status its type maps.
//! When they map to more than one status, a status other than `closed` wins over `closed` (a merged
//! pull request and the issue it closed make a commitment `completed`); any other mix closes
//! nothing.
//!
//! A record often names an item it does not turn on, and no field says so. So the model reads each
//! record that can close, with its items, what was written as each issue among them was closed, and
//! the subjects that came back with no item, and answers whether the items settle it ([`matter`]). When they do, the record gains the status,
//! one body line for each item, `Closed by state: <ref> is <status> (read <UTC date>)`, and the
//! item's web address as a tier 3 source of that line. When they do not, it stays open and gains
//! one line, `Still open: <ref> is <status> (read <UTC date>): <reason>`, and no later pass asks
//! about it again while its items keep those states. A record whose call failed is unreadable, and
//! after [`FAILED_CALLS`] such calls in a row the pass asks no more and ends with exit code 1.
//!
//! A record the context source is unavailable for is unreadable. A pass with
//! [`UNAVAILABLE_RECORDS`] such records ends with exit code 1, so the next run reads them again: the
//! source's program may have used up what its account may ask in an hour. Fewer do not fail it,
//! since the source may never answer for one of them. After [`UNAVAILABLE_RECORDS`] in a row the
//! pass reads no more records.
//!
//! A record a read failed for is unreadable too. Before it is counted so, the pass asks the
//! server for something else, for as long as a command waits for an answer: a server that gives
//! none ends the pass with exit code 1, and one that does is asked for the record once more. A pass
//! that so failed to read more than half its records ends with exit code 1 as well. Fewer do not fail it: the
//! runner reads no later slice until one that failed passes, so a record the server can never
//! answer for would hold up every other.
//!
//! A record is left as it is, and counted left with no line, when it names no item and was not
//! raised on such items alone, when one of its items has a status the table's `open` list names
//! (an item still open: `open` alone when the list is unset), or when the table names no rule for
//! its type. It is left and counted unreadable, with why,
//! when no subject came back with an item, an item is `unknown` or has a status the table neither
//! maps nor lists as open, its items map to two statuses other than `closed`, or it names as many
//! subjects as one context read sends.
//!
//! With the table's `meeting` rule, the daily pass also marks a meeting still `open` or
//! `scheduled` that is dated before the day of the ingest marker's window end and none of whose
//! cited threads holds its own stored notes or transcript ([`meeting::holds_own_notes`]): notes
//! titled as a meeting assistant titles them ([`crate::thread::notes_time`]) or a message of a
//! stream the tree's `extract.toml` lists as transcripts
//! ([`crate::extract_toml::transcript_streams`]), which the rule needs, made at a Calendar event
//! the meeting cites or, when it cites none, on its date, as the title's day or UTC day, or the
//! recording's day in the tree's zone ([`crate::extract_toml::meetings_zone`]) or UTC. A later
//! meeting's notes are never an earlier meeting's own. Its date passing is no evidence of what
//! happened, so the rule sets the status it names, `unconfirmed`, never `held` or `closed`.
//!
//! The pass runs on the client and reaches the server only through routes it already has: the
//! reads `rules`, `open`, `record show`, `thread` and `marker show`, the scoped context read, and
//! the guarded record put. It reads every list it works from before it writes, and a read it
//! cannot make, an unreadable `extract.toml` among them, stops it with nothing written. A record
//! another writer changed since the pass read it is read again once; a meeting changed since the
//! pass listed it is left for the next pass.
//!
//! `--hourly` reads the open records each person the table names owns or waits on; `--daily`
//! one of 24 slices of every open record and meeting, by the first byte of each path's SHA-256
//! modulo 24, so a day of slices covers each once.
//!
//! With the table's `revisit` key, `--daily` judges its records with the revisit judge
//! ([`revisit`]) in the matter judge's place: its slice also holds the decided decisions whose
//! `revisit_by` passed and the live metrics (`ctx open --kind standing`), and the model may close
//! a record, give it an item that tracks it, or add a note, on evidence newer than the newest
//! message it cites, each piece quoted and checked in code. It needs a server of
//! [`protocol::REVISIT_SINCE`] or later. `--hourly` is unchanged.

mod edit;
mod judge;
mod matter;
pub(crate) mod meeting;
mod revisit;

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{NaiveDate, Timelike as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::config::{MeetingSettle, SettleConfig, TreeConfig};
use crate::context_source::{Limits, Scope};
use crate::extract::model::Model;
use crate::extract_toml::EXTRACT_FILE;
use crate::open::{is_listed, OpenKind};
use crate::output::{self, printable, Outcome, Sink};
use crate::pointer::Schemes;
use crate::protocol::{self, Refused};
use crate::remote::{Client, Written};
use crate::tree::Doc;
use crate::windows::WindowId;
use edit::{edited, Quote};
pub(crate) use judge::{is_the_items, is_the_items_elsewhere};

/// The sentence a meeting the rule marks gains, before its read date: the ingest skill's own for
/// that status, so both writers mark a meeting with one text.
pub const DATE_PASSED: &str = "Date passed; no source read shows it was held or cancelled.";

/// How the line a closed record gains for each item starts, `Closed by state: <ref> is <status>
/// (read <UTC date>)`, by which a later pass knows a pass closed it.
pub const CLOSED_BY_STATE: &str = "Closed by state:";

/// How the line starts that a record gains when the model reads that its settled items do not
/// settle it: `Still open: <ref> is <status>[, …] (read <UTC date>): <reason>`. A later pass knows
/// by it that these items in these states were read, and no subject of a record is taken from it.
pub const STILL_OPEN: &str = "Still open:";

/// How the line starts that the revisit judge adds to a record it tracks or notes:
/// `Revisited: <line> (read <UTC date>; cites <what it cites>)`. No subject of a record is taken
/// from it.
pub const REVISITED: &str = "Revisited:";

/// How the line starts that the revisit judge adds to a record it closes, in the form of a
/// [`REVISITED`] line. An open record that holds one was reopened after the judge closed it: the
/// judge closes it again only on evidence newer than that line, and the hourly judge does not.
pub const REVISIT_CLOSED: &str = "Revisited and closed:";

/// `text` with no source pointer in it: `github:acme/widgets#12` reads `acme/widgets#12`. The
/// server takes each pointer in a record for a citation and refuses the write of one whose message
/// its store does not hold, as of most items a record names, so what a pass writes about an item
/// names it in this form.
fn uncited(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut end = 0;
    for found in Schemes::new([]).find_all(text) {
        plain.push_str(text.get(end..found.start).unwrap_or_default());
        let pointer = text.get(found.start..found.end).unwrap_or_default();
        let (_, locator) = pointer.split_once(':').unwrap_or_default();
        plain.push_str(locator.trim_start_matches('/'));
        end = found.end;
    }
    plain.push_str(text.get(end..).unwrap_or_default());
    plain
}

/// Whether `line` is one `ctx settle` wrote with the model's words ([`STILL_OPEN`],
/// [`REVISITED`], [`REVISIT_CLOSED`]): it names nothing the record tracks or rests on, so no
/// subject of a record is taken from it.
#[must_use]
pub fn is_judged_line(line: &str) -> bool {
    [STILL_OPEN, REVISITED, REVISIT_CLOSED]
        .iter()
        .any(|start| line.starts_with(start))
}

/// The calls in a row that fail past their retries before a pass asks the model no more and ends
/// with exit code 1, so its runner tries it again.
const FAILED_CALLS: u8 = 3;

/// The records of a pass the context source is unavailable for that make it end with exit code 1, so
/// its runner tries it again, and, in a row, make it read no more records.
const UNAVAILABLE_RECORDS: usize = 3;

/// The part of the time a command has for sending requests again that one record has: a fifteenth,
/// one minute.
const RECORD_SHARE: u32 = 15;

/// The slices of the daily pass: one for each hour of a UTC day.
pub const SLICES: u8 = 24;

/// The record status that gives way to any other a record's items map to.
const CLOSED: &str = "closed";

/// Arguments of `ctx settle`.
#[derive(clap::Args, Debug, PartialEq, Eq)]
#[command(group(clap::ArgGroup::new("pass").required(true).args(["hourly", "daily"])))]
pub struct SettleArgs {
    /// Read the open records each person `[settle] people` names owns or waits on.
    #[arg(long)]
    pub hourly: bool,
    /// Read one slice of every open record, and of the meetings when the table has a meeting
    /// rule: the records whose path's SHA-256 starts with a byte that is the slice, modulo 24.
    #[arg(long)]
    pub daily: bool,
    /// With --daily: the slice, from 0 to 23, or `all` for every record. Omitted, the current UTC
    /// hour.
    #[arg(long, value_name = "0-23|all", requires = "daily", value_parser = parse_slice)]
    pub slice: Option<Slice>,
    /// Say what the pass would change, and write nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// Which records a daily pass reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slice {
    /// Every open record and meeting.
    All,
    /// The records whose path [`slice_of`] gives this slice.
    Hour(u8),
}

fn parse_slice(value: &str) -> std::result::Result<Slice, String> {
    if value == "all" {
        return Ok(Slice::All);
    }
    match value.parse::<u8>() {
        Ok(hour) if hour < SLICES => Ok(Slice::Hour(hour)),
        _ => Err("a slice is a whole number from 0 to 23, or `all`".to_owned()),
    }
}

/// The daily slice a record's path falls in: the first byte of its SHA-256, modulo 24.
#[must_use]
pub fn slice_of(path: &str) -> u8 {
    Sha256::digest(path.as_bytes())
        .first()
        .map_or(0, |byte| byte % SLICES)
}

fn in_slice(slice: Slice, path: &str) -> bool {
    match slice {
        Slice::All => true,
        Slice::Hour(hour) => slice_of(path) == hour,
    }
}

/// What the server's rules answer carries as `settle` (`ctx --json rules`): the tree's
/// `[settle]` table, and, when it has a meeting rule, the transcript list and zone of its
/// `extract.toml`. The answer is `null` for a tree with no table, and a server older than the
/// pass names none.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub table: SettleConfig,
    /// `[meetings] transcript_streams` of the tree's `extract.toml`, read only for a meeting
    /// rule: every stored message of one of these streams is a meeting transcript.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript_streams: Vec<String>,
    /// `[meetings] zone` of the tree's `extract.toml`, read only for a meeting rule: the IANA
    /// time zone a meeting that cites no Calendar event reads a transcript's day in; UTC when
    /// unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zone: Option<String>,
}

/// The rules answer's `settle` and `settle_error` for the tree at `tree_root` whose
/// configuration is `config`: no table when it sets none, and, when a `not_items` pattern is no
/// regular expression or its meeting rule cannot read the transcript list or zone of its
/// `extract.toml`, no table and why, naming the pattern or the file. The rules answer stands
/// either way: only `ctx settle` fails on the error.
#[must_use]
pub fn rules(config: &TreeConfig, tree_root: &Path) -> (Option<Rules>, Option<String>) {
    let Some(table) = &config.settle else {
        return (None, None);
    };
    if let Err(error) = judge::not_items(table) {
        return (None, Some(format!("{error:#}")));
    }
    let (transcript_streams, zone) = if table.meeting.is_some() {
        let streams = match crate::extract_toml::transcript_streams(tree_root) {
            Ok(streams) if !streams.is_empty() => streams,
            Ok(_) => {
                return (
                    None,
                    Some(format!(
                        "{EXTRACT_FILE}: the [settle] meeting rule needs [meetings] \
                         transcript_streams, and the tree's file names no stream there"
                    )),
                )
            }
            Err(error) => return (None, Some(format!("{error:#}"))),
        };
        match crate::extract_toml::meetings_zone(tree_root) {
            Ok(zone) => (streams, zone.map(|zone| zone.name().to_owned())),
            Err(error) => return (None, Some(format!("{error:#}"))),
        }
    } else {
        (Vec::new(), None)
    };
    (
        Some(Rules {
            table: table.clone(),
            transcript_streams,
            zone,
        }),
        None,
    )
}

/// What one pass did, as `ctx settle` prints it.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// Whether the server named a `[settle]` table; with none the pass does nothing.
    pub table: bool,
    pub dry_run: bool,
    pub closed: Vec<Closed>,
    /// Whether the pass judged its records with the revisit judge.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub revisit: bool,
    /// The records the revisit judge closed, tracked or noted.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub revisited: Vec<Revisited>,
    pub unconfirmed: Vec<Unconfirmed>,
    /// The records and meetings the pass read and left as they were, those in `kept` among them.
    pub left: usize,
    /// The records the pass left open although their items are settled, and why: the model reads
    /// that they do not settle it, now or in an earlier pass, a pass closed it before and it was
    /// reopened, or it changed after its item did; or the revisit judge left it, or one of its
    /// checks refused what the model answered.
    pub kept: Vec<Noted>,
    pub unreadable: Vec<Noted>,
    /// Why the meeting rule read no meeting of the slice, when it read none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meetings_unread: Option<String>,
}

/// A record the revisit judge wrote: its verdict (close, track or note), the status a close gave
/// it, the fields it set, its line, and each piece of evidence it rests on, quoted.
#[derive(Debug, Serialize)]
pub struct Revisited {
    pub path: String,
    pub verdict: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tracked_by: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revisit_by: Option<NaiveDate>,
    pub line: String,
    pub evidence: Vec<Cited>,
}

/// One piece of evidence a revisit rests on: its id in the request, the item, record or change
/// it is of, what it is, and the words quoted from it.
#[derive(Debug, Serialize)]
pub struct Cited {
    pub id: String,
    #[serde(rename = "ref")]
    pub reference: String,
    pub source: String,
    pub quote: String,
}

/// A record the pass closed: its new status, each item that settled it, and the model's reason.
#[derive(Debug, Serialize)]
pub struct Closed {
    pub path: String,
    pub status: String,
    pub items: Vec<SettledItem>,
    pub reason: String,
}

/// One item that settled a record, as the context source answered it.
#[derive(Debug, Serialize)]
pub struct SettledItem {
    #[serde(rename = "ref")]
    pub reference: String,
    pub status: String,
}

/// A meeting the meeting rule marked: the status it took and its date.
#[derive(Debug, Serialize)]
pub struct Unconfirmed {
    pub path: String,
    pub status: String,
    pub date: NaiveDate,
}

/// A record or meeting the pass left or could not judge, and why.
#[derive(Debug, Serialize)]
pub struct Noted {
    pub path: String,
    pub why: String,
}

/// What the pass decided for one record or meeting.
enum Verdict {
    Closed(Closed),
    Revisited(Box<Revisited>),
    Unconfirmed(Unconfirmed),
    Left,
    /// Left open, for the reason given, though its items are settled.
    Kept(String),
    Unreadable(String),
    /// Unreadable because a read for it failed, not for what the record says.
    Failed(String),
    /// Unreadable because the context source was unavailable for it.
    Unavailable(String),
}

/// How many records a pass asked for, and of these how many a read failed for and how many the
/// context source was unavailable for.
#[derive(Default)]
struct Counts {
    asked: usize,
    failed: usize,
    unavailable: usize,
}

fn unreadable(why: impl Into<String>) -> Verdict {
    Verdict::Unreadable(why.into())
}

fn failed(error: &anyhow::Error) -> Verdict {
    Verdict::Failed(format!("{error:#}"))
}

/// Runs one pass through `client`, writing as `session`, and prints what it did.
///
/// # Errors
///
/// Returns an error, with nothing written, when a list the pass works from cannot be read: the
/// rules, an `extract.toml` the meeting rule needs, an open list, the marker, or the meetings,
/// which need a server of [`protocol::OPEN_KIND_SINCE`] or later; when the table sets `revisit`
/// for a daily pass and the server is older than [`protocol::REVISIT_SINCE`] or the revisit cache
/// cannot be read; or when the table maps a record type or sets `revisit` and a setting the model
/// call needs is missing. A record the pass cannot judge
/// or write is no error: the report counts it unreadable, with why, and the outcome is exit code 1
/// when the server, the context source or the model's service stopped answering, or the reads of
/// more than half the records failed.
pub fn run(
    client: &Client,
    session: &str,
    arguments: &SettleArgs,
    json: bool,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    let mut report = Report {
        dry_run: arguments.dry_run,
        ..Report::default()
    };
    let mut outcome = Outcome::Pass;
    if let Some(rules) = read_rules(client)? {
        report.table = true;
        let maps_records = !(rules.table.commitment.is_empty() && rules.table.question.is_empty());
        let revisits = arguments.daily && rules.table.revisit.is_some();
        let pass = Pass {
            client,
            session,
            model: (maps_records || revisits)
                .then(Model::from_env)
                .transpose()?,
            calls: RefCell::default(),
            failed_calls: Cell::new(0),
            unreached: Cell::new(false),
            rules: &rules,
            read_date: Utc::now().date_naive(),
            dry_run: arguments.dry_run,
            not_items: judge::not_items(&rules.table)?,
            zone: match &rules.zone {
                Some(name) => name
                    .parse()
                    .map_err(|_| anyhow!("the server's [meetings] zone {name:?} is no IANA time zone name; nothing was written"))?,
                None => chrono_tz::Tz::UTC,
            },
        };
        let slice = arguments.daily.then(|| {
            arguments
                .slice
                .unwrap_or_else(|| Slice::Hour(u8::try_from(Utc::now().hour()).unwrap_or_default()))
        });
        let revisit = match (revisits, &rules.table.revisit) {
            (true, Some(config)) => {
                Some(revisit::Revisit::configured(client, config, &rules.table)?)
            }
            _ => None,
        };
        report.revisit = revisit.is_some();
        let records = pass.records(slice, revisit.is_some())?;
        let meetings = match (slice, &rules.table.meeting) {
            (Some(slice), Some(rule)) => Some((rule, pass.meetings(slice)?)),
            _ => None,
        };
        let Counts {
            mut asked,
            mut failed,
            unavailable,
        } = pass.read_records(revisit.as_ref(), &records, &mut report, sink)?;
        if let Some((rule, meetings)) = meetings {
            match meetings.marker_day {
                Some(marker_day) => {
                    for listed in &meetings.listed {
                        let verdict =
                            pass.within_reach(|| pass.settle_meeting(rule, marker_day, listed));
                        asked += 1;
                        failed += usize::from(matches!(verdict, Verdict::Failed(_)));
                        tally(&mut report, &listed.path, verdict);
                    }
                }
                None if !meetings.listed.is_empty() => {
                    report.meetings_unread = Some(
                        "the meeting rule read no meeting: there is no ingest marker to read \
                         their dates against"
                            .to_owned(),
                    );
                }
                None => {}
            }
        }
        if pass.failed_calls.get() >= FAILED_CALLS
            || unavailable >= UNAVAILABLE_RECORDS
            || pass.unreached.get()
            || failed * 2 > asked
        {
            outcome = Outcome::Code(1);
        }
    }
    output::emit(sink, json, "settle", &report, print)?;
    Ok(outcome)
}

fn tally(report: &mut Report, path: &str, verdict: Verdict) {
    let noted = |why| Noted {
        path: path.to_owned(),
        why,
    };
    match verdict {
        Verdict::Closed(closed) => report.closed.push(closed),
        Verdict::Revisited(revisited) => report.revisited.push(*revisited),
        Verdict::Unconfirmed(marked) => report.unconfirmed.push(marked),
        Verdict::Left => report.left += 1,
        Verdict::Kept(why) => {
            report.left += 1;
            report.kept.push(noted(why));
        }
        Verdict::Unreadable(why) | Verdict::Failed(why) | Verdict::Unavailable(why) => {
            report.unreadable.push(noted(why));
        }
    }
}

/// Prints a pass's report: a line for each record closed, each record the revisit judge wrote with
/// a line for each piece of evidence it quotes, each meeting marked and each record it could not
/// judge, then the counts.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print(report: &Report, out: &mut dyn Write) -> std::io::Result<()> {
    if !report.table {
        return writeln!(
            out,
            "settle: the server names no [settle] table; nothing to do"
        );
    }
    for closed in &report.closed {
        let items: Vec<String> = closed
            .items
            .iter()
            .map(|item| format!("{} {}", item.reference, item.status))
            .collect();
        writeln!(
            out,
            "settle: closed {}: {}: {}",
            printable(&closed.path),
            printable(&items.join(", ")),
            printable(&closed.reason)
        )?;
    }
    for revisited in &report.revisited {
        print_revisited(revisited, out)?;
    }
    for kept in &report.kept {
        writeln!(
            out,
            "settle: left {}: {}",
            printable(&kept.path),
            printable(&kept.why)
        )?;
    }
    for marked in &report.unconfirmed {
        writeln!(
            out,
            "settle: {} {}: date {} passed",
            printable(&marked.status),
            printable(&marked.path),
            marked.date
        )?;
    }
    for unreadable in &report.unreadable {
        writeln!(
            out,
            "settle: unreadable {}: {}",
            printable(&unreadable.path),
            printable(&unreadable.why)
        )?;
    }
    if let Some(why) = &report.meetings_unread {
        writeln!(out, "settle: {}", printable(why))?;
    }
    if report.dry_run {
        writeln!(out, "settle: dry run; nothing was written")?;
    }
    let revisited = if report.revisit {
        format!("{} revisited, ", report.revisited.len())
    } else {
        String::new()
    };
    writeln!(
        out,
        "settle: {} closed, {revisited}{} unconfirmed, {} left, {} unreadable",
        report.closed.len(),
        report.unconfirmed.len(),
        report.left,
        report.unreadable.len()
    )
}

/// Prints what the revisit judge wrote to one record: `settle: revisit <verdict> <path>: …`, then
/// `settle:   <id> <ref> <source>: "<quote>"` for each piece of evidence.
fn print_revisited(revisited: &Revisited, out: &mut dyn Write) -> std::io::Result<()> {
    let mut fields = Vec::new();
    if let Some(status) = &revisited.status {
        fields.push(format!("status {status}"));
    }
    if !revisited.tracked_by.is_empty() {
        fields.push(format!("tracked_by {}", revisited.tracked_by.join(", ")));
    }
    if let Some(day) = revisited.revisit_by {
        fields.push(format!("revisit_by {day}"));
    }
    let fields = if fields.is_empty() {
        String::new()
    } else {
        format!(" ({})", fields.join("; "))
    };
    writeln!(
        out,
        "settle: revisit {} {}{}: {}",
        revisited.verdict,
        printable(&revisited.path),
        printable(&fields),
        printable(&revisited.line)
    )?;
    for cited in &revisited.evidence {
        writeln!(
            out,
            "settle:   {} {} {}: \"{}\"",
            printable(&cited.id),
            printable(&cited.reference),
            cited.source,
            printable(&cited.quote)
        )?;
    }
    Ok(())
}

/// One record as `ctx open` lists it, and how many days it is past its `revisit_by` or `due`.
#[derive(Debug, Deserialize)]
struct ListedRecord {
    path: String,
    kind: String,
    #[serde(default)]
    days_overdue: Option<i64>,
}

/// One meeting as `ctx open --kind meeting --threads` lists it.
#[derive(Debug, Deserialize)]
struct ListedMeeting {
    path: String,
    sha256: String,
    #[serde(default)]
    date: Option<NaiveDate>,
    threads: Vec<String>,
}

/// The meetings of a slice, and the day of the ingest marker's window end they are read
/// against, `None` with no marker.
struct Meetings {
    marker_day: Option<NaiveDate>,
    listed: Vec<ListedMeeting>,
}

/// A thread a meeting cites, as `ctx thread --record` describes it.
#[derive(Debug, Deserialize)]
struct CitedThread {
    thread_key: String,
    titled: Vec<crate::thread::Titled>,
}

/// The data of the JSON answer `client` gives the read `argv`, or why the read failed.
fn read(client: &Client, argv: &[&str]) -> Result<Value> {
    let command = argv.join(" ");
    let words: Vec<String> = std::iter::once("--json")
        .chain(argv.iter().copied())
        .map(str::to_owned)
        .collect();
    let captured = client
        .command(&words, &[])
        .with_context(|| format!("reading ctx {command}"))?;
    let answer: Value = serde_json::from_str(captured.stdout.trim()).map_err(|_| {
        anyhow!(
            "ctx {command} answered no JSON (exit {}): {}",
            captured.exit_code,
            captured.stderr.trim()
        )
    })?;
    if let Some(message) = answer.pointer("/error/message").and_then(Value::as_str) {
        bail!("ctx {command}: {message}");
    }
    answer
        .get("data")
        .cloned()
        .with_context(|| format!("ctx {command} answered no data"))
}

/// The server's `[settle]` table, or `None` when its rules answer names none.
fn read_rules(client: &Client) -> Result<Option<Rules>> {
    let data = read(client, &["rules"])?;
    if let Some(error) = data.get("settle_error").and_then(Value::as_str) {
        bail!("the tree's [settle] table cannot be read: {error}; nothing was written");
    }
    match data.get("settle") {
        None | Some(Value::Null) => Ok(None),
        Some(settle) => serde_json::from_value(settle.clone())
            .map(Some)
            .context("decoding the rules answer's settle table"),
    }
}

/// What guards the write of a rewrite: the hash the record shows when the rewrite reads it, which
/// a record that another writer changed after it is read again once; or the hash the listing gave,
/// which a meeting must still show.
enum Guard<'a> {
    Shown,
    Listed(&'a str),
}

/// One pass's reads and writes.
struct Pass<'a> {
    client: &'a Client,
    session: &'a str,
    /// The model that reads each record whose items are settled; none when the table maps no
    /// record type.
    model: Option<Model>,
    /// The `message_end` line of each call since the last record, which goes to standard error.
    calls: RefCell<Vec<Value>>,
    /// The calls in a row, up to the last one, that failed past their retries.
    failed_calls: Cell<u8>,
    /// Whether the server stopped answering, so the pass asks it for no more.
    unreached: Cell<bool>,
    rules: &'a Rules,
    read_date: NaiveDate,
    dry_run: bool,
    /// The table's patterns for the subjects that are no item.
    not_items: Vec<regex::Regex>,
    /// The zone a meeting that cites no Calendar event reads a transcript's day in.
    zone: chrono_tz::Tz,
}

impl Pass<'_> {
    /// What `decide` decides for one record. When a read for it failed, the server is asked for
    /// its rules, which name no record, to tell a server that no longer answers from a record it
    /// cannot answer for: with no answer the pass asks for no more, and with one the record is
    /// decided once more, since the server may have been away for the time it took.
    fn within_reach(&self, decide: impl Fn() -> Verdict) -> Verdict {
        if self.unreached.get() {
            return unreadable("the server stopped answering, so this one was not read");
        }
        self.client.restart_budget(RECORD_SHARE);
        let verdict = decide();
        if !matches!(verdict, Verdict::Failed(_)) {
            return verdict;
        }
        self.client.restart_budget(1);
        if read(self.client, &["rules"]).is_err() {
            self.unreached.set(true);
            return verdict;
        }
        self.client.restart_budget(RECORD_SHARE);
        decide()
    }

    /// Judges each of `records`, with the revisit judge when `revisit` is given, and tallies it in
    /// `report`. Once the context source was unavailable for the last [`UNAVAILABLE_RECORDS`] of
    /// them, it reads no more.
    fn read_records(
        &self,
        revisit: Option<&revisit::Revisit<'_>>,
        records: &BTreeMap<String, ListedRecord>,
        report: &mut Report,
        sink: &mut Sink<'_>,
    ) -> Result<Counts> {
        let (mut counts, mut in_a_row) = (Counts::default(), 0_usize);
        for listed in records.values() {
            let judged = revisit.is_some() || self.rule(&listed.kind).is_some();
            let verdict = match (revisit, &self.model) {
                _ if judged && in_a_row >= UNAVAILABLE_RECORDS => unreadable(format!(
                    "the context source was unavailable for the last {in_a_row} records, so this \
                     one was not read"
                )),
                (Some(revisit), Some(model)) => {
                    self.within_reach(|| self.revisit_record(revisit, model, listed))
                }
                _ => self.within_reach(|| self.settle_record(listed)),
            };
            counts.asked += usize::from(judged);
            counts.failed += usize::from(matches!(verdict, Verdict::Failed(_)));
            if matches!(verdict, Verdict::Unavailable(_)) {
                counts.unavailable += 1;
                in_a_row += 1;
            } else if judged && in_a_row < UNAVAILABLE_RECORDS {
                in_a_row = 0;
            }
            if let Some(revisit) = revisit {
                if let Err(error) = revisit.keep(&verdict, self.dry_run) {
                    writeln!(sink.err, "settle: {}", printable(&format!("{error:#}")))?;
                }
            }
            tally(report, &listed.path, verdict);
            for call in self.calls.borrow_mut().drain(..) {
                writeln!(sink.err, "{call}")?;
            }
        }
        Ok(counts)
    }

    /// The table's rule for a record of `kind`, and the model that reads one; none when the table
    /// maps no such record, which the pass then leaves unread.
    fn rule(&self, kind: &str) -> Option<(&BTreeMap<String, String>, &Model)> {
        let rule = match kind {
            "commitment" => &self.rules.table.commitment,
            "question" => &self.rules.table.question,
            _ => return None,
        };
        self.model
            .as_ref()
            .filter(|_| !rule.is_empty())
            .map(|model| (rule, model))
    }

    /// The records the pass reads, by path: with no slice, the open records each person the table
    /// names owns or waits on; with one, the slice of every open record, and, with `standing`, of
    /// every live metric and every decided decision past its `revisit_by`.
    fn records(
        &self,
        slice: Option<Slice>,
        standing: bool,
    ) -> Result<BTreeMap<String, ListedRecord>> {
        let mut records = BTreeMap::new();
        let mut add = |listed: Vec<ListedRecord>| {
            for item in listed {
                records.entry(item.path.clone()).or_insert(item);
            }
        };
        match slice {
            None => {
                for person in &self.rules.table.people {
                    for flag in ["--owner", "--waiting-on"] {
                        add(self.listed(&["open", &format!("{flag}={person}")])?);
                    }
                }
            }
            Some(slice) => {
                add(self
                    .listed(&["open"])?
                    .into_iter()
                    .filter(|item: &ListedRecord| in_slice(slice, &item.path))
                    .collect());
                if standing {
                    add(self
                        .listed(&["open", "--kind", "standing"])?
                        .into_iter()
                        .filter(|item: &ListedRecord| {
                            in_slice(slice, &item.path)
                                && (item.kind == "metric" || item.days_overdue.is_some())
                        })
                        .collect());
                }
            }
        }
        Ok(records)
    }

    /// The meetings of `slice` still `open` or `scheduled`, each with the threads it cites, and
    /// the day of the ingest marker's window end.
    fn meetings(&self, slice: Slice) -> Result<Meetings> {
        let server = self.client.protocol()?;
        if server < protocol::OPEN_KIND_SINCE {
            bail!(
                "the server speaks protocol {server}, and the meeting rule reads the meetings \
                 through ctx open --kind meeting, which needs protocol {}; nothing was written",
                protocol::OPEN_KIND_SINCE
            );
        }
        let marker = read(self.client, &["marker", "show"])?;
        let marker_day = match marker.pointer("/marker/window").and_then(Value::as_str) {
            Some(window) => Some(WindowId::parse(window)?.time()?.date_naive()),
            None => None,
        };
        let listed = self
            .listed(&["open", "--kind", "meeting", "--threads"])?
            .into_iter()
            .filter(|item: &ListedMeeting| in_slice(slice, &item.path))
            .collect();
        Ok(Meetings { marker_day, listed })
    }

    fn listed<T: serde::de::DeserializeOwned>(&self, argv: &[&str]) -> Result<Vec<T>> {
        let data = read(self.client, argv)?;
        serde_json::from_value(data.get("items").cloned().unwrap_or(Value::Null))
            .with_context(|| format!("decoding the items of ctx {}", argv.join(" ")))
    }

    /// Rewrites the record at `path` as `plan` says once it reads it, guarded by `guard`: `plan`
    /// gives the new text and the verdict it stands for, or the verdict when the record is not
    /// to be written. A dry run writes nothing. A record another writer changed after the read is
    /// read again once.
    fn rewrite(
        &self,
        path: &str,
        guard: &Guard<'_>,
        plan: impl Fn(&Doc) -> std::result::Result<(String, Verdict), Verdict>,
    ) -> Verdict {
        for _ in 0..2 {
            let (text, sha256) = match self.show(path) {
                Ok(shown) => shown,
                Err(error) => return failed(&error),
            };
            if let Guard::Listed(listed) = guard {
                if sha256 != *listed {
                    return unreadable(
                        "it changed after the pass listed it; the next pass reads it again",
                    );
                }
            }
            let document = Doc::from_text(PathBuf::from(path), text);
            let (changed, verdict) = match plan(&document) {
                Ok(planned) => planned,
                Err(verdict) => return verdict,
            };
            if self.dry_run {
                return verdict;
            }
            match self.client.put(path, &changed, Some(&sha256), self.session) {
                Ok(Written::Committed(_)) => return verdict,
                Ok(Written::Stale(_)) => {}
                Ok(Written::Refused(refused)) => return unreadable(refusal(&refused)),
                Ok(Written::ServerTooOld(server) | Written::TooOldForChange(server)) => {
                    return unreadable(format!(
                        "the server speaks protocol {server}, too old for a guarded write"
                    ))
                }
                // Never decided again: the server may have made the write and its answer been lost.
                Err(error) => return unreadable(format!("{error:#}")),
            }
        }
        unreadable("another writer changed it again after the pass read it")
    }

    /// A record's text and hash, as `ctx record show` gives them.
    fn show(&self, path: &str) -> Result<(String, String)> {
        let data = read(self.client, &["record", "show", path])?;
        let text = |name: &str| {
            data.get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("ctx record show {path} gave no {name}"))
        };
        Ok((text("text")?, text("sha256")?))
    }

    /// Settles one open commitment or question, as the table's rule for its type says.
    fn settle_record(&self, listed: &ListedRecord) -> Verdict {
        let kind = listed.kind.as_str();
        let Some((rule, model)) = self.rule(kind) else {
            return Verdict::Left;
        };
        let path = listed.path.as_str();
        self.rewrite(path, &Guard::Shown, |document| {
            if !(is_listed(document, None) && document.front.kind.as_deref() == Some(kind)) {
                return Err(Verdict::Left);
            }
            let settled = self.judge(rule, kind, document)?;
            let judge::Settled { status, items, .. } = &settled;
            let mut lines = Vec::with_capacity(items.len());
            let mut sources = Vec::with_capacity(items.len());
            for item in items {
                let Some(source) = item
                    .links
                    .iter()
                    .find(|link| link.starts_with("https://"))
                    .or_else(|| item.links.first())
                else {
                    return Err(unreadable(format!(
                        "{} names no web address",
                        item.reference
                    )));
                };
                lines.push(format!(
                    "{CLOSED_BY_STATE} {} is {} (read {})",
                    uncited(&item.reference),
                    item.status,
                    self.read_date
                ));
                sources.push(source.as_str());
            }
            let quotes: Vec<Quote<'_>> = lines
                .iter()
                .zip(&sources)
                .map(|(line, source)| Quote { line, source })
                .collect();
            // Built before the model is asked, so a record no pass can write costs no call.
            let text = edited(document, status, &quotes, &lines)
                .ok_or_else(|| unreadable("its frontmatter cannot be changed in place"))?;
            let answer = self.ask(model, document, &settled)?;
            if !answer.settled {
                let line = matter::still_open(items, self.read_date, &answer.reason);
                let open = document.front.status.as_deref().unwrap_or_default();
                let text = edited(document, open, &[], std::slice::from_ref(&line))
                    .ok_or_else(|| unreadable("its frontmatter cannot be changed in place"))?;
                return Ok((text, Verdict::Kept(line)));
            }
            let closed = Closed {
                path: path.to_owned(),
                status: status.clone(),
                items: items
                    .iter()
                    .map(|item| SettledItem {
                        reference: item.reference.clone(),
                        status: item.status.clone(),
                    })
                    .collect(),
                reason: answer.reason,
            };
            Ok((text, Verdict::Closed(closed)))
        })
    }

    /// The model's answer to whether the items of `settled` settle `document` ([`matter::ask`]), or
    /// the record unreadable when the call failed, or when the last [`FAILED_CALLS`] calls did and this one
    /// is not made.
    fn ask(
        &self,
        model: &Model,
        document: &Doc,
        settled: &judge::Settled,
    ) -> std::result::Result<matter::Answer, Verdict> {
        let failed = self.failed_calls.get();
        if failed >= FAILED_CALLS {
            return Err(unreadable(format!(
                "the last {failed} model calls failed, so the model was not asked"
            )));
        }
        let mut log = |call| self.calls.borrow_mut().push(call);
        let answer = matter::ask(model, self.session, document, settled, &mut log);
        self.failed_calls
            .set(if answer.is_ok() { 0 } else { failed + 1 });
        answer.map_err(unreadable)
    }

    /// The status `document`, a `kind`, takes by `rule`, its type's rule, and its items, all
    /// settled, as the context of what it tracks answers them, or, when it tracks nothing, that of
    /// where it was raised; or what the pass decides when they are not.
    fn judge(
        &self,
        rule: &BTreeMap<String, String>,
        kind: &str,
        document: &Doc,
    ) -> std::result::Result<judge::Settled, Verdict> {
        let path = document.rel.to_string_lossy();
        let context = |scope| {
            self.client
                .context(scope, Limits::default())
                .map_err(|error| failed(&error))
        };
        let rule = judge::Rule {
            kind,
            map: rule,
            open: &self.rules.table.open,
            not_items: &self.not_items,
        };
        let tracked = context(Scope::Tracked(path.as_ref()))?;
        if judge::tracks_nothing(&rule, &tracked) {
            let raised = context(Scope::Raised(path.as_ref()))?;
            return judge::decide_raised(&rule, document, &raised);
        }
        judge::decide(&rule, document, &tracked)
    }

    /// Marks a meeting dated before `marker_day` that no stored notes or transcript shows was
    /// held, as `rule` says.
    fn settle_meeting(
        &self,
        rule: &MeetingSettle,
        marker_day: NaiveDate,
        listed: &ListedMeeting,
    ) -> Verdict {
        let path = listed.path.as_str();
        let Some(date) = listed.date else {
            return unreadable("it names no date");
        };
        if date >= marker_day {
            return Verdict::Left;
        }
        match self.has_own_notes(path, date, &listed.threads) {
            Ok(true) => return Verdict::Left,
            Ok(false) => {}
            Err(error) => return failed(&error),
        }
        let line = format!("{DATE_PASSED} (read {})", self.read_date);
        self.rewrite(path, &Guard::Listed(&listed.sha256), |document| {
            if !(is_listed(document, Some(OpenKind::Meeting)) && document.front.date == Some(date))
            {
                return Err(Verdict::Left);
            }
            let text = edited(
                document,
                &rule.date_passed,
                &[],
                std::slice::from_ref(&line),
            )
            .ok_or_else(|| unreadable("its frontmatter cannot be changed in place"))?;
            let marked = Unconfirmed {
                path: path.to_owned(),
                status: rule.date_passed.clone(),
                date,
            };
            Ok((text, Verdict::Unconfirmed(marked)))
        })
    }

    /// Whether one of `threads`, the threads the meeting at `path` dated `date` cites, holds its
    /// own stored notes or transcript ([`meeting::holds_own_notes`]), as `ctx thread --record`
    /// describes their titled messages.
    fn has_own_notes(&self, path: &str, date: NaiveDate, threads: &[String]) -> Result<bool> {
        if threads.is_empty() {
            return Ok(false);
        }
        let described: Vec<CitedThread> = serde_json::from_value(
            read(self.client, &["thread", "--record", path])?
                .get("threads")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .with_context(|| format!("decoding the threads {path} cites"))?;
        let mut messages = Vec::new();
        for key in threads {
            let thread = described
                .iter()
                .find(|thread| thread.thread_key == *key)
                .with_context(|| format!("ctx thread --record {path} does not describe {key}"))?;
            messages.extend(&thread.titled);
        }
        let meeting = meeting::Meeting {
            date,
            transcript_streams: &self.rules.transcript_streams,
            zone: self.zone,
        };
        meeting::holds_own_notes(&meeting, &messages)
    }
}

/// Why the server refused a write, in one line.
fn refusal(refused: &Refused) -> String {
    let findings: Vec<String> = refused
        .findings
        .iter()
        .map(|finding| format!("{} {}: {}", finding.kind, finding.path, finding.detail))
        .collect();
    format!("the server refused the write: {}", findings.join("; "))
}

#[cfg(test)]
mod tests {
    use super::{parse_slice, slice_of, Slice};

    #[test]
    fn a_slice_is_an_hour_or_all() {
        assert_eq!(parse_slice("all"), Ok(Slice::All));
        assert_eq!(parse_slice("0"), Ok(Slice::Hour(0)));
        assert_eq!(parse_slice("23"), Ok(Slice::Hour(23)));
        assert!(parse_slice("24").is_err());
        assert!(parse_slice("-1").is_err());
        // The SHA-256 of `commitments/widget.md` starts with 0x31, 49, which is 1 modulo 24.
        assert_eq!(slice_of("commitments/widget.md"), 1);
    }
}
