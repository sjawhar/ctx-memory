//! `ctx settle`: closes an open record by rule, with no model call.
//!
//! The tree's `[settle]` table ([`crate::config::SettleConfig`]) maps a record type and the
//! status of an item it names, as the context source answers it, to the record's new status. A
//! commitment or a question closes once every item it names has a status its type maps, all to
//! one new status; it gains that status, one body line for each item, `Closed by state: <ref> is
//! <status> (read <UTC date>)`, and the item's web address as a tier 3 source of that line. An
//! item the source answers `unknown` settles nothing, and a record that names no item is not
//! touched. With the table's `meeting` rule, the daily pass also marks a meeting still `open` or
//! `scheduled` that is dated before the day of the ingest marker's window end and none of whose
//! cited threads holds stored notes or a transcript: a stored message whose title is a meeting
//! assistant's notes title ([`is_notes_title`]), or one of a stream the tree's `extract.toml`
//! lists as transcripts ([`crate::extract_toml::transcript_streams`]). Its date passing is no
//! evidence of what happened, so the rule sets the status it names, `unconfirmed`, never `held`
//! or `closed`.
//!
//! The pass runs on the client and reaches the server only through routes it already has: the
//! reads `rules`, `open`, `record show`, `thread`, `resolve` and `marker show`, the scoped context
//! read, and the guarded record put. It reads every list it works from before it writes, and a
//! read it cannot make, a malformed `extract.toml` among them, stops it with nothing written. A
//! record another writer changed since the pass read it is read again once.
//!
//! `--hourly` reads the open records each person the table names owns or waits on; `--daily`
//! one of 24 slices of every open record and meeting, by the first byte of each path's SHA-256
//! modulo 24, so a day of slices covers each once.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{NaiveDate, Timelike as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::config::{MeetingSettle, TreeConfig};
use crate::context_source::{Item, Limits, Scope};
use crate::output::{self, printable, Outcome, Sink};
use crate::protocol::{self, Refused};
use crate::remote::{Client, Written};
use crate::schema::{OPEN_MEETING_STATES, OPEN_STATES};
use crate::tree::Doc;
use crate::windows::WindowId;

/// The sentence a meeting the rule marks gains, before its read date: the ingest skill's own for
/// that status, so both writers mark a meeting with one text.
pub const DATE_PASSED: &str = "Date passed; no source read shows it was held or cancelled.";

/// The slices of the daily pass: one for each hour of a UTC day.
pub const SLICES: u8 = 24;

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

/// What the server's rules answer carries as `settle` (`ctx --json rules`): the tree's
/// `[settle]` table, and the transcript list of its `extract.toml`, which the meeting rule reads.
/// The answer is `null` for a tree with no table, and a server older than the pass names none.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct Rules {
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(default)]
    pub commitment: BTreeMap<String, String>,
    #[serde(default)]
    pub question: BTreeMap<String, String>,
    #[serde(default)]
    pub meeting: Option<MeetingSettle>,
    /// `[meetings] transcript_streams` of the tree's `extract.toml`: every stored message of one
    /// of these streams is a meeting transcript.
    #[serde(default)]
    pub transcript_streams: Vec<String>,
}

/// The rules answer's `settle` for the tree at `tree_root` whose configuration is `config`:
/// `None` when it sets no `[settle]` table.
///
/// # Errors
///
/// Returns an error, naming the file, when the tree has a `[settle]` table and its
/// `extract.toml` cannot be read, is not TOML, or holds a transcript list that is not a list of
/// strings: the rules read fails, and the pass stops on it with nothing written.
pub fn rules(config: &TreeConfig, tree_root: &Path) -> Result<Option<Rules>> {
    let Some(table) = &config.settle else {
        return Ok(None);
    };
    Ok(Some(Rules {
        people: table.people.clone(),
        commitment: table.commitment.clone(),
        question: table.question.clone(),
        meeting: table.meeting.clone(),
        transcript_streams: crate::extract_toml::transcript_streams(tree_root)?,
    }))
}

