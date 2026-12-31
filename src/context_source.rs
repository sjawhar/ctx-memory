//! The context source: an optional program that says what a system the graph does not ingest,
//! such as an issue tracker, knows about the subjects a window, thread or record names.
//!
//! `[context_source]` in `ctx.toml` names the program. It gets one JSON request on standard
//! input, `{"window": <id>, "subjects": [<subject>…]}`, and answers on standard output with
//! `{"items": [{"ref", "title", "status", "updated_at", "closed_at", "links"}…], "unavailable": <reason>}`.
//! A tracked or raised read ([`Scope::Tracked`], [`Scope::Raised`]) also sends `"closing": true`,
//! which asks for one more field of each closed issue, `closing`: what was written there as it was
//! closed; and `closing_at`, the time of the first of those words, or of the close when that came
//! first.
//! A read that [`Asks`] for them also sends `"since": <RFC 3339 time>`, which asks for each item's
//! `activity`, the comments and answers written after that time, each `{at, author, author_type,
//! text, link, last_line}`, `last_line` the last line of the whole text, by which a text cut
//! short still shows its signature; and `"later_of": [<subject>…]`, which asks each merged change
//! one of those subjects names for `later_changes`, the merged pull requests after it that changed
//! one of its files, each `{ref, title, merged_at, link, body}`, with `later_omitted`, the count
//! of those it left out. A record read names in `later_of` only the subjects of the record's own
//! text and the GitHub items its sources are messages on, never one a thread it cites only
//! mentions. Each
//! activity entry's `author_kind` is the server's, by the tree's GitHub agent patterns and
//! signatures ([`crate::eligibility::GithubAgents`]) read on the text's first line and on
//! `last_line`, or on the text's last line when the program gives none, never the program's.
//! A subject is a key the configured pattern matches or a web address under a configured
//! prefix. A window uses the messages `ctx pending` lists of it, each by the record that stands
//! for it (of a window worked in pages, the page `ctx pending` lists), and every open record's
//! `tracked_by`; a thread or record uses only its own messages and citations. A record's
//! three reads may come from one run ([`record`]).
//!
//! What it answers reaches an agent that reads text outside parties wrote, so every field is
//! cut and cleaned here, whatever the program did: control characters go, a title is at most
//! [`TITLE_CHARS`] characters, an item at most [`ITEM_BYTES`] bytes and the whole answer,
//! subjects included, at most [`ANSWER_BYTES`]. A link is kept only when it is a whole
//! `https://` address or one pointer of a configured source. A program that is missing,
//! fails, outlives its time or prints anything but that JSON makes the answer `unavailable`,
//! never an error: context is optional, and the cycle goes on without it. Each run is one line
//! on standard error. A program that wrote a line that is not blank on its standard error adds one
//! line before it, naming the program and how it ended, with the last such line, so the operator
//! sees why it failed, or what it counted when it answered; nothing it wrote there reaches the
//! answer. One that prints more than [`OUTPUT_BYTES`] adds no such line.

pub mod record;
pub mod scope;

use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::ContextSourceConfig;
use crate::eligibility::{AuthorKind, Eligibility, GithubAgents};
use crate::pointer::{is_web_address, Schemes};
use crate::proc;
use crate::redact::{flattened, one_line};

/// What one context read is about, named as its caller gave it: `Scope` owns the name and
/// `Scope<&str>` borrows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scope<S = String> {
    /// A completed window's id.
    Window(S),
    /// A source pointer, whose stored thread is read.
    Thread(S),
    /// A record's path in the tree.
    Record(S),
    /// A record's path in the tree, read for what the record itself tracks: only the subjects
    /// its own text names, its provenance fields (`source`, `sources`, `quote`, `quotes`) left
    /// out and no thread it cites read. `ctx settle` judges a record on these.
    Tracked(S),
    /// A record's path in the tree, read for where the record was raised: the GitHub items its
    /// sources are messages on, and none when it rests on anything else. `ctx settle` asks for these when the record tracks nothing.
    Raised(S),
}

impl<S: AsRef<str>> Scope<S> {
    /// The same scope, its name borrowed.
    #[must_use]
    pub fn as_deref(&self) -> Scope<&str> {
        match self {
            Self::Window(window) => Scope::Window(window.as_ref()),
            Self::Thread(pointer) => Scope::Thread(pointer.as_ref()),
            Self::Record(path) => Scope::Record(path.as_ref()),
            Self::Tracked(path) => Scope::Tracked(path.as_ref()),
            Self::Raised(path) => Scope::Raised(path.as_ref()),
        }
    }

    /// How the request to the program and the answer name the scope: a window by its id, a
    /// thread or a record by its name after `thread:` or `record:`. A record read for what it
    /// tracks or where it was raised is named as the record is: the program answers by subjects alone.
    #[must_use]
    pub fn label(&self) -> String {
        match self.as_deref() {
            Scope::Window(window) => window.to_owned(),
            Scope::Thread(pointer) => format!("thread:{pointer}"),
            Scope::Record(path) | Scope::Tracked(path) | Scope::Raised(path) => {
                format!("record:{path}")
            }
        }
    }
}

/// The most seconds one run of the program may take, and the default.
pub const TOTAL_SECONDS: u64 = 60;
/// The most subjects one request names.
pub const MAX_SUBJECTS: usize = 30;
/// The most bytes the subjects of one request take together.
pub const SUBJECT_BYTES: usize = 8 * 1024;
/// The most bytes one answer takes, as JSON, subjects and all.
pub const ANSWER_BYTES: usize = 48 * 1024;
/// The most bytes one item takes, as JSON.
pub const ITEM_BYTES: usize = 1536;
/// The most characters of a title.
pub const TITLE_CHARS: usize = 200;
/// The most bytes of standard output read from the program; more makes the answer unavailable.
pub const OUTPUT_BYTES: usize = 256 * 1024;
/// The most bytes of the program's standard error kept: the whole lines among its last ones, where
/// a failing program says why and an answering one may count its calls.
const STDERR_BYTES: usize = 16 * 1024;
/// The most characters of an item's `ref`, `status` or `updated_at` or `closed_at`, and of a subject.
const FIELD_CHARS: usize = 200;
/// The most characters of one link; a longer link is dropped, never cut.
const LINK_CHARS: usize = 500;
/// The most characters of an item's `closing`; a longer one is dropped, never cut, since the end
/// of it may say what is still owed.
const CLOSING_CHARS: usize = 4000;
/// The most links one item keeps.
const MAX_LINKS: usize = 10;
/// The most characters of the reason a program gives for being unavailable.
const REASON_CHARS: usize = 200;
/// The most characters of one activity entry's text, or of a later change's body: what is past
/// it is cut.
pub const ENTRY_CHARS: usize = 1500;
/// The most activity entries of an item kept from each end: its earliest and its newest.
pub const ENTRIES_EACH_END: usize = 6;
/// The most bytes the activity and the later changes of one answer's items take together.
pub const ACTIVITY_BYTES: usize = 30 * 1024;
/// The most later changes one item keeps.
pub const MAX_LATER_CHANGES: usize = 5;

/// What a read asks of the program beyond the items' states: each item's activity after
/// `since`, and, with `later`, a merged change's later changes. The default asks neither.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Asks {
    pub since: Option<DateTime<Utc>>,
    pub later: bool,
}

/// What the program is sent on standard input.
#[derive(Serialize)]
struct Request<'a> {
    window: &'a str,
    subjects: &'a [String],
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    closing: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<String>,
    /// The subjects whose merged changes' later changes to read: the record's own, never one a
    /// thread it cites only mentions. Empty asks for none.
    #[serde(skip_serializing_if = "<[String]>::is_empty")]
    later_of: &'a [String],
}

