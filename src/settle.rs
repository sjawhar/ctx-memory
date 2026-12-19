//! `ctx settle`: closes an open record by rule, with no model call.
//!
//! The tree's `[settle]` table ([`SettleConfig`]) maps a record type and the status of an item it
//! tracks, as the context source answers it, to the record's new status. A record tracks the
//! items its own text names: the subjects its body and its frontmatter name, its provenance
//! (`source`, `sources`, `quote`, `quotes`) left out and no thread it cites read
//! ([`Scope::Tracked`]). A commitment or a question closes only when every subject it names came
//! back as an item with a status its type maps. It gains that status, one body line for each item,
//! `Closed by state: <ref> is <status> (read <UTC date>)`, and the item's web address as a tier 3
//! source of that line. When its items map to more than one status, a status other than `closed`
//! wins over `closed` (a merged pull request and the issue it closed make a commitment
//! `completed`); any other mix closes nothing.
//!
//! A record is left as it is, and counted left with no line, when it names no item, an item whose
//! status the table's `open` list names (an item still open: `open` alone when the list is
//! unset), or the table names no rule for its type. It is left and counted unreadable, with why,
//! when a subject came back with no item, an item is `unknown` or has a status the table neither
//! maps nor lists as open, its items map to two statuses other than `closed`, or it names as many
//! subjects as one context read sends.
//!
//! With the table's `meeting` rule, the daily pass also marks a meeting still `open` or
//! `scheduled` that is dated before the day of the ingest marker's window end and none of whose
//! cited threads holds stored notes or a transcript: a stored message whose title is a meeting
//! assistant's notes title ([`crate::thread::is_notes_title`]), or one of a stream the tree's
//! `extract.toml` lists as transcripts ([`crate::extract_toml::transcript_streams`]), which the
//! rule needs. Its date passing is no evidence of what happened, so the rule sets the status it
//! names, `unconfirmed`, never `held` or `closed`.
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

mod edit;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, NaiveDate, SecondsFormat, Timelike as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::config::{MeetingSettle, SettleConfig, TreeConfig};
use crate::context_source::{Cited, Item, Limits, Scope, MAX_SUBJECTS};
use crate::extract_toml::EXTRACT_FILE;
use crate::open::{is_listed, OpenKind};
use crate::output::{self, printable, Outcome, Sink};
use crate::protocol::{self, Refused};
use crate::remote::{Client, Written};
use crate::tree::Doc;
use crate::windows::WindowId;
use edit::{edited, Quote};

/// The sentence a meeting the rule marks gains, before its read date: the ingest skill's own for
/// that status, so both writers mark a meeting with one text.
pub const DATE_PASSED: &str = "Date passed; no source read shows it was held or cancelled.";

/// How the line a closed record gains for each item starts, `Closed by state: <ref> is <status>
/// (read <UTC date>)`, by which a later pass knows a pass closed it.
pub const CLOSED_BY_STATE: &str = "Closed by state:";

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
/// `[settle]` table, and, when it has a meeting rule, the transcript list of its `extract.toml`.
/// The answer is `null` for a tree with no table, and a server older than the pass names none.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    pub table: SettleConfig,
    /// `[meetings] transcript_streams` of the tree's `extract.toml`, read only for a meeting
    /// rule: every stored message of one of these streams is a meeting's own record.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub transcript_streams: Vec<String>,
}

/// The rules answer's `settle` and `settle_error` for the tree at `tree_root` whose
/// configuration is `config`: no table when it sets none, and, when a `not_items` pattern is no
/// regular expression or its meeting rule cannot read the transcript list of its `extract.toml`,
/// no table and why, naming the pattern or the file. The rules answer stands either way: only
/// `ctx settle` fails on the error.
#[must_use]
pub fn rules(config: &TreeConfig, tree_root: &Path) -> (Option<Rules>, Option<String>) {
    let Some(table) = &config.settle else {
        return (None, None);
    };
    if let Err(error) = not_items(table) {
        return (None, Some(format!("{error:#}")));
    }
    let transcript_streams = if table.meeting.is_some() {
        match crate::extract_toml::transcript_streams(tree_root) {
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
        }
    } else {
        Vec::new()
    };
    (
        Some(Rules {
            table: table.clone(),
            transcript_streams,
        }),
        None,
    )
}