/// What one pass did, as `ctx settle` prints it.
#[derive(Debug, Default, Serialize)]
pub struct Report {
    /// Whether the server named a `[settle]` table; with none the pass does nothing.
    pub table: bool,
    pub dry_run: bool,
    pub closed: Vec<Closed>,
    pub unconfirmed: Vec<Unconfirmed>,
    /// The records and meetings the pass read and left as they were.
    pub left: usize,
    pub unreadable: Vec<Unreadable>,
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

/// A record or meeting the pass could not judge, and why.
#[derive(Debug, Serialize)]
pub struct Unreadable {
    pub path: String,
    pub why: String,
}

/// What the pass decided for one record or meeting.
enum Verdict {
    Closed(Closed),
    Unconfirmed(Unconfirmed),
    Left,
    Unreadable(String),
}

/// Runs one pass through `client`, writing as `session`, and prints what it did.
///
/// # Errors
///
/// Returns an error, with nothing written, when a list the pass works from cannot be read: the
/// rules, an open list, the marker, or the meetings, which need a server of
/// [`protocol::OPEN_KIND_SINCE`] or later. A record the pass cannot judge or write is no error:
/// the report counts it unreadable, with why.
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
        };
        let slice = if arguments.daily {
            Some(arguments.slice.unwrap_or_else(|| {
                Slice::Hour(u8::try_from(Utc::now().hour()).unwrap_or_default())
            }))
        } else {
            None
        };
        let records = pass.records(slice)?;
        let meetings = match (slice, &rules.meeting) {
            (Some(slice), Some(rule)) => Some((rule, pass.meetings(slice)?)),
            _ => None,
        };
        for listed in records.values() {
            tally(&mut report, &listed.path, pass.settle_record(listed));
        }
        if let Some((rule, (marker_day, meetings))) = meetings {
            for listed in &meetings {
                let verdict = pass.settle_meeting(rule, marker_day, listed);
                tally(&mut report, &listed.path, verdict);
            }
        }
    }
    output::emit(sink, json, "settle", &report, print)?;
    Ok(Outcome::Pass)
}