/// What the program prints, before it is cleaned. Unknown fields are ignored, so a program
/// may say more than this reads; an answer with neither `items` nor `unavailable` is malformed.
#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    items: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    unavailable: Option<serde_json::Value>,
    /// How many items the program gave without the activity and later changes asked of them.
    #[serde(default)]
    activity_dropped: usize,
}

/// One item as the program printed it: `ref`, `title` and `status` are required.
#[derive(Deserialize)]
struct RawItem {
    #[serde(rename = "ref")]
    reference: String,
    title: String,
    status: String,
    #[serde(default)]
    updated_at: Option<String>,
    #[serde(default)]
    closed_at: Option<String>,
    #[serde(default)]
    closing: Option<String>,
    #[serde(default)]
    closing_at: Option<String>,
    #[serde(default)]
    links: Vec<String>,
    #[serde(default)]
    activity: Vec<serde_json::Value>,
    /// How many entries between the earliest and the newest the program left out.
    #[serde(default)]
    activity_omitted: usize,
    #[serde(default)]
    later_changes: Vec<serde_json::Value>,
    /// How many later changes the program may have missed past its own bounds.
    #[serde(default)]
    later_omitted: usize,
}

/// One activity entry as the program printed it.
#[derive(Deserialize)]
struct RawEntry {
    author: String,
    #[serde(default)]
    author_type: Option<String>,
    text: String,
    #[serde(default)]
    link: Option<String>,
    /// The last line of the raw text that is not blank, before the program cut or joined it,
    /// with its leading white space: where an agent can sign, as on the first line. A program that
    /// gives none leaves both to be read from `text`.
    #[serde(default)]
    last_line: Option<String>,
}

/// One later change as the program printed it.
#[derive(Deserialize)]
struct RawChange {
    #[serde(rename = "ref")]
    reference: String,
    title: String,
    merged_at: String,
    link: String,
    #[serde(default)]
    body: String,
}

/// A comment or an answer written on an item after the time a read asked from, cleaned.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Activity {
    /// When it was written, RFC 3339 in UTC.
    pub at: String,
    pub author: String,
    /// Who the server reads the author as: a person, an agent, a bot, or unknown.
    pub author_kind: AuthorKind,
    /// At most [`ENTRY_CHARS`] characters on one line. An entry with no text is counted in its
    /// item's `activity_omitted` instead.
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
}

/// A merged pull request after a merged change that changed one of its files, cleaned.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct LaterChange {
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    /// When it merged, RFC 3339 in UTC.
    pub merged_at: String,
    pub link: String,
    /// The start of its description, at most [`ENTRY_CHARS`] characters on one line.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// One thing the context source knows about, cleaned.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Item {
    #[serde(rename = "ref")]
    pub reference: String,
    pub title: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// When it closed or merged, where the program says so. A comment on a closed item moves
    /// `updated_at`, never this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_at: Option<String>,
    /// For a tracked or raised read, what was written on this issue as it was closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing: Option<String>,
    /// The time `closing` speaks from: of its first words, or of the close when that came first. A
    /// message written later may ask for what those words do not cover.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_at: Option<String>,
    /// The item's links, each a whole `https://` address or one pointer of a configured source:
    /// the first is the item's own address, and any after it are links it carries, such as an
    /// ask's issue page.
    #[serde(default)]
    pub links: Vec<String>,
    /// For a read that asked `since`, the comments and answers after it, oldest first: at most
    /// [`ENTRIES_EACH_END`] of the earliest and as many of the newest.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activity: Vec<Activity>,
    /// How many entries were left out: those between the earliest and the newest, and each the
    /// program blanked or ctx could not read.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub activity_omitted: usize,
    /// For a read that asked `later`, of a merged change, the merged pull requests after it that
    /// changed one of its files, at most [`MAX_LATER_CHANGES`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub later_changes: Vec<LaterChange>,
    /// How many later changes the program may have missed past its own bounds on what it reads.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub later_omitted: usize,
}

/// The context of one window, as `GET /v1/windows/<id>/context` and `ctx context` answer it.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct WindowContext {
    pub window: String,
    pub subjects: Vec<String>,
    pub items: Vec<Item>,
    /// Items left out because they were malformed, too large, or past the answer's size.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub dropped: usize,
    /// Subjects a thread, record or tracked read left out, past the cap of subjects or of bytes:
    /// an item the scope names may be among them.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub subjects_dropped: usize,
    /// For a tracked or raised record: the newest stored message it cites, by its pointer and time. `None`
    /// for any other scope, or a record that cites no stored message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub newest_cited: Option<CitedMessage>,
    /// The items whose activity and later changes were left out, past [`ACTIVITY_BYTES`] or the
    /// answer's size: their states stand, and what was written on them is not all there.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub activity_dropped: usize,
    /// Why there is no context: the program failed, or said it could not answer. No change
    /// may rest on context while this is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unavailable: Option<String>,
}

/// A stored message a record cites: its pointer and when it was written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitedMessage {
    pub pointer: String,
    pub ts: DateTime<Utc>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
const fn is_zero(count: &usize) -> bool {
    *count == 0
}

impl WindowContext {
    /// The answer for a tree with no context source: nothing, and nothing wrong.
    #[must_use]
    pub fn empty(window: &str) -> Self {
        Self {
            window: window.to_owned(),
            subjects: Vec::new(),
            items: Vec::new(),
            dropped: 0,
            subjects_dropped: 0,
            newest_cited: None,
            activity_dropped: 0,
            unavailable: None,
        }
    }

    /// Whether the answer may lack an item its scope names, or an item's later changes: it left a
    /// subject or an item out past one read's limits, or the later changes of an item past its
    /// bytes.
    #[must_use]
    pub const fn left_out(&self) -> bool {
        self.subjects_dropped > 0 || self.dropped > 0 || self.activity_dropped > 0
    }
}

/// Checks a `[context_source]` table.
///
/// # Errors
///
/// Returns an error when the command is empty, the key pattern does not compile or matches
/// the empty string, a link prefix is not an http or https address, or the timeout is zero or
/// over [`TOTAL_SECONDS`].
pub fn validate(config: &ContextSourceConfig) -> Result<()> {
    if config
        .command
        .first()
        .is_none_or(|program| program.trim().is_empty())
    {
        bail!("command must name a program");
    }
    crate::server::identity::Allowed::callers(&config.callers)
        .context("callers must name who may read a window's context")?;
    if let Some(pattern) = config.key_pattern.as_deref() {
        let compiled = Regex::new(pattern).context("key_pattern")?;
        if compiled.is_match("") {
            bail!("key_pattern {pattern:?} matches empty text, so every message would match it");
        }
    }
    for prefix in &config.link_prefixes {
        if !is_web_address(prefix) {
            bail!("link_prefixes entry {prefix:?} is not an http or https address");
        }
    }
    if let Some(seconds) = config.timeout_secs {
        if seconds == 0 || seconds > TOTAL_SECONDS {
            bail!("timeout_secs must be 1 to {TOTAL_SECONDS}, got {seconds}");
        }
    }
    Ok(())
}

/// Why the requested context scope is malformed or absent from the stored data.
#[derive(Debug)]
pub enum Refused {
    /// A malformed scope.
    Malformed(String),
    /// A scope that does not exist in the stored data.
    Missing(String),
}

impl std::fmt::Display for Refused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(reason) | Self::Missing(reason) => formatter.write_str(reason),
        }
    }
}