/// `table`'s `not_items`, compiled.
fn not_items(table: &SettleConfig) -> Result<Vec<regex::Regex>> {
    table
        .not_items
        .iter()
        .map(|pattern| {
            regex::Regex::new(pattern)
                .with_context(|| format!("[settle] not_items pattern {pattern:?}"))
        })
        .collect()
}

/// What one pass did, as `ctx settle` prints it.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// Whether the server named a `[settle]` table; with none the pass does nothing.
    pub table: bool,
    pub dry_run: bool,
    pub closed: Vec<Closed>,
    pub unconfirmed: Vec<Unconfirmed>,
    /// The records and meetings the pass read and left as they were, those in `kept` among them.
    pub left: usize,
    /// The records the pass left open although their items are settled, and why: a pass closed
    /// it before and it was reopened, or it changed after its item did.
    pub kept: Vec<Noted>,
    pub unreadable: Vec<Noted>,
    /// Why the meeting rule read no meeting of the slice, when it read none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub meetings_unread: Option<String>,
}

/// A record the pass closed: its new status and each item that settled it.
#[derive(Debug, Serialize)]
pub struct Closed {
    pub path: String,
    pub status: String,
    pub items: Vec<SettledItem>,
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
    Unconfirmed(Unconfirmed),
    Left,
    /// Left open, for the reason given, though its items are settled.
    Kept(String),
    Unreadable(String),
}

fn unreadable(why: impl Into<String>) -> Verdict {
    Verdict::Unreadable(why.into())
}