fn tally(report: &mut Report, path: &str, verdict: Verdict) {
    match verdict {
        Verdict::Closed(closed) => report.closed.push(closed),
        Verdict::Unconfirmed(marked) => report.unconfirmed.push(marked),
        Verdict::Left => report.left += 1,
        Verdict::Unreadable(why) => report.unreadable.push(Unreadable {
            path: path.to_owned(),
            why,
        }),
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

/// One record or meeting as `ctx open` lists it.
#[derive(Debug, Deserialize)]
struct Listed {
    path: String,
    kind: String,
    #[serde(default)]
    date: Option<NaiveDate>,
    #[serde(default)]
    threads: Option<Vec<String>>,
}

/// A record as `ctx record show` gives it.
struct Shown {
    text: String,
    sha256: String,
    frontmatter: Value,
}

impl Shown {
    fn field(&self, name: &str) -> Option<&str> {
        self.frontmatter.get(name).and_then(Value::as_str)
    }
}

/// A thread a meeting cites, as `ctx thread --record` describes it.
#[derive(Debug, Deserialize)]
struct CitedThread {
    thread_key: String,
    stored_messages: usize,
    #[serde(default)]
    streams: Vec<String>,
}

/// One answer of `ctx resolve --thread`: the thread's stored messages, rendered.
#[derive(Debug, Deserialize)]
struct ResolvedThread {
    input: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    records: Vec<ResolvedPointer>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResolvedPointer {
    pointer: String,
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
    match data.get("settle") {
        None | Some(Value::Null) => Ok(None),
        Some(settle) => serde_json::from_value(settle.clone())
            .map(Some)
            .context("decoding the rules answer's settle table"),
    }
}

/// One pass's reads and writes.
struct Pass<'a> {
    client: &'a Client,
    session: &'a str,
    rules: &'a Rules,
    read_date: NaiveDate,
    dry_run: bool,
}

impl Pass<'_> {
    /// The open records the pass reads, by path: with no slice, those each person the table
    /// names owns or waits on; with one, the slice of every open record.
    fn records(&self, slice: Option<Slice>) -> Result<BTreeMap<String, Listed>> {
        let mut records = BTreeMap::new();
        let mut add = |listed: Vec<Listed>| {
            for item in listed {
                records.entry(item.path.clone()).or_insert(item);
            }
        };
        match slice {
            None => {
                for person in &self.rules.people {
                    for flag in ["--owner", "--waiting-on"] {
                        add(self.listed(&["open", &format!("{flag}={person}")])?);
                    }
                }
            }
            Some(slice) => add(self
                .listed(&["open"])?
                .into_iter()
                .filter(|item| in_slice(slice, &item.path))
                .collect()),
        }
        Ok(records)
    }

    /// The day of the ingest marker's window end, `None` with no marker, and the meetings of
    /// `slice` still `open` or `scheduled`, each with the threads it cites.
    fn meetings(&self, slice: Slice) -> Result<(Option<NaiveDate>, Vec<Listed>)> {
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
        let meetings = self
            .listed(&["open", "--kind", "meeting", "--threads"])?
            .into_iter()
            .filter(|item| in_slice(slice, &item.path))
            .collect();
        Ok((marker_day, meetings))
    }

    fn listed(&self, argv: &[&str]) -> Result<Vec<Listed>> {
        let data = read(self.client, argv)?;
        serde_json::from_value(data.get("items").cloned().unwrap_or(Value::Null))
            .with_context(|| format!("decoding the items of ctx {}", argv.join(" ")))
    }

    fn show(&self, path: &str) -> Result<Shown> {
        let data = read(self.client, &["record", "show", path])?;
        let text = |name: &str| {
            data.get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .with_context(|| format!("ctx record show {path} gave no {name}"))
        };
        Ok(Shown {
            text: text("text")?,
            sha256: text("sha256")?,
            frontmatter: data.get("frontmatter").cloned().unwrap_or(Value::Null),
        })
    }

    /// Writes `text` over the record at `path`, which read as `sha256`: `Ok(true)` once it is
    /// written, `Ok(false)` when another writer changed it since, and why when the server
    /// refused it or could not be asked.
    fn write(&self, path: &str, text: &str, sha256: &str) -> std::result::Result<bool, String> {
        match self.client.put(path, text, Some(sha256), self.session) {
            Ok(Written::Committed(_)) => Ok(true),
            Ok(Written::Stale(_)) => Ok(false),
            Ok(Written::Refused(refused)) => Err(refusal(&refused)),
            Ok(Written::ServerTooOld(server) | Written::TooOldForChange(server)) => Err(format!(
                "the server speaks protocol {server}, too old for a guarded write"
            )),
            Err(error) => Err(format!("{error:#}")),
        }
    }

    /// Settles one open commitment or question, as the table's rule for its type says.
    fn settle_record(&self, listed: &Listed) -> Verdict {
        let rule = match listed.kind.as_str() {
            "commitment" => &self.rules.commitment,
            "question" => &self.rules.question,
            _ => return Verdict::Left,
        };
        if rule.is_empty() {
            return Verdict::Left;
        }
        let path = listed.path.as_str();
        // A record another writer changed after this read is read again once.
        for _ in 0..2 {
            let shown = match self.show(path) {
                Ok(shown) => shown,
                Err(error) => return Verdict::Unreadable(format!("{error:#}")),
            };
            if shown.field("type") != Some(listed.kind.as_str())
                || !shown
                    .field("status")
                    .is_some_and(|status| OPEN_STATES.contains(&status))
            {
                return Verdict::Left;
            }
            let (status, settled) = match self.judge(rule, path) {
                Ok(judged) => judged,
                Err(verdict) => return verdict,
            };
            let mut lines = Vec::with_capacity(settled.len());
            let mut sources = Vec::with_capacity(settled.len());
            for item in &settled {
                let Some(source) = item
                    .links
                    .iter()
                    .find(|link| link.starts_with("https://"))
                    .or_else(|| item.links.first())
                else {
                    return Verdict::Unreadable(format!("{} names no web address", item.reference));
                };
                lines.push(format!(
                    "Closed by state: {} is {} (read {})",
                    item.reference, item.status, self.read_date
                ));
                sources.push(source.as_str());
            }
            let quotes: Vec<Quote<'_>> = lines
                .iter()
                .zip(&sources)
                .map(|(line, source)| Quote { line, source })
                .collect();
            let Some(text) = edited(&shown.text, &status, &quotes, &lines) else {
                return Verdict::Unreadable(
                    "its frontmatter cannot be changed in place".to_owned(),
                );
            };
            let closed = Closed {
                path: path.to_owned(),
                status,
                items: settled
                    .iter()
                    .map(|item| SettledItem {
                        reference: item.reference.clone(),
                        status: item.status.clone(),
                    })
                    .collect(),
            };
            if self.dry_run {
                return Verdict::Closed(closed);
            }
            match self.write(path, &text, &shown.sha256) {
                Ok(true) => return Verdict::Closed(closed),
                Ok(false) => {}
                Err(why) => return Verdict::Unreadable(why),
            }
        }
        Verdict::Unreadable("another writer changed it again after the pass read it".to_owned())
    }

    /// The status the record at `path` takes by `rule`, its type's rule, and the items that
    /// settle it, as its context answers them; or what the pass decides when it does not close.
    fn judge(
        &self,
        rule: &BTreeMap<String, String>,
        path: &str,
    ) -> std::result::Result<(String, Vec<Item>), Verdict> {
        let context = self
            .client
            .context(Scope::Record(path), Limits::default())
            .map_err(|error| Verdict::Unreadable(format!("{error:#}")))?;
        if let Some(why) = context.unavailable {
            return Err(Verdict::Unreadable(format!(
                "the context source is unavailable: {why}"
            )));
        }
        if context.dropped > 0 {
            return Err(Verdict::Unreadable(format!(
                "the context source left out {} item(s)",
                context.dropped
            )));
        }
        if context.items.is_empty() {
            return Err(Verdict::Left);
        }
        let mut statuses = BTreeSet::new();
        let mut unknown = None;
        for item in &context.items {
            match rule.get(&item.status) {
                Some(status) => {
                    statuses.insert(status.clone());
                }
                None if item.status == "unknown" => unknown = unknown.or(Some(item)),
                None => return Err(Verdict::Left),
            }
        }
        if let Some(item) = unknown {
            return Err(Verdict::Unreadable(format!(
                "{} is unknown",
                item.reference
            )));
        }
        let mut statuses = statuses.into_iter();
        match (statuses.next(), statuses.next()) {
            (Some(status), None) => Ok((status, context.items)),
            // Items whose states map to different statuses settle no one of them.
            _ => Err(Verdict::Left),
        }
    }

    /// Marks a meeting dated before `marker_day` that no stored notes or transcript shows was
    /// held, as `rule` says.
    fn settle_meeting(
        &self,
        rule: &MeetingSettle,
        marker_day: Option<NaiveDate>,
        listed: &Listed,
    ) -> Verdict {
        let path = listed.path.as_str();
        let Some(date) = listed.date else {
            return Verdict::Unreadable("it names no date".to_owned());
        };
        let Some(marker_day) = marker_day else {
            return Verdict::Unreadable(
                "there is no ingest marker to read its date against".to_owned(),
            );
        };
        if date >= marker_day {
            return Verdict::Left;
        }
        match self.has_notes(path, listed.threads.as_deref().unwrap_or_default()) {
            Ok(true) => return Verdict::Left,
            Ok(false) => {}
            Err(error) => return Verdict::Unreadable(format!("{error:#}")),
        }
        let line = format!("{DATE_PASSED} (read {})", self.read_date);
        for _ in 0..2 {
            let shown = match self.show(path) {
                Ok(shown) => shown,
                Err(error) => return Verdict::Unreadable(format!("{error:#}")),
            };
            if shown.field("type") != Some("meeting")
                || !shown
                    .field("status")
                    .is_some_and(|status| OPEN_MEETING_STATES.contains(&status))
                || shown.field("date") != Some(date.to_string().as_str())
            {
                return Verdict::Left;
            }
            let Some(text) = edited(
                &shown.text,
                &rule.date_passed,
                &[],
                std::slice::from_ref(&line),
            ) else {
                return Verdict::Unreadable(
                    "its frontmatter cannot be changed in place".to_owned(),
                );
            };
            let marked = Unconfirmed {
                path: path.to_owned(),
                status: rule.date_passed.clone(),
                date,
            };
            if self.dry_run {
                return Verdict::Unconfirmed(marked);
            }
            match self.write(path, &text, &shown.sha256) {
                Ok(true) => return Verdict::Unconfirmed(marked),
                Ok(false) => {}
                Err(why) => return Verdict::Unreadable(why),
            }
        }
        Verdict::Unreadable("another writer changed it again after the pass read it".to_owned())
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
        let mut titled = Vec::new();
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
            titled.push(key.as_str());
        }
        if titled.is_empty() {
            return Ok(false);
        }
        let mut argv = vec!["resolve", "--thread"];
        argv.extend(titled);
        let resolved: Vec<ResolvedThread> = serde_json::from_value(
            read(self.client, &argv)?
                .get("results")
                .cloned()
                .unwrap_or(Value::Null),
        )
        .with_context(|| format!("decoding the titles of the threads {path} cites"))?;
        for thread in &resolved {
            let Some(text) = &thread.text else {
                bail!(
                    "could not read the titles of {}: {}",
                    thread.input,
                    thread.error.as_deref().unwrap_or("nothing resolved")
                );
            };
            let pointers: BTreeSet<&str> = thread
                .records
                .iter()
                .map(|record| record.pointer.as_str())
                .collect();
            let mut lines = text.lines();
            while let Some(line) = lines.next() {
                // A rendered message names its pointer on a line of its own, and its title, when
                // it has one, on the next.
                if pointers.contains(line) && lines.next().is_some_and(is_notes_title) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

fn in_slice(slice: Slice, path: &str) -> bool {
    match slice {
        Slice::All => true,
        Slice::Hour(hour) => slice_of(path) == hour,
    }
}

/// Whether `title` is the title a meeting assistant gives the notes it writes:
/// `<event title> - <YYYY/MM/DD HH:MM TZ> - Notes by Gemini`.
#[must_use]
pub fn is_notes_title(title: &str) -> bool {
    let Some(rest) = title.strip_suffix(" - Notes by Gemini") else {
        return false;
    };
    let Some((event, when)) = rest.rsplit_once(" - ") else {
        return false;
    };
    let mut parts = when.split(' ');
    let (Some(day), Some(time), Some(zone), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return false;
    };
    let digits = |text: &str, count: usize| {
        text.len() == count && text.bytes().all(|byte| byte.is_ascii_digit())
    };
    let day: Vec<&str> = day.split('/').collect();
    let time: Vec<&str> = time.split(':').collect();
    !event.trim().is_empty()
        && matches!(day[..], [year, month, date] if digits(year, 4) && digits(month, 2) && digits(date, 2))
        && matches!(time[..], [hour, minute] if digits(hour, 2) && digits(minute, 2))
        && !zone.is_empty()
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

/// A claim a closed record gains in its `quotes`: its closing line, from the item's web address,
/// at tier 3.
struct Quote<'a> {
    line: &'a str,
    source: &'a str,
}

/// `text` with its frontmatter's `status` set to `status`, each of `quotes` added to the end of
/// its `quotes` list, and each of `lines` added to the end of its body as a paragraph of its own,
/// with every other line as it was. `None` when its frontmatter cannot be changed so in place: it
/// has no frontmatter, one `status` line or `quotes` block list in the form this writes, or the
/// changed frontmatter does not read as the old one but for those changes.
fn edited(text: &str, status: &str, quotes: &[Quote<'_>], lines: &[String]) -> Option<String> {
    let rest = text.strip_prefix("---\n")?;
    let mut front: Vec<String> = Vec::new();
    let mut body = None;
    let mut offset = 0;
    for line in rest.split_inclusive('\n') {
        let bare = line.strip_suffix('\n').unwrap_or(line);
        if bare.contains('\r') {
            return None;
        }
        offset += line.len();
        if bare == "---" {
            body = Some(rest.get(offset..)?);
            break;
        }
        front.push(bare.to_owned());
    }
    let body = body?;

    let status_lines: Vec<usize> = front
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with("status:"))
        .map(|(index, _)| index)
        .collect();
    let [status_line] = status_lines[..] else {
        return None;
    };
    *front.get_mut(status_line)? = format!("status: {status}");

    if !quotes.is_empty() {
        let mut entries = Vec::new();
        let opening = front.iter().position(|line| line.starts_with("quotes:"));
        let (at, indent) = if let Some(opening) = opening {
            if front.get(opening)?.trim_end() != "quotes:" {
                return None;
            }
            let block = front
                .iter()
                .skip(opening + 1)
                .take_while(|line| line.starts_with(' ') || line.starts_with('-'))
                .count();
            let first = front.get(opening + 1..=opening + block)?.first()?;
            let indent = first.len() - first.trim_start().len();
            if !first.trim_start().starts_with("- ") {
                return None;
            }
            (opening + 1 + block, " ".repeat(indent))
        } else {
            front.push("quotes:".to_owned());
            (front.len(), "  ".to_owned())
        };
        for quote in quotes {
            entries.push(format!("{indent}- quote: {}", yaml_string(quote.line)?));
            entries.push(format!("{indent}  source: {}", yaml_string(quote.source)?));
            entries.push(format!("{indent}  tier: 3"));
        }
        let after = front.split_off(at);
        front.extend(entries);
        front.extend(after);
    }

    let mut changed = String::with_capacity(text.len() + 256);
    changed.push_str("---\n");
    for line in &front {
        changed.push_str(line);
        changed.push('\n');
    }
    changed.push_str("---\n");
    let body = body.trim_end_matches('\n');
    changed.push_str(body);
    for (index, line) in lines.iter().enumerate() {
        if index > 0 || !body.trim().is_empty() {
            changed.push_str("\n\n");
        }
        changed.push_str(line);
    }
    changed.push('\n');

    // The changed frontmatter must read as the old one with only these changes.
    let mut expected = frontmatter(text)?;
    let fields = expected.as_object_mut()?;
    fields.insert("status".to_owned(), Value::String(status.to_owned()));
    if !quotes.is_empty() {
        let list = fields
            .entry("quotes")
            .or_insert_with(|| Value::Array(Vec::new()))
            .as_array_mut()?;
        for quote in quotes {
            list.push(serde_json::json!({"quote": quote.line, "source": quote.source, "tier": 3}));
        }
    }
    (frontmatter(&changed)? == expected).then_some(changed)
}

/// `text` as a YAML double-quoted scalar: JSON's string form, which YAML reads the same.
fn yaml_string(text: &str) -> Option<String> {
    serde_json::to_string(text).ok()
}

/// A record's frontmatter as JSON, as the tree reads it.
fn frontmatter(text: &str) -> Option<Value> {
    let document = Doc::from_text(PathBuf::from("record.md"), text.to_owned());
    if document.front_error.is_some() {
        return None;
    }
    document.frontmatter_json().ok()
}

#[cfg(test)]
mod tests {
    use super::{edited, is_notes_title, parse_slice, slice_of, Quote, Slice};

    const LINE: &str = "Closed by state: ACME-1 is merged (read 2026-12-19)";
    const SOURCE: &str = "https://tracker.example/ACME-1";

    fn quote() -> [Quote<'static>; 1] {
        [Quote {
            line: LINE,
            source: SOURCE,
        }]
    }

    fn line() -> [String; 1] {
        [LINE.to_owned()]
    }

    /// A record with no `quotes` gains a list holding the new claim, after every other field.
    #[test]
    fn a_record_with_a_single_quote_gains_a_quotes_list() {
        let text = "---\ntype: commitment\nstatus: open\nquote: \"I will.\"\nsource: a call\ntier: 3\n---\nTracked by ACME-1.\n";
        assert_eq!(
            edited(text, "completed", &quote(), &line()).as_deref(),
            Some(
                "---\ntype: commitment\nstatus: completed\nquote: \"I will.\"\nsource: a call\ntier: 3\n\
                 quotes:\n  - quote: \"Closed by state: ACME-1 is merged (read 2026-12-19)\"\n    \
                 source: \"https://tracker.example/ACME-1\"\n    tier: 3\n---\nTracked by ACME-1.\n\n\
                 Closed by state: ACME-1 is merged (read 2026-12-19)\n"
            )
        );
    }

    /// The claim joins a `quotes` list at the end, in the list's own indentation, whether its
    /// entries are indented under the key or start at the margin, and fields after it stay.
    #[test]
    fn the_claim_joins_a_quotes_list_in_its_own_indentation() {
        for indent in ["", "  "] {
            let text = format!(
                "---\ntype: question\nstatus: open\nquotes:\n{indent}- quote: \"Which first?\"\n{indent}  source: a call\n{indent}  tier: 3\nowner: Ada\n---\nAsked.\n"
            );
            let changed = edited(&text, "answered", &quote(), &line());
            assert_eq!(
                changed,
                Some(format!(
                    "---\ntype: question\nstatus: answered\nquotes:\n{indent}- quote: \"Which first?\"\n{indent}  source: a call\n{indent}  tier: 3\n\
                     {indent}- quote: \"{LINE}\"\n{indent}  source: \"{SOURCE}\"\n{indent}  tier: 3\nowner: Ada\n---\nAsked.\n\n{LINE}\n"
                ))
            );
        }
    }

    /// A frontmatter this cannot change in place is left: no `status` line, two of them, a
    /// `quotes` written as a flow list, or none at all.
    #[test]
    fn a_frontmatter_it_cannot_change_in_place_is_left() {
        for text in [
            "---\ntype: commitment\n---\nNo status.\n",
            "---\ntype: commitment\nstatus: open\nstatus: open\n---\nTwo.\n",
            "---\ntype: commitment\nstatus: open\nquotes: [{quote: a, source: b, tier: 3}]\n---\nFlow.\n",
            "No frontmatter at all.\n",
            "---\r\ntype: commitment\r\nstatus: open\r\n---\r\nCarriage returns.\r\n",
        ] {
            assert_eq!(edited(text, "completed", &quote(), &line()), None, "{text}");
        }
    }

    /// A meeting changes its status and gains its line, and nothing else.
    #[test]
    fn a_meeting_changes_only_its_status_and_gains_its_line() {
        let text = "---\ntype: meeting\nstatus: scheduled\ndate: 2026-11-18\n---\n";
        assert_eq!(
            edited(text, "unconfirmed", &[], &["Date passed.".to_owned()]).as_deref(),
            Some("---\ntype: meeting\nstatus: unconfirmed\ndate: 2026-11-18\n---\nDate passed.\n")
        );
    }

    #[test]
    fn notes_titles_are_a_meeting_assistants() {
        for title in [
            "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini",
            "Plan - review - 2026/01/02 09:30 GMT+01:00 - Notes by Gemini",
        ] {
            assert!(is_notes_title(title), "{title}");
        }
        for title in [
            "Weekly sync",
            "Weekly sync - Notes by Gemini",
            " - 2026/11/18 10:00 PST - Notes by Gemini",
            "Weekly sync - 2026/11/18 10:00 - Notes by Gemini",
            "Weekly sync - 2026-11-18 10:00 PST - Notes by Gemini",
            "Weekly sync - 2026/11/18 10:00 PST - Notes by Gemini (copy)",
        ] {
            assert!(!is_notes_title(title), "{title}");
        }
    }

    #[test]
    fn a_slice_is_an_hour_or_all() {
        assert_eq!(parse_slice("all"), Ok(Slice::All));
        assert_eq!(parse_slice("0"), Ok(Slice::Hour(0)));
        assert_eq!(parse_slice("23"), Ok(Slice::Hour(23)));
        assert!(parse_slice("24").is_err());
        assert!(parse_slice("-1").is_err());
        assert!(slice_of("commitments/widget.md") < 24);
    }
}