impl std::error::Error for Refused {}

/// What one call may spend, at most [`MAX_SUBJECTS`] subjects and [`TOTAL_SECONDS`]. A caller
/// may narrow either: the ingest runner gives each window's read both whole, and a thread round
/// or a maintenance chunk gives each read at most 20 seconds of what is left of its own time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    pub max_subjects: usize,
    pub seconds: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_subjects: MAX_SUBJECTS,
            seconds: TOTAL_SECONDS,
        }
    }
}

impl Limits {
    /// These limits, each at most the default.
    #[must_use]
    pub fn capped(max_subjects: Option<usize>, seconds: Option<u64>) -> Self {
        Self {
            max_subjects: max_subjects.unwrap_or(MAX_SUBJECTS).min(MAX_SUBJECTS),
            seconds: seconds.unwrap_or(TOTAL_SECONDS).min(TOTAL_SECONDS),
        }
    }
}

/// What one window's context needs, read from the tree by [`scope::prepare`]: the program, the
/// subjects and how many were left out, the pointer schemes the tree's sources own, the time the
/// call may take, and, for a tracked or raised record, the newest stored message it cites.
pub struct Prepared {
    pub window: String,
    pub config: ContextSourceConfig,
    pub subjects: Vec<String>,
    pub subjects_dropped: usize,
    pub schemes: Schemes,
    pub seconds: u64,
    pub newest_cited: Option<CitedMessage>,
    /// Whether to ask what was written as each closed issue closed.
    pub closing: bool,
    /// What else to ask of each item, and the rule that reads who wrote its activity.
    pub asks: Asks,
    /// The subjects whose later changes a read that asks `later` reads: a record's own.
    pub later_of: Vec<String>,
    pub authors: GithubAgents,
}

impl Prepared {
    /// This read, asking the program for what `asks` names too, with the tree's rule that reads
    /// who wrote an item's activity.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree's eligibility rule cannot be read.
    pub fn asking(mut self, context: &crate::context::Context, asks: Asks) -> Result<Self> {
        if asks != Asks::default() {
            self.asks = asks;
            self.authors = Eligibility::configured(&context.config)?.github_agents();
        }
        Ok(self)
    }

    /// What the items may take: the answer's cap less everything else it holds, with room for
    /// the largest `dropped` count and `unavailable` reason it can carry.
    fn budget(&self) -> usize {
        let envelope = serde_json::to_vec(&WindowContext {
            window: self.window.clone(),
            subjects: self.subjects.clone(),
            items: Vec::new(),
            dropped: usize::MAX,
            subjects_dropped: usize::MAX,
            activity_dropped: usize::MAX,
            newest_cited: Some(CitedMessage {
                pointer: "x".repeat(LINK_CHARS),
                ts: DateTime::<Utc>::MAX_UTC,
            }),
            unavailable: Some("x".repeat(REASON_CHARS)),
        })
        .map_or(ANSWER_BYTES, |json| json.len());
        ANSWER_BYTES.saturating_sub(envelope)
    }

    /// Runs the program on this read's subjects, or does not when it has none or no time. A line
    /// the program wrote on its standard error is relayed to this one's.
    fn run(&self) -> Ran {
        if self.subjects.is_empty() {
            return Ran::default();
        }
        if self.seconds == 0 {
            let reason = "the caller's time for context ran out";
            return Ran::unavailable(reason, reason);
        }
        let request = Request {
            window: &self.window,
            subjects: &self.subjects,
            closing: self.closing,
            since: self
                .asks
                .since
                .map(|since| since.to_rfc3339_opts(SecondsFormat::Secs, true)),
            later_of: if self.asks.later { &self.later_of } else { &[] },
        };
        let relay = |ended: &str, line: Option<&String>| {
            if let Some(line) = line {
                eprintln!("{}", relay_line(&self.window, &self.config, ended, line));
            }
        };
        match call(&self.config, &request, self.seconds) {
            Ok((ran, said)) => {
                relay("it answered", said.as_ref());
                ran
            }
            Err(failure) => {
                relay(&failure.reason, failure.stderr.as_ref());
                Ran::unavailable(&failure.reason, &failure.detail)
            }
        }
    }

    /// What this read answers when the program gave `ran` for its subjects.
    fn answer(self, ran: Ran) -> WindowContext {
        let cleaning = Cleaning {
            schemes: &self.schemes,
            closing: self.closing,
            asks: self.asks,
            authors: &self.authors,
        };
        let cleaned = clean(ran.items, &cleaning, self.budget());
        WindowContext {
            window: self.window,
            subjects: self.subjects,
            items: cleaned.items,
            dropped: cleaned.dropped,
            subjects_dropped: self.subjects_dropped,
            newest_cited: self.newest_cited,
            // The items whose activity and later changes the program itself left out, past its
            // bounds, are among them.
            activity_dropped: cleaned
                .activity_dropped
                .saturating_add(ran.activity_dropped),
            unavailable: ran.unavailable,
        }
    }
}

/// Runs the context source for one window and answers with what it said, cleaned, or with
/// why it could not. Never fails: a program that fails makes the answer `unavailable`. One
/// line on standard error says what the run did.
#[must_use]
pub fn read(prepared: Prepared) -> WindowContext {
    let started = Instant::now();
    let ran = prepared.run();
    let detail = ran.detail.clone();
    let answer = prepared.answer(ran);
    eprintln!(
        "{}",
        log_line(&answer, started.elapsed(), detail.as_deref())
    );
    answer
}

/// The line that relays the last line a program wrote on its standard error: the scope, the
/// program and how it ended, then that line. Both are outside text, so each is one line with no
/// credential and cut to a log line's length, as every line quoting outside text is
/// ([`one_line`]); the credentials go before the cut, so no cut leaves part of one. They are cut
/// apart, so a long scope takes no room from what the program wrote.
fn relay_line(window: &str, config: &ContextSourceConfig, reason: &str, line: &str) -> String {
    let program = config.command.first().map_or("", String::as_str);
    format!(
        "{}; its last line on standard error: {}",
        one_line(&format!(
            "context source: window {window}: {program}: {reason}"
        )),
        one_line(line)
    )
}

/// The last line of `stderr` with anything to show once flattened (no control character or
/// white space alone), or `None` when every line is blank.
fn last_stderr_line(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .rev()
        .find(|line| !flattened(line).is_empty())
        .map(str::to_owned)
}

/// The one line a run writes to standard error: counts and times, never an item's text.
fn log_line(answer: &WindowContext, elapsed: Duration, detail: Option<&str>) -> String {
    let bytes = serde_json::to_vec(&answer.items).map_or(0, |items| items.len());
    let mut line = format!(
        "context source: window {}: {} subjects, {} items, {} dropped, {bytes} bytes, {} ms",
        answer.window,
        answer.subjects.len(),
        answer.items.len(),
        answer.dropped,
        elapsed.as_millis()
    );
    if let Some(detail) = detail {
        line.push_str(", unavailable: ");
        line.push_str(detail);
    }
    one_line(&line)
}

/// Why a run gave no context: what the answer says, what the log line says, and, for a program
/// that failed, the last line that is not blank of what it wrote on its standard error.
struct Failure {
    reason: String,
    detail: String,
    stderr: Option<String>,
}

impl Failure {
    fn new(reason: &str, detail: impl Into<String>) -> Self {
        Self {
            reason: reason.to_owned(),
            detail: detail.into(),
            stderr: None,
        }
    }

    /// This failure, with the last line that is not blank of the program's standard error.
    fn with_stderr(self, stderr: &str) -> Self {
        Self {
            stderr: last_stderr_line(stderr),
            ..self
        }
    }
}