/// Runs one pass through `client`, writing as `session`, and prints what it did.
///
/// # Errors
///
/// Returns an error, with nothing written, when a list the pass works from cannot be read: the
/// rules, an `extract.toml` the meeting rule needs, an open list, the marker, or the meetings,
/// which need a server of [`protocol::OPEN_KIND_SINCE`] or later. A record the pass cannot judge
/// or write is no error: the report counts it unreadable, with why.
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
    if let Some(rules) = read_rules(client)? {
        report.table = true;
        let pass = Pass {
            client,
            session,
            rules: &rules,
            read_date: Utc::now().date_naive(),
            dry_run: arguments.dry_run,
            not_items: not_items(&rules.table)?,
        };
        let slice = arguments.daily.then(|| {
            arguments
                .slice
                .unwrap_or_else(|| Slice::Hour(u8::try_from(Utc::now().hour()).unwrap_or_default()))
        });
        let records = pass.records(slice)?;
        let meetings = match (slice, &rules.table.meeting) {
            (Some(slice), Some(rule)) => Some((rule, pass.meetings(slice)?)),
            _ => None,
        };
        for listed in records.values() {
            tally(&mut report, &listed.path, pass.settle_record(listed));
        }
        if let Some((rule, meetings)) = meetings {
            match meetings.marker_day {
                Some(marker_day) => {
                    for listed in &meetings.listed {
                        let verdict = pass.settle_meeting(rule, marker_day, listed);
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
    }
    output::emit(sink, json, "settle", &report, print)?;
    Ok(Outcome::Pass)
}

fn tally(report: &mut Report, path: &str, verdict: Verdict) {
    let noted = |why| Noted {
        path: path.to_owned(),
        why,
    };
    match verdict {
        Verdict::Closed(closed) => report.closed.push(closed),
        Verdict::Unconfirmed(marked) => report.unconfirmed.push(marked),
        Verdict::Left => report.left += 1,
        Verdict::Kept(why) => {
            report.left += 1;
            report.kept.push(noted(why));
        }
        Verdict::Unreadable(why) => report.unreadable.push(noted(why)),
    }
}

/// Prints a pass's report: a line for each record closed, each meeting marked and each record
/// it could not judge, then the counts.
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
            "settle: closed {}: {}",
            printable(&closed.path),
            printable(&items.join(", "))
        )?;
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
    writeln!(
        out,
        "settle: {} closed, {} unconfirmed, {} left, {} unreadable",
        report.closed.len(),
        report.unconfirmed.len(),
        report.left,
        report.unreadable.len()
    )
}

/// One record as `ctx open` lists it.
#[derive(Debug, Deserialize)]
struct ListedRecord {
    path: String,
    kind: String,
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
    stored_messages: usize,
    streams: Vec<String>,
    titles: Vec<String>,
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
    rules: &'a Rules,
    read_date: NaiveDate,
    dry_run: bool,
    /// The table's patterns for the subjects that are no item.
    not_items: Vec<regex::Regex>,
}

impl Pass<'_> {
    /// The open records the pass reads, by path: with no slice, those each person the table
    /// names owns or waits on; with one, the slice of every open record.
    fn records(&self, slice: Option<Slice>) -> Result<BTreeMap<String, ListedRecord>> {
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
            Some(slice) => add(self
                .listed(&["open"])?
                .into_iter()
                .filter(|item: &ListedRecord| in_slice(slice, &item.path))
                .collect()),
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
                Err(error) => return unreadable(format!("{error:#}")),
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
        let rule = match kind {
            "commitment" => &self.rules.table.commitment,
            "question" => &self.rules.table.question,
            _ => return Verdict::Left,
        };
        if rule.is_empty() {
            return Verdict::Left;
        }
        let path = listed.path.as_str();
        self.rewrite(path, &Guard::Shown, |document| {
            if !(is_listed(document, None) && document.front.kind.as_deref() == Some(kind)) {
                return Err(Verdict::Left);
            }
            let (status, items) = self.judge(rule, kind, document)?;
            let mut lines = Vec::with_capacity(items.len());
            let mut sources = Vec::with_capacity(items.len());
            for item in &items {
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
                    item.reference, item.status, self.read_date
                ));
                sources.push(source.as_str());
            }
            let quotes: Vec<Quote<'_>> = lines
                .iter()
                .zip(&sources)
                .map(|(line, source)| Quote { line, source })
                .collect();
            let text = edited(document, &status, &quotes, &lines)
                .ok_or_else(|| unreadable("its frontmatter cannot be changed in place"))?;
            let closed = Closed {
                path: path.to_owned(),
                status,
                items: items
                    .iter()
                    .map(|item| SettledItem {
                        reference: item.reference.clone(),
                        status: item.status.clone(),
                    })
                    .collect(),
            };
            Ok((text, Verdict::Closed(closed)))
        })
    }

    /// The status `document`, a `kind`, takes by `rule`, its type's rule, and the items that
    /// settle it, as the context of what it tracks answers them; or what the pass decides when
    /// it does not close.
    fn judge(
        &self,
        rule: &BTreeMap<String, String>,
        kind: &str,
        document: &Doc,
    ) -> std::result::Result<(String, Vec<Item>), Verdict> {
        let path = document.rel.to_string_lossy();
        let context = self
            .client
            .context(Scope::Tracked(path.as_ref()), Limits::default())
            .map_err(|error| unreadable(format!("{error:#}")))?;
        if let Some(why) = context.unavailable {
            return Err(unreadable(format!(
                "the context source is unavailable: {why}"
            )));
        }
        if context.dropped > 0 {
            return Err(unreadable(format!(
                "the context source left out {} item(s)",
                context.dropped
            )));
        }
        if context.subjects_dropped > 0 {
            return Err(unreadable(format!(
                "the server left out {} subject(s) past one read's limits, so an item of the \
                 record's may be among them",
                context.subjects_dropped
            )));
        }
        // The subjects that are links to a thing that is no item weigh nothing; the 30-subject
        // cap is over every subject the read sent.
        if context.subjects.len() >= MAX_SUBJECTS {
            return Err(unreadable(format!(
                "its context names {} subjects, as many as one read sends, so an item of the \
                 record's may be left out",
                context.subjects.len()
            )));
        }
        let subjects: Vec<&String> = context
            .subjects
            .iter()
            .filter(|subject| {
                !self
                    .not_items
                    .iter()
                    .any(|pattern| pattern.is_match(subject))
            })
            .collect();
        if subjects.is_empty() {
            return Err(Verdict::Left);
        }
        let mut items: Vec<&Item> = Vec::new();
        for subject in subjects {
            let Some(item) = context.items.iter().find(|item| names(item, subject)) else {
                return Err(unreadable(format!("{subject} came back with no item")));
            };
            if !items.iter().any(|known| known.reference == item.reference) {
                items.push(item);
            }
        }
        if items
            .iter()
            .any(|item| self.rules.table.open.contains(&item.status))
        {
            return Err(Verdict::Left);
        }
        if let Some(item) = items.iter().find(|item| item.status == "unknown") {
            return Err(unreadable(format!("{} is unknown", item.reference)));
        }
        let mut mapped = Vec::with_capacity(items.len());
        for item in &items {
            let Some(status) = rule.get(&item.status) else {
                return Err(unreadable(format!(
                    "{} is {}, which [settle] maps to no status for a {kind} and does not list \
                     as open",
                    item.reference, item.status
                )));
            };
            mapped.push((*item, status));
        }
        let statuses: BTreeSet<&String> = mapped
            .iter()
            .map(|(_, status)| *status)
            .filter(|status| status.as_str() != CLOSED)
            .collect();
        let status = match statuses.into_iter().collect::<Vec<_>>()[..] {
            [] => CLOSED.to_owned(),
            [status] => status.clone(),
            _ => {
                let each: Vec<String> = mapped
                    .iter()
                    .map(|(item, status)| format!("{} {} ({status})", item.reference, item.status))
                    .collect();
                return Err(unreadable(format!(
                    "its items settle to more than one status: {}",
                    each.join(", ")
                )));
            }
        };
        says_more_than_its_items(document, &items, context.newest_cited.as_ref())?;
        Ok((status, items.into_iter().cloned().collect()))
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
        match self.has_notes(path, &listed.threads) {
            Ok(true) => return Verdict::Left,
            Ok(false) => {}
            Err(error) => return unreadable(format!("{error:#}")),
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

    /// Whether one of `threads`, the threads the meeting at `path` cites, holds its stored notes
    /// or transcript: a thread with stored messages, one of them of a stream the transcript list
    /// names or titled as a meeting assistant titles its notes.
    fn has_notes(&self, path: &str, threads: &[String]) -> Result<bool> {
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
        for key in threads {
            let thread = described
                .iter()
                .find(|thread| thread.thread_key == *key)
                .with_context(|| format!("ctx thread --record {path} does not describe {key}"))?;
            if thread.stored_messages == 0 {
                continue;
            }
            if thread
                .streams
                .iter()
                .any(|stream| self.rules.transcript_streams.contains(stream))
            {
                return Ok(true);
            }
            for title in &thread.titles {
                if crate::thread::is_notes_title(title)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// Whether the context source answered `item` for `subject`: its reference is the subject, or
/// one of its web addresses is, alone or with a fragment or query after it.
fn names(item: &Item, subject: &str) -> bool {
    item.reference == subject
        || item.links.iter().any(|link| {
            subject
                .strip_prefix(link.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with(['#', '?']))
        })
}

/// Leaves `document` open, with the reason, when it says more than its items do, which is what
/// the ingest skill's rule says of a newer source. A record whose text already holds a
/// [`CLOSED_BY_STATE`] line for one of `items` was closed by a pass and reopened since. One that
/// cites a stored message written after an item's `updated_at`, `newest_cited` being the newest it
/// cites, rests on a source newer than that item's state. Unreadable when an item gives no
/// `updated_at` to weigh a cited message against, or one that is no RFC 3339 time.
fn says_more_than_its_items(
    document: &Doc,
    items: &[&Item],
    newest_cited: Option<&Cited>,
) -> std::result::Result<(), Verdict> {
    if let Some(item) = items.iter().find(|item| {
        document
            .raw
            .contains(&format!("{CLOSED_BY_STATE} {} is ", item.reference))
    }) {
        return Err(Verdict::Kept(format!(
            "it already holds a `{CLOSED_BY_STATE}` line for {}, so it was reopened after a \
             pass closed it",
            item.reference
        )));
    }
    let Some(cited) = newest_cited else {
        return Ok(());
    };
    let written = cited.ts.to_rfc3339_opts(SecondsFormat::Secs, true);
    for item in items {
        let updated_at = item.updated_at.as_deref().ok_or_else(|| {
            unreadable(format!(
                "{} gives no updated_at to weigh {}, written at {written}, against",
                item.reference, cited.pointer
            ))
        })?;
        let updated = DateTime::parse_from_rfc3339(updated_at).map_err(|_| {
            unreadable(format!(
                "{}'s updated_at is {updated_at}, which is no RFC 3339 time",
                item.reference
            ))
        })?;
        if cited.ts > updated {
            return Err(Verdict::Kept(format!(
                "it cites {}, written at {written}, after {} last changed at {updated_at}",
                cited.pointer, item.reference
            )));
        }
    }
    Ok(())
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
    use super::{names, parse_slice, slice_of, Slice};
    use crate::context_source::Item;
    use crate::thread::is_notes_title;

    /// One matcher for a meeting assistant's notes title, as the thread ingest's matches it, which
    /// also takes a zone written as a GMT offset: spaces around the dashes may be doubled, and a
    /// title may end in spaces.
    #[test]
    fn notes_titles_are_a_meeting_assistants() -> anyhow::Result<()> {
        for title in [
            "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini",
            "Plan - review - 2026/01/02 09:30 GMT+01:00 - Notes by Gemini",
            "Weekly sync  -  2026/11/18 10:00 PST  -  Notes by Gemini",
            "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini  ",
            "Weekly sync - 2026/11/18 10:00 GMT-8 - Notes by Gemini",
        ] {
            assert!(is_notes_title(title)?, "{title}");
        }
        for title in [
            "Weekly sync",
            "Weekly sync - Notes by Gemini",
            " - 2026/11/18 10:00 PST - Notes by Gemini",
            "Weekly sync - 2026/11/18 10:00 - Notes by Gemini",
            "Weekly sync - 2026-11-18 10:00 PST - Notes by Gemini",
            "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini (copy)",
        ] {
            assert!(!is_notes_title(title)?, "{title}");
        }
        Ok(())
    }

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

    /// An item answers a subject that is its reference or one of its web addresses, with a
    /// fragment or query after it at most: another page under the address is another subject.
    #[test]
    fn an_item_answers_its_reference_and_its_addresses() {
        let item = Item {
            reference: "o/r#5".to_owned(),
            title: "A fix".to_owned(),
            status: "merged".to_owned(),
            updated_at: None,
            links: vec!["https://code.example/o/r/pull/5".to_owned()],
        };
        for subject in [
            "o/r#5",
            "https://code.example/o/r/pull/5",
            "https://code.example/o/r/pull/5#discussion_r1",
            "https://code.example/o/r/pull/5?tab=files",
        ] {
            assert!(names(&item, subject), "{subject}");
        }
        for subject in [
            "o/r#50",
            "https://code.example/o/r/pull/50",
            "https://code.example/o/r/pull/5/files",
        ] {
            assert!(!names(&item, subject), "{subject}");
        }
    }
}