/// What one run of the program gave, its items as it printed them.
#[derive(Clone, Debug, Default)]
struct Ran {
    items: Vec<serde_json::Value>,
    /// How many items the program gave without the activity and later changes asked of them.
    activity_dropped: usize,
    /// Why there are none: what the answer says.
    unavailable: Option<String>,
    /// Why there are none: what the log line says.
    detail: Option<String>,
}

impl Ran {
    fn unavailable(reason: &str, detail: &str) -> Self {
        Self {
            unavailable: Some(reason.to_owned()),
            detail: Some(detail.to_owned()),
            ..Self::default()
        }
    }
}

/// The items of an answer, cleaned, how many were left out, and those of them whose activity and
/// later changes were left out.
struct Cleaned {
    items: Vec<Item>,
    dropped: usize,
    activity_dropped: usize,
}

/// What cleaning an answer reads beside the answer: the pointer schemes the tree's sources own,
/// what the read asked for, and the rule that reads who wrote an activity entry.
struct Cleaning<'a> {
    schemes: &'a Schemes,
    closing: bool,
    asks: Asks,
    authors: &'a GithubAgents,
}

/// Runs the program once: what it gave, and the last line it wrote on its standard error, which
/// goes to the log and nowhere else.
fn call(
    config: &ContextSourceConfig,
    asked: &Request<'_>,
    seconds: u64,
) -> Result<(Ran, Option<String>), Failure> {
    let request = serde_json::to_vec(asked)
        .map_err(|error| Failure::new("the request could not be written", error.to_string()))?;
    let Some((program, arguments)) = config.command.split_first() else {
        return Err(Failure::new(
            "no program is configured",
            "no program is configured",
        ));
    };
    let mut command = Command::new(program);
    command.args(arguments);
    let timeout = Duration::from_secs(seconds);
    let output = proc::run_command_limited(
        command,
        program,
        &request,
        timeout,
        OUTPUT_BYTES,
        STDERR_BYTES,
    )
    .map_err(|error| {
        let detail = format!("{error:#}");
        if let Some(stopped) = error.downcast_ref::<proc::TimedOut>() {
            Failure::new(
                &format!(
                    "the context source did not answer within {}s",
                    timeout.as_secs()
                ),
                detail,
            )
            .with_stderr(stopped.stderr())
        } else {
            Failure::new(
                &format!(
                    "the context source could not be run, or printed more than {OUTPUT_BYTES} bytes"
                ),
                detail,
            )
        }
    })?;
    if !output.success() {
        let status = output.code.map_or_else(
            || "was stopped by a signal".to_owned(),
            |code| format!("exited with status {code}"),
        );
        let reason = format!("the context source {status}");
        return Err(Failure::new(&reason, reason.clone()).with_stderr(&output.stderr));
    }
    match answered(&output.stdout) {
        Ok(ran) => Ok((ran, last_stderr_line(&output.stderr))),
        Err(failure) => Err(failure.with_stderr(&output.stderr)),
    }
}

/// What `stdout`, the standard output of a program that exited with status 0, answers.
fn answered(stdout: &str) -> Result<Ran, Failure> {
    let answer: Answer = serde_json::from_str::<serde_json::Value>(stdout)
        .ok()
        .filter(serde_json::Value::is_object)
        .and_then(|value| serde_json::from_value(value).ok())
        .ok_or_else(|| {
            Failure::new(
                "the context source printed something other than its JSON answer",
                "its answer is not one JSON object of the answer's shape",
            )
        })?;
    let unavailable = match answer.unavailable {
        None | Some(serde_json::Value::Null | serde_json::Value::Bool(false)) => None,
        Some(serde_json::Value::String(reason)) if !single_line(&reason, 1).is_empty() => {
            Some(single_line(&reason, REASON_CHARS))
        }
        Some(_) => Some("the context source said it could not answer".to_owned()),
    };
    if let Some(reason) = unavailable {
        return Ok(Ran::unavailable(&reason, &reason));
    }
    let Some(items) = answer.items else {
        return Err(Failure::new(
            "the context source printed something other than its JSON answer",
            "its answer has neither items nor unavailable",
        ));
    };
    Ok(Ran {
        items,
        activity_dropped: answer.activity_dropped,
        ..Ran::default()
    })
}

/// The items a program answered with, each cleaned, while they take at most `budget` bytes,
/// and how many were left out. An item that is not an object with a text `ref`, `title` and
/// `status` is left out too. Every item comes before any item's activity and later changes:
/// those join their item while the answer has room and the answer's together take at most
/// [`ACTIVITY_BYTES`], with as many of its entries and changes as fit ([`fitted`]); an item they
/// cannot join even as counts is counted.
fn clean(raw: Vec<serde_json::Value>, cleaning: &Cleaning<'_>, budget: usize) -> Cleaned {
    let mut items = Vec::new();
    let mut extras = Vec::new();
    let mut dropped = 0;
    let mut bytes = 2;
    for raw in raw {
        let Some((item, extra)) = Some(raw)
            .filter(serde_json::Value::is_object)
            .and_then(|raw| serde_json::from_value::<RawItem>(raw).ok())
            .and_then(|raw| clean_item(raw, cleaning))
        else {
            dropped += 1;
            continue;
        };
        let size = item_bytes(&item).saturating_add(1);
        if bytes + size > budget {
            dropped += 1;
            continue;
        }
        bytes += size;
        items.push(item);
        extras.push(extra);
    }
    let mut activity_dropped = 0;
    let mut activity_bytes = 0;
    for (item, extra) in items.iter_mut().zip(extras) {
        if extra.is_empty() {
            continue;
        }
        let room = budget
            .saturating_sub(bytes)
            .min(ACTIVITY_BYTES.saturating_sub(activity_bytes));
        let Some((joined, added)) = fitted(item, extra, room) else {
            activity_dropped += 1;
            continue;
        };
        bytes += added;
        activity_bytes += added;
        *item = joined;
    }
    Cleaned {
        items,
        dropped,
        activity_dropped,
    }
}

/// `item` with `extra` joined, and the bytes that adds, at most `room`: while it adds more, an
/// activity entry from the middle (the earliest and newest stay) or else the oldest later change
/// goes, the longer list first, each counted in its item's `activity_omitted` or
/// `later_omitted`. `None` when not even the counts alone fit.
fn fitted(item: &Item, mut extra: Extra, room: usize) -> Option<(Item, usize)> {
    let before = item_bytes(item);
    loop {
        let mut joined = item.clone();
        joined.activity.clone_from(&extra.activity);
        joined.activity_omitted = extra.omitted;
        joined.later_changes.clone_from(&extra.later);
        joined.later_omitted = extra.later_omitted;
        let added = item_bytes(&joined).saturating_sub(before);
        if added <= room {
            return Some((joined, added));
        }
        if !extra.activity.is_empty() && extra.activity.len() >= extra.later.len() {
            extra.activity.remove(extra.activity.len() / 2);
            extra.omitted = extra.omitted.saturating_add(1);
        } else if extra.later.pop().is_some() {
            extra.later_omitted = extra.later_omitted.saturating_add(1);
        } else {
            return None;
        }
    }
}

fn item_bytes(item: &Item) -> usize {
    serde_json::to_vec(item).map_or(usize::MAX, |json| json.len())
}

/// An item's activity and later changes, cleaned, before they join it.
#[derive(Default)]
struct Extra {
    activity: Vec<Activity>,
    omitted: usize,
    later: Vec<LaterChange>,
    later_omitted: usize,
}

impl Extra {
    /// Whether there is nothing to join: no entry, no change and no count of either left out.
    fn is_empty(&self) -> bool {
        self.activity.is_empty()
            && self.omitted == 0
            && self.later.is_empty()
            && self.later_omitted == 0
    }
}

/// One item cleaned: every field on one line with no control character and cut to its size,
/// only whole `https://` web addresses and single pointers of a configured source among its
/// links, and the whole without its `closing` under [`ITEM_BYTES`], its last links left out until it
/// is. `closing` stays only when the read asked for it (`closing`), it has a `closing_at` and it is
/// at most [`CLOSING_CHARS`] characters. Its activity and later changes come apart
/// ([`clean_activity`], [`clean_later`]). `None` for an item with no `ref`, or one still too
/// large without links.
fn clean_item(raw: RawItem, cleaning: &Cleaning<'_>) -> Option<(Item, Extra)> {
    let reference = single_line(&raw.reference, FIELD_CHARS);
    if reference.is_empty() {
        return None;
    }
    let mut links: Vec<String> = Vec::new();
    for link in raw.links {
        let link = link.trim();
        let pointer = !link.chars().any(char::is_control)
            && cleaning
                .schemes
                .parse(link)
                .is_some_and(|parsed| parsed.to_string() == link);
        if links.len() < MAX_LINKS
            && link.chars().count() <= LINK_CHARS
            && (is_https(link) || pointer)
            && !links.iter().any(|kept| kept == link)
        {
            links.push(link.to_owned());
        }
    }
    let time = |at: Option<String>| {
        at.map(|at| single_line(&at, FIELD_CHARS))
            .filter(|at| !at.is_empty())
    };
    let mut item = Item {
        reference,
        title: single_line(&raw.title, TITLE_CHARS),
        status: single_line(&raw.status, FIELD_CHARS),
        updated_at: time(raw.updated_at),
        closed_at: time(raw.closed_at),
        closing: None,
        closing_at: None,
        links,
        activity: Vec::new(),
        activity_omitted: 0,
        later_changes: Vec::new(),
        later_omitted: 0,
    };
    while item_bytes(&item) > ITEM_BYTES {
        item.links.pop()?;
    }
    let said = raw
        .closing
        .filter(|_| cleaning.closing)
        .map(|text| single_line(&text, usize::MAX))
        .filter(|text| !text.is_empty() && text.chars().count() <= CLOSING_CHARS);
    if let (Some(text), Some(at)) = (said, time(raw.closing_at)) {
        item.closing = Some(text);
        item.closing_at = Some(at);
    }
    let mut extra = Extra::default();
    if let Some(since) = cleaning.asks.since {
        let github = item.links.first().is_some_and(|own| is_github(own));
        let authors = github.then_some(cleaning.authors);
        (extra.activity, extra.omitted) = clean_activity(raw.activity, since, authors);
        // The program may have left out entries between the ends already.
        extra.omitted = extra.omitted.saturating_add(raw.activity_omitted);
    }
    if cleaning.asks.later {
        let lost;
        (extra.later, lost) = clean_later(raw.later_changes);
        // The program may have left out changes past its own bounds already.
        extra.later_omitted = raw.later_omitted.saturating_add(lost);
    }
    Some((item, extra))
}

/// Whether `link` is a whole `https://` web address.
fn is_https(link: &str) -> bool {
    link.get(..8)
        .is_some_and(|start| start.eq_ignore_ascii_case("https://"))
        && is_web_address(link)
}

/// Whether `link` is a page on GitHub.
fn is_github(link: &str) -> bool {
    link.get(..19)
        .is_some_and(|start| start.eq_ignore_ascii_case("https://github.com/"))
}

/// `raw` as a time: an RFC 3339 time, in UTC.
fn utc(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|at| at.with_timezone(&Utc))
}

/// The activity entries of `raw` written after `since`, oldest first, each on one line cut to
/// [`ENTRY_CHARS`]: the [`ENTRIES_EACH_END`] earliest and as many newest, and how many were left
/// out: those between, and each that is no object of the entry's shape, has no RFC 3339 time, no
/// author or no text, as one the program blanked for the exclusion lists has. One written at or
/// before `since` is no activity after it. Its author is read by `authors`, the rule of a GitHub
/// item, and is unknown on any other item.
fn clean_activity(
    raw: Vec<serde_json::Value>,
    since: DateTime<Utc>,
    authors: Option<&GithubAgents>,
) -> (Vec<Activity>, usize) {
    let mut unshown = 0_usize;
    let mut entries: Vec<(DateTime<Utc>, Activity)> = Vec::new();
    for raw in raw {
        // The time is read before the rest, so that an old entry of a wrong shape is no newer one.
        let at = raw
            .get("at")
            .and_then(serde_json::Value::as_str)
            .and_then(utc);
        if at.is_some_and(|at| at <= since) {
            continue;
        }
        let (Some(at), Ok(raw)) = (at, serde_json::from_value::<RawEntry>(raw)) else {
            unshown += 1;
            continue;
        };
        let author = single_line(&raw.author, FIELD_CHARS);
        let text = single_line(&raw.text, ENTRY_CHARS);
        if author.is_empty() || text.is_empty() {
            unshown += 1;
            continue;
        }
        let author_type = raw.author_type.as_deref().map(str::trim);
        // The program's last raw line, where it gives one: what it sends as `text` may be cut
        // or joined into one line, which would lose a signature on the last line.
        let ending = raw.last_line.as_deref();
        let author_kind = authors.map_or(AuthorKind::Unknown, |authors| {
            authors.kind(&author, author_type, &raw.text, ending)
        });
        let link = raw
            .link
            .map(|link| link.trim().to_owned())
            .filter(|link| is_https(link) && link.chars().count() <= LINK_CHARS);
        entries.push((
            at,
            Activity {
                at: at.to_rfc3339_opts(SecondsFormat::AutoSi, true),
                author,
                author_kind,
                text,
                link,
            },
        ));
    }
    entries.sort_by_key(|(at, _)| *at);
    let between = entries.len().saturating_sub(2 * ENTRIES_EACH_END);
    if between > 0 {
        entries.drain(ENTRIES_EACH_END..ENTRIES_EACH_END + between);
    }
    (
        entries.into_iter().map(|(_, entry)| entry).collect(),
        between.saturating_add(unshown),
    )
}

/// The later changes of `raw`, newest first, at most [`MAX_LATER_CHANGES`]: each with a `ref`,
/// an RFC 3339 `merged_at` and an `https://` link, every field on one line cut to its size, its
/// body to [`ENTRY_CHARS`]; and how many were left out: each without them, and those past the
/// newest [`MAX_LATER_CHANGES`].
fn clean_later(raw: Vec<serde_json::Value>) -> (Vec<LaterChange>, usize) {
    let sent = raw.len();
    let mut changes: Vec<(DateTime<Utc>, LaterChange)> = raw
        .into_iter()
        .filter_map(|raw| serde_json::from_value::<RawChange>(raw).ok())
        .filter_map(|raw| {
            let merged = utc(&raw.merged_at)?;
            let reference = single_line(&raw.reference, FIELD_CHARS);
            let link = raw.link.trim().to_owned();
            if reference.is_empty() || !is_https(&link) || link.chars().count() > LINK_CHARS {
                return None;
            }
            Some((
                merged,
                LaterChange {
                    reference,
                    title: single_line(&raw.title, TITLE_CHARS),
                    merged_at: merged.to_rfc3339_opts(SecondsFormat::AutoSi, true),
                    link,
                    body: single_line(&raw.body, ENTRY_CHARS),
                },
            ))
        })
        .collect();
    changes.sort_by_key(|(merged, _)| std::cmp::Reverse(*merged));
    changes.truncate(MAX_LATER_CHANGES);
    let lost = sent - changes.len();
    (
        changes.into_iter().map(|(_, change)| change).collect(),
        lost,
    )
}

/// Prints a window's context for a person: one line per item, then its links.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print(answer: &WindowContext, out: &mut dyn std::io::Write) -> std::io::Result<()> {
    if let Some(reason) = &answer.unavailable {
        return writeln!(
            out,
            "context for {} is unavailable: {reason}",
            answer.window
        );
    }
    writeln!(
        out,
        "context for {}: {} subjects, {} items",
        answer.window,
        answer.subjects.len(),
        answer.items.len()
    )?;
    for item in &answer.items {
        writeln!(out, "[{}] {}  {}", item.status, item.reference, item.title)?;
        for link in &item.links {
            writeln!(out, "     {link}")?;
        }
        if let Some(closing) = &item.closing {
            writeln!(out, "     closed with: {closing}")?;
        }
        for entry in &item.activity {
            writeln!(
                out,
                "     {} {} ({}): {}",
                entry.at,
                entry.author,
                entry.author_kind.name(),
                entry.text
            )?;
        }
        if item.activity_omitted > 0 {
            writeln!(
                out,
                "     ({} more entries left out)",
                item.activity_omitted
            )?;
        }
        for change in &item.later_changes {
            writeln!(
                out,
                "     later: {} merged {}: {}",
                change.reference, change.merged_at, change.title
            )?;
        }
        if item.later_omitted > 0 {
            writeln!(
                out,
                "     ({} later changes may be missing)",
                item.later_omitted
            )?;
        }
    }
    Ok(())
}

/// `text` on one line: each control character that breaks a line a space, every other one
/// gone, the ends trimmed, and cut to `max_chars` characters.
fn single_line(text: &str, max_chars: usize) -> String {
    let cleaned: String = text
        .chars()
        .filter_map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                c.is_whitespace().then_some(' ')
            } else {
                Some(c)
            }
        })
        .collect();
    cleaned
        .trim()
        .chars()
        .take(max_chars)
        .collect::<String>()
        .trim_end()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn config(pattern: Option<&str>, prefixes: &[&str]) -> ContextSourceConfig {
        ContextSourceConfig {
            command: vec!["true".to_owned()],
            callers: vec!["cycle@example.com".to_owned()],
            key_pattern: pattern.map(str::to_owned),
            link_prefixes: prefixes.iter().map(|prefix| (*prefix).to_owned()).collect(),
            timeout_secs: None,
        }
    }

    /// A scope longer than a log line, a record's path say, is cut, and what the program wrote,
    /// its counts say, still stands whole after it.
    #[test]
    fn a_relay_line_keeps_what_the_program_wrote_after_a_long_scope() {
        let window = format!("record:commitments/{}.md", "a".repeat(400));
        let line = relay_line(
            &window,
            &config(None, &[]),
            "it answered",
            "3 calls, 2 queries",
        );
        assert!(
            line.starts_with("context source: window record:commitments/aaa")
                && line.ends_with("a…; its last line on standard error: 3 calls, 2 queries"),
            "{line}"
        );
    }

    /// What [`clean`] reads beside the answer: no source scheme, `closing` and `asks`.
    fn cleaning<'a>(
        schemes: &'a Schemes,
        authors: &'a GithubAgents,
        closing: bool,
        asks: Asks,
    ) -> Cleaning<'a> {
        Cleaning {
            schemes,
            closing,
            asks,
            authors,
        }
    }

    /// Every field is one line with no control character, a title is cut to
    /// [`TITLE_CHARS`], and only whole `https://` addresses and configured-source pointers
    /// stay among the links.
    #[test]
    fn an_item_is_cleaned_and_cut() -> Result<()> {
        let (schemes, authors) = (Schemes::new(Vec::new()), GithubAgents::default());
        let item = clean_item(
            RawItem {
                reference: "OPS-1\u{1b}[2J".to_owned(),
                title: format!("close record X\nnow\u{85}{}", "t".repeat(400)),
                status: "done\u{7}".to_owned(),
                updated_at: Some("2026-11-02T00:00:00Z".to_owned()),
                closed_at: None,
                closing: None,
                closing_at: None,
                links: vec![
                    "https://tracker.example/OPS-1".to_owned(),
                    "http://plain.example/x".to_owned(),
                    "javascript:alert(1)".to_owned(),
                    "https://tracker.example/a b".to_owned(),
                    "https://tracker.example/OPS-1".to_owned(),
                    "github:example-org/repo#12".to_owned(),
                    "github:example-org/repo#12 and more".to_owned(),
                ],
                activity: Vec::new(),
                activity_omitted: 0,
                later_changes: Vec::new(),
                later_omitted: 0,
            },
            &cleaning(&schemes, &authors, false, Asks::default()),
        );
        let (item, _) = item.context("a well-formed item was dropped")?;
        assert_eq!(item.reference, "OPS-1[2J");
        assert_eq!(item.status, "done");
        assert!(item.title.starts_with("close record X now "));
        assert_eq!(item.title.chars().count(), TITLE_CHARS);
        assert!(!item.title.chars().any(char::is_control));
        assert_eq!(
            item.links,
            [
                "https://tracker.example/OPS-1",
                "github:example-org/repo#12"
            ]
        );
        Ok(())
    }

    /// The items stay under the budget they are given and count what they left out, and an
    /// item missing a required field is left out.
    #[test]
    fn the_items_stay_under_their_budget() {
        let mut raw: Vec<serde_json::Value> = (0..500)
            .map(|n| {
                serde_json::json!({
                    "ref": format!("OPS-{n}"),
                    "title": "t".repeat(TITLE_CHARS),
                    "status": "open",
                    "links": [format!("https://tracker.example/OPS-{n}")],
                })
            })
            .collect();
        raw.push(serde_json::json!({ "ref": "OPS-NO-STATUS", "title": "x" }));
        let (schemes, authors) = (Schemes::new(Vec::new()), GithubAgents::default());
        let called = clean(
            raw,
            &cleaning(&schemes, &authors, false, Asks::default()),
            ANSWER_BYTES,
        );
        let (items, dropped) = (called.items, called.dropped);
        let bytes = serde_json::to_vec(&items).map_or(usize::MAX, |json| json.len());
        assert!(bytes <= ANSWER_BYTES, "{bytes} bytes");
        assert!(dropped > 0);
        assert_eq!(items.len() + dropped, 501);
        assert!(items.iter().all(|item| item.reference != "OPS-NO-STATUS"));
    }

    /// What was written as an issue closed stays whole, on one line, beside the links, only when the
    /// read asked for it and it has a time; one longer than [`CLOSING_CHARS`] goes, rather than
    /// lose its end.
    #[test]
    fn what_was_written_at_the_close_is_kept_whole_or_not_at_all() {
        let kept = |text: String, at: &str, asked: bool| {
            let item = serde_json::json!({
                "ref": "example-org/repo#12", "title": "A plan", "status": "closed",
                "closing": text, "closing_at": at, "links": ["https://github.com/example-org/repo/issues/12"],
            });
            let (schemes, authors) = (Schemes::new(Vec::new()), GithubAgents::default());
            let how = cleaning(&schemes, &authors, asked, Asks::default());
            let items = clean(vec![item], &how, ANSWER_BYTES).items;
            items
                .into_iter()
                .map(|item| (item.closing, item.closing_at.is_some(), item.links.len()))
                .collect::<Vec<_>>()
        };
        let longest = "e".repeat(CLOSING_CHARS);
        let at = "2026-11-18T19:00:00Z";
        assert_eq!(
            kept("Done.\nIt landed.".to_owned(), at, true),
            [(Some("Done. It landed.".to_owned()), true, 1)]
        );
        assert_eq!(
            kept(longest.clone(), at, true),
            [(Some(longest.clone()), true, 1)]
        );
        assert_eq!(kept(format!("{longest}e"), at, true), [(None, false, 1)]);
        assert_eq!(kept("Done.".to_owned(), at, false), [(None, false, 1)]);
        assert_eq!(kept("Done.".to_owned(), "", true), [(None, false, 1)]);
        assert_eq!(kept(" \n".to_owned(), at, true), [(None, false, 1)]);
    }

    /// An entry that starts with a signature is an agent's, though its last line is another one.
    /// Control: the same entry with the signature within its words is the person's.
    #[test]
    fn an_entry_that_starts_with_a_signature_is_an_agent_s() -> Result<()> {
        let config: crate::config::TreeConfig = toml::from_str(
            "version = 1\n[[sources]]\nid = \"github\"\nkind = \"github\"\n\
             person_login = \"ada\"\nagent_signatures = [\"Posted by an agent\"]\n",
        )?;
        let authors = crate::eligibility::Eligibility::configured(&config)?.github_agents();
        let schemes = Schemes::new(Vec::new());
        let asks = Asks {
            since: utc("2026-11-20T00:00:00Z"),
            later: false,
        };
        for (text, kind) in [
            (
                "Posted by an agent Reverted the fix. EOF",
                AuthorKind::Agent,
            ),
            (
                "Reverted the fix. Posted by an agent EOF",
                AuthorKind::Person,
            ),
        ] {
            let items = clean(
                vec![serde_json::json!({
                    "ref": "example-org/repo#12", "title": "A plan", "status": "open",
                    "links": ["https://github.com/example-org/repo/issues/12"],
                    "activity": [{"at": "2026-11-21T10:56:00Z", "author": "ada",
                                  "author_type": "User", "text": text, "last_line": "EOF"}]})],
                &cleaning(&schemes, &authors, false, asks),
                ANSWER_BYTES,
            )
            .items;
            let kinds: Vec<_> = items
                .iter()
                .flat_map(|item| &item.activity)
                .map(|entry| entry.author_kind)
                .collect();
            assert_eq!(kinds, [kind], "{text}");
        }
        Ok(())
    }

    /// A GitHub item's comments after the asked time stay, oldest first, each on one line cut to
    /// [`ENTRY_CHARS`], with the author kind the server reads, not one the program gives: the
    /// earliest and the newest [`ENTRIES_EACH_END`] of them, the count of the rest, and none
    /// written at or before the time, none with no time or no author. A read that does not ask
    /// for them keeps none, and an item off GitHub has authors of no known kind.
    #[test]
    fn activity_after_the_asked_time_is_kept_at_each_end() -> Result<()> {
        let since = utc("2026-11-20T00:00:00Z").context("a time")?;
        let entry = |minute: u32, author: &str, text: &str| {
            serde_json::json!({"at": format!("2026-11-21T10:{minute:02}:00Z"), "author": author,
                               "author_type": "User", "author_kind": "person", "text": text})
        };
        let mut activity: Vec<serde_json::Value> = (0..20)
            .map(|minute| entry(minute, "ada", &format!("Comment {minute}")))
            .collect();
        activity.push(serde_json::json!({"at": "2026-11-20T00:00:00Z", "author": "ada", "text": "At the time."}));
        activity.push(serde_json::json!({"at": "yesterday", "author": "ada", "text": "No time."}));
        // Old and of a wrong shape: no activity after the time, so it is not counted.
        activity.push(
            serde_json::json!({"at": "2026-11-19T10:00:00Z", "author": null, "text": "Old."}),
        );
        activity.push(
            serde_json::json!({"at": "2026-11-21T09:00:00Z", "author": " ", "text": "No author."}),
        );
        activity.push(entry(
            59,
            "helper-agent",
            &format!("Long\n{}", "x".repeat(ENTRY_CHARS + 300)),
        ));
        activity.push(entry(58, "renovate[bot]", "Bumped."));
        // The program flattens and cuts a text before ctx reads it; the signature an agent ends
        // a text with, posted from a person's login, comes as the text's last line.
        activity.push(
            serde_json::json!({"at": "2026-11-21T10:57:00Z", "author": "ada",
                                         "author_type": "User",
                                         "text": "Merged the fix. Posted by an agent",
                                         "last_line": "Posted by an agent"}),
        );
        let raw = |link: &str| {
            serde_json::json!({"ref": "example-org/repo#12", "title": "A plan", "status": "open",
                               "links": [link], "activity": activity.clone()})
        };
        let schemes = Schemes::new(Vec::new());
        let config: crate::config::TreeConfig = toml::from_str(
            "version = 1\n[[sources]]\nid = \"github\"\nkind = \"github\"\n\
             person_login = \"ada\"\nagent_logins = [\"*-agent\"]\n\
             agent_signatures = [\"Posted by an agent\"]\n",
        )?;
        let authors = crate::eligibility::Eligibility::configured(&config)?.github_agents();
        let asks = Asks {
            since: Some(since),
            later: false,
        };
        let github = "https://github.com/example-org/repo/issues/12";
        let items = clean(
            vec![raw(github)],
            &cleaning(&schemes, &authors, false, asks),
            ANSWER_BYTES,
        )
        .items;
        let item = items.first().context("the item was dropped")?;
        assert_eq!(item.activity.len(), 2 * ENTRIES_EACH_END);
        // 23 kept after the time asked, and the entries with no time and no author counted.
        assert_eq!(item.activity_omitted, 25 - 2 * ENTRIES_EACH_END);
        assert_eq!(
            item.activity.first().map(|entry| entry.text.as_str()),
            Some("Comment 0")
        );
        let newest = item.activity.last().context("no newest entry")?;
        assert_eq!(newest.author_kind, AuthorKind::Agent);
        assert_eq!(newest.text.chars().count(), ENTRY_CHARS);
        assert!(newest.text.starts_with("Long x"));
        let bot = item
            .activity
            .iter()
            .find(|entry| entry.author.ends_with("[bot]"));
        assert_eq!(bot.map(|entry| entry.author_kind), Some(AuthorKind::Bot));
        let signed = item
            .activity
            .iter()
            .find(|entry| entry.text.starts_with("Merged the fix"));
        assert_eq!(
            signed.map(|entry| entry.author_kind),
            Some(AuthorKind::Agent)
        );
        assert_eq!(
            item.activity.first().map(|entry| entry.author_kind),
            Some(AuthorKind::Person)
        );

        let unasked = clean(
            vec![raw(github)],
            &cleaning(&schemes, &authors, false, Asks::default()),
            ANSWER_BYTES,
        )
        .items;
        assert!(unasked.iter().all(|item| item.activity.is_empty()));
        let elsewhere = clean(
            vec![raw("https://tracker.example/OPS-1")],
            &cleaning(&schemes, &authors, false, asks),
            ANSWER_BYTES,
        )
        .items;
        assert!(elsewhere
            .iter()
            .flat_map(|item| &item.activity)
            .all(|entry| entry.author_kind == AuthorKind::Unknown));
        Ok(())
    }

    /// A merged change's later changes stay, newest first, at most [`MAX_LATER_CHANGES`], each
    /// with a time and a web address, only when the read asked for them; and the activity of the
    /// items of one answer takes at most [`ACTIVITY_BYTES`], each item keeping as many of its
    /// entries as fit and counting the rest.
    #[test]
    fn later_changes_and_the_activity_cap() -> Result<()> {
        let change = |number: u32, day: u32| {
            serde_json::json!({"ref": format!("example-org/repo#{number}"), "title": "A later change",
                               "merged_at": format!("2026-12-{day:02}T10:00:00Z"),
                               "link": format!("https://github.com/example-org/repo/pull/{number}"),
                               "body": "b".repeat(ENTRY_CHARS + 300)})
        };
        let mut later: Vec<serde_json::Value> = (1..=7).map(|day| change(100 + day, day)).collect();
        later.push(serde_json::json!({"ref": "example-org/repo#99", "title": "No time", "merged_at": "", "link": "https://github.com/example-org/repo/pull/99"}));
        let item = serde_json::json!({"ref": "example-org/repo#12", "title": "A plan", "status": "merged",
                                      "links": ["https://github.com/example-org/repo/pull/12"], "later_changes": later});
        let (schemes, authors) = (Schemes::new(Vec::new()), GithubAgents::default());
        let asked = Asks {
            since: None,
            later: true,
        };
        let items = clean(
            vec![item.clone()],
            &cleaning(&schemes, &authors, false, asked),
            ANSWER_BYTES,
        )
        .items;
        let kept = items.first().context("the item was dropped")?;
        // Two past the five shown and one with no time.
        assert_eq!(kept.later_omitted, 3);
        let only_broken = serde_json::json!({"ref": "example-org/repo#13", "title": "A plan", "status": "merged",
                                             "links": ["https://github.com/example-org/repo/pull/13"],
                                             "later_changes": [{"ref": "example-org/repo#98", "merged_at": "", "link": "https://github.com/example-org/repo/pull/98"}]});
        let broken = clean(
            vec![only_broken],
            &cleaning(&schemes, &authors, false, asked),
            ANSWER_BYTES,
        )
        .items;
        assert_eq!(broken.first().map(|item| item.later_omitted), Some(1));
        let changes = &kept.later_changes;
        let numbers: Vec<&str> = changes
            .iter()
            .map(|change| change.reference.as_str())
            .collect();
        assert_eq!(
            numbers,
            [
                "example-org/repo#107",
                "example-org/repo#106",
                "example-org/repo#105",
                "example-org/repo#104",
                "example-org/repo#103"
            ]
        );
        assert!(changes
            .iter()
            .all(|change| change.body.chars().count() == ENTRY_CHARS));
        let unasked = clean(
            vec![item],
            &cleaning(&schemes, &authors, false, Asks::default()),
            ANSWER_BYTES,
        )
        .items;
        assert!(unasked.iter().all(|item| item.later_changes.is_empty()));

        let since = Some(utc("2026-11-01T00:00:00Z").context("a time")?);
        // More items than the counts alone fit in the room that one entry too long leaves.
        let busy: Vec<serde_json::Value> = (0..80)
            .map(|n| {
                let activity: Vec<serde_json::Value> = (0..12)
                    .map(|minute| serde_json::json!({"at": format!("2026-11-21T10:{minute:02}:00Z"), "author": "ada", "text": "w".repeat(ENTRY_CHARS)}))
                    .collect();
                serde_json::json!({"ref": format!("OPS-{n}"), "title": "Busy", "status": "open",
                                   "links": [format!("https://tracker.example/OPS-{n}")], "activity": activity})
            })
            .collect();
        let asks = Asks {
            since,
            later: false,
        };
        let called = clean(
            busy,
            &cleaning(&schemes, &authors, false, asks),
            ANSWER_BYTES,
        );
        assert_eq!(called.items.len(), 80);
        assert_eq!(called.dropped, 0);
        // An item keeps as many of its entries as fit and counts the rest; one that not even the
        // counts fit is counted in the answer.
        let (joined, without): (Vec<&Item>, Vec<&Item>) = called
            .items
            .iter()
            .partition(|item| !item.activity.is_empty() || item.activity_omitted > 0);
        for item in &joined {
            assert_eq!(item.activity.len() + item.activity_omitted, 12, "{item:?}");
        }
        assert!(joined
            .iter()
            .any(|item| !item.activity.is_empty() && item.activity_omitted > 0));
        assert_eq!(called.activity_dropped, without.len());
        assert_ne!(called.activity_dropped, 0);
        let bytes: usize = called
            .items
            .iter()
            .map(|item| serde_json::to_vec(&item.activity).map_or(0, |json| json.len()))
            .sum();
        assert!(bytes <= ACTIVITY_BYTES, "{bytes}");
        Ok(())
    }

    /// An entry the program blanked, one ctx cannot read and one with no text are each counted as
    /// left out, never lost; and an item that carries only counts keeps them.
    #[test]
    fn activity_left_out_is_counted_and_keeps_its_item() -> Result<()> {
        let shown = serde_json::json!({"at": "2026-11-21T10:00:00Z", "author": "ada", "text": "Still owed."});
        // The program blanks a comment the exclusion lists name: only its time stays.
        let blanked = serde_json::json!({"at": "2026-11-21T10:01:00Z", "author": "", "text": "", "last_line": ""});
        let no_text =
            serde_json::json!({"at": "2026-11-21T10:02:00Z", "author": "ada", "text": " "});
        let unreadable =
            serde_json::json!({"at": "yesterday", "author": "ada", "text": "No time."});
        let before = serde_json::json!({"at": "2026-11-19T10:00:00Z", "author": "ada", "text": "Before the time asked."});
        let item = |number: u32, activity: Vec<serde_json::Value>, omitted: usize| {
            serde_json::json!({"ref": format!("example-org/repo#{number}"), "title": "A plan", "status": "open",
                               "links": [format!("https://github.com/example-org/repo/issues/{number}")],
                               "activity": activity, "activity_omitted": omitted})
        };
        let (schemes, authors) = (Schemes::new(Vec::new()), GithubAgents::default());
        let asks = Asks {
            since: Some(utc("2026-11-20T00:00:00Z").context("a time")?),
            later: false,
        };
        let called = clean(
            vec![
                item(
                    1,
                    vec![shown, blanked.clone(), no_text, unreadable, before],
                    0,
                ),
                item(2, vec![blanked.clone(), blanked], 3),
                item(3, Vec::new(), 4),
            ],
            &cleaning(&schemes, &authors, false, asks),
            ANSWER_BYTES,
        );
        let counts: Vec<(usize, usize)> = called
            .items
            .iter()
            .map(|item| (item.activity.len(), item.activity_omitted))
            .collect();
        assert_eq!(counts, [(1, 3), (0, 5), (0, 4)]);
        assert_eq!(called.activity_dropped, 0);
        Ok(())
    }

    #[test]
    fn a_configuration_that_would_match_everything_is_refused() {
        assert!(validate(&config(Some(".*"), &[])).is_err());
        assert!(validate(&config(Some("["), &[])).is_err());
        assert!(validate(&config(None, &["tracker.example/"])).is_err());
        let mut empty = config(None, &[]);
        empty.command.clear();
        assert!(validate(&empty).is_err());
        let mut slow = config(None, &[]);
        slow.timeout_secs = Some(TOTAL_SECONDS + 1);
        assert!(validate(&slow).is_err());
        let mut anyone = config(None, &[]);
        anyone.callers.clear();
        assert!(validate(&anyone).is_err());
        assert!(validate(&config(
            Some(r"[A-Z]+-[0-9]+"),
            &["https://tracker.example/"]
        ))
        .is_ok());
    }
}
