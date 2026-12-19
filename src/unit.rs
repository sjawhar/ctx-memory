//! A thread's unit: the one input the thread ingest builds for a thread (`ctx thread --unit`).
//!
//! It holds the thread's eligible messages, oldest first, each marked new or not; every record
//! that cites the thread; the records of other threads three fixed joins find ([`joins`]); the
//! text of what those records cite outside the thread; the metric series of the thread's channel
//! or repository; the context source's answer for the thread, when the caller may read it; and
//! the thread's ledger entry. The server answers it from its store and tree in one read, so the
//! thread ingest never searches.
//!
//! A message is new when it is in a window after the thread's ledger entry's `covered_through`,
//! or, for a thread with no entry, after the marker. In a named replay every message is new.
//!
//! The unit has a cap in estimated tokens, which the context answer counts inside. Over it, the
//! unit keeps the first message, the newest, the messages of the thread's newest window, every
//! new message (none is protected as new in a replay), every message a record cites, and then
//! the newest others while they fit, and counts what it leaves out. Records are never cut. A
//! replay that leaves out a message newer than the ledger entry covers no window from that
//! message's on.

pub mod joins;
pub mod meeting;

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::LazyLock;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use regex::Regex;
use serde::Serialize;

use crate::context::Context;
use crate::context_source::{self, Scope, WindowContext};
use crate::eligibility::Eligibility;
use crate::ledger;
use crate::output::printable;
use crate::pointer::Schemes;
use crate::protocol::sha256_hex;
use crate::store::{Store, Stored};
use crate::thread::{key_in_configured, Citing};
use crate::tree::{Doc, Tree};

/// The unit's cap, in estimated input tokens, unless the caller names another.
pub const MAX_TOKENS: usize = 150_000;

/// The most estimated tokens one cited excerpt takes.
pub const CITED_EXCERPT_TOKENS: usize = 1_000;

/// The most estimated tokens the cited excerpts of one unit take, besides those of messages
/// whose thread has no unit of its own, such as commits, which are always given.
pub const CITED_TOKENS: usize = 20_000;

/// Tenths of a byte a token is estimated at: 2.3 bytes a token, as the unit's JSON measured
/// against a model's own count.
const TOKEN_TENTHS_OF_BYTES: usize = 23;

/// The tokens a count of bytes is estimated at ([`TOKEN_TENTHS_OF_BYTES`]).
#[must_use]
pub const fn estimated_tokens(bytes: usize) -> usize {
    (bytes * 10).div_ceil(TOKEN_TENTHS_OF_BYTES)
}

/// A built pattern, or why it did not build.
pub(crate) fn pattern(
    built: &'static LazyLock<Result<Regex, regex::Error>>,
    what: &str,
) -> Result<&'static Regex> {
    built
        .as_ref()
        .map_err(Clone::clone)
        .with_context(|| format!("building {what}"))
}

/// What one unit read is asked for.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// A named replay: every message is new.
    pub replay: bool,
    /// The cap, in estimated tokens.
    pub max_tokens: usize,
}

/// What a unit may say of the thread's context source.
pub enum ContextAccess {
    /// Ask it here: a local run, whose user may run the context source's program anyway.
    Read,
    /// The server asked it for a caller `context_source.callers` names, before it took the tree
    /// for the unit, so the program ran without the tree; `None` when the tree has no context
    /// source.
    Given(Option<WindowContext>),
    /// The caller is not one `context_source.callers` names, so the unit carries no answer.
    Withheld,
}

impl ContextAccess {
    /// This access, leaving [`ContextAccess::Withheld`] behind. One run answers one command, so
    /// a second read of it says nothing of the context source: never the answer, and never a
    /// run of the program under the tree.
    #[must_use]
    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::Withheld)
    }

    /// The context source's answer for the thread `input` names, as this access allows, and
    /// whether it was withheld.
    fn answer(self, context: &Context, input: &str) -> Result<(Option<WindowContext>, bool)> {
        Ok(match self {
            Self::Read => (read_context(context, input)?, false),
            Self::Given(answer) => (answer, false),
            Self::Withheld => (None, true),
        })
    }
}

/// One thread's unit.
#[derive(Debug, Serialize)]
pub struct Unit {
    pub thread_key: String,
    /// The SHA-256 of the thread's eligible messages as the store holds them, each as its
    /// pointer, the window that last delivered it as a new message and the SHA-256 of its text,
    /// sorted.
    pub thread_version: String,
    /// The thread's stored messages the eligibility rule keeps.
    pub stored_messages: usize,
    pub replay: bool,
    /// The newest window the unit covers: what the thread's ledger entry names once the unit is
    /// worked. It is the newest window among the messages the unit holds, unless the cap left
    /// out a message newer than the ledger entry, in which case it stops before that message's
    /// window.
    pub covered_through: Option<String>,
    pub messages: Vec<Message>,
    /// How many of the thread's eligible messages the cap left out, and the times they span.
    pub omitted: usize,
    pub omitted_from: Option<DateTime<Utc>>,
    pub omitted_to: Option<DateTime<Utc>>,
    /// Every record that cites the thread.
    pub records: Vec<RecordView>,
    /// What the records and candidates cite outside the thread.
    pub cited: Vec<Cited>,
    /// How many cited messages the cited budget left out.
    pub cited_omitted: usize,
    /// The records of other threads the joins found, at most [`joins::MAX_CANDIDATES`].
    pub candidates: Vec<Candidate>,
    /// The metric series of the thread's channel or repository.
    pub series: Vec<Series>,
    /// The context source's answer for the thread: `null` when the tree has none, or when the
    /// caller is not one `context_source.callers` names.
    pub context: Option<WindowContext>,
    /// Whether the answer was left out because the caller may not read it.
    pub context_withheld: bool,
    /// The Gemini notes that matched no event, and why.
    pub zone_misses: Vec<joins::ZoneMiss>,
    /// The thread's ledger entry, if it has one.
    pub ledger: Option<ledger::Entry>,
}

/// One message of the thread.
#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub pointer: String,
    /// The window that last delivered this version of it as a new message.
    pub window: Option<String>,
    pub ts: DateTime<Utc>,
    pub stream: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author_id: Option<String>,
    /// `person`, `agent`, `bot` or `unknown`, as the eligibility rule tells.
    pub author_kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub text: String,
    pub new: bool,
    /// Whether a record of the unit cites it.
    pub cited: bool,
}

/// One quote of a record: the pointer it cites and its words.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Quote {
    pub pointer: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
}

/// A record as a unit gives it: its state and fields, the message that raised its item, and its
/// quotes; never its body, which restates the quotes.
#[derive(Clone, Debug, Serialize)]
pub struct RecordView {
    pub path: String,
    /// The SHA-256 `ctx record show` gives, which a write of it names as the text it read.
    pub sha256: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting_on: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub due: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revisit_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub question: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub what: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub statement: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub as_of: Option<String>,
    /// The message that raised the item: the record's `source`, or its earliest quote's.
    pub first_source: Option<Quote>,
    /// The record's quotes of this thread's messages.
    pub quotes: Vec<Quote>,
    /// The pointers of its other quotes.
    pub other_quotes: Vec<String>,
    /// A meeting record's decision and action rows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rows: Option<Vec<meeting::Row>>,
}

/// A record of another thread a join found, and how.
#[derive(Clone, Debug, Serialize)]
pub struct Candidate {
    #[serde(flatten)]
    pub record: RecordView,
    pub found_by: Vec<joins::FoundBy>,
}

/// The text of one message a record of the unit cites outside the thread.
#[derive(Clone, Debug, Serialize)]
pub struct Cited {
    pub pointer: String,
    pub cited_by: Vec<String>,
    pub ts: DateTime<Utc>,
    pub stream: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// At most [`CITED_EXCERPT_TOKENS`] of its text, around the quote that cites it.
    pub excerpt: String,
    /// Whether the eligibility rule keeps it. One it drops in a thread with no message it keeps,
    /// such as a commit, has no unit of its own, so its excerpt is always given.
    pub eligible: bool,
}

/// One metric series of the thread's channel or repository, at its newest value.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Series {
    pub name: String,
    pub as_of: String,
    pub value: Option<serde_json::Value>,
    pub unit: Option<String>,
}

/// What the store holds of one thread, as a stamp is checked against it.
#[derive(Debug)]
pub struct Held {
    stored: Vec<Stored>,
}

impl Held {
    /// The newest window of the thread's stored messages, `None` when no window delivered one.
    #[must_use]
    pub fn newest_window(&self) -> Option<&str> {
        newest_window(&self.stored)
    }

    /// The thread's version, as its unit names it. It hashes every eligible message, so it is
    /// read only where it is compared: a release.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree's eligibility rule cannot be built.
    pub fn version(&self, context: &Context) -> Result<String> {
        let eligibility = Eligibility::configured(&context.config)?;
        let eligible: Vec<&Stored> = self
            .stored
            .iter()
            .filter(|stored| eligibility.admits(&stored.record))
            .collect();
        Ok(thread_version(&eligible))
    }
}

/// What the store holds of the thread `key`, or `None` when it holds no message of it.
///
/// # Errors
///
/// Returns an error when the store cannot be read.
pub fn held(store: &Store, key: &str) -> Result<Option<Held>> {
    let stored = store.thread_stored(key)?;
    Ok((!stored.is_empty()).then_some(Held { stored }))
}

/// The newest window of `stored`, `None` when no window delivered any of them.
fn newest_window(stored: &[Stored]) -> Option<&str> {
    stored
        .iter()
        .filter_map(|stored| stored.window.as_deref())
        .max()
}

/// What a unit is built from, read once.
pub(crate) struct Sources<'a> {
    pub(crate) tree: &'a Tree,
    pub(crate) store: &'a Store,
    pub(crate) schemes: &'a Schemes,
    pub(crate) citing: &'a Citing,
    /// Each configured source's kind, by its id.
    pub(crate) kinds: BTreeMap<String, String>,
    /// Each configured source's pointer scheme, by its kind.
    pub(crate) schemes_of: BTreeMap<String, Vec<String>>,
    pub(crate) transcript_streams: Vec<String>,
    pub(crate) docs: BTreeMap<String, &'a Doc>,
}

impl<'a> Sources<'a> {
    fn of(
        context: &'a Context,
        store: &'a Store,
        schemes: &'a Schemes,
        citing: &'a Citing,
    ) -> Result<Self> {
        let mut kinds = BTreeMap::new();
        let mut schemes_of = BTreeMap::<String, Vec<String>>::new();
        for source in &context.config.sources {
            kinds.insert(source.id.clone(), source.kind.clone());
            schemes_of
                .entry(source.kind.clone())
                .or_default()
                .push(crate::source::scheme(source)?);
        }
        Ok(Self {
            tree: &context.tree,
            store,
            schemes,
            citing,
            kinds,
            schemes_of,
            transcript_streams: crate::extract_toml::transcript_streams(&context.tree.root)?,
            docs: context
                .tree
                .docs
                .iter()
                .map(|doc| (doc.rel.to_string_lossy().into_owned(), doc))
                .collect(),
        })
    }

    pub(crate) fn kind(&self, source: &str) -> Option<&str> {
        self.kinds.get(source).map(String::as_str)
    }

    /// The thread key of `pointer`: the one [`Citing`] found when a record cites it, read from
    /// the store otherwise.
    pub(crate) fn key_of(&self, pointer: &str) -> Result<String> {
        match self.citing.key_of(pointer) {
            Some(key) => Ok(key.to_owned()),
            None => key_in_configured(self.store, self.schemes, pointer),
        }
    }
}

/// Builds the unit of the thread `input` names: a thread key, or the pointer of any of its
/// messages. `access` says what it may say of the context source.
///
/// # Errors
///
/// Returns an error when the store holds no message of the thread, or the store, the tree's
/// configuration, `extract.toml`, the marker, the ledger or a local context source cannot be
/// read.
pub fn build(
    context: &Context,
    input: &str,
    options: Options,
    access: ContextAccess,
) -> Result<Unit> {
    let data = context.data()?;
    let store = Store::load(data, context.state()?)?;
    let schemes = crate::source::configured_schemes(&context.config.sources)?;
    let eligibility = Eligibility::configured(&context.config)?;
    let key = key_in_configured(&store, &schemes, input)?;
    let stored = store.thread_stored(&key)?;
    if stored.is_empty() {
        bail!("the store holds no message of thread {key}");
    }
    let citing = Citing::build(&context.tree, &schemes, &store)?;
    let sources = Sources::of(context, &store, &schemes, &citing)?;
    let eligible: Vec<&Stored> = stored
        .iter()
        .filter(|stored| eligibility.admits(&stored.record))
        .collect();
    let entry = ledger::read(data, &key)?;
    let (_, marker) = crate::marker::held(data)?;
    // New is after the entry, or with none the marker; only the entry floors what is covered.
    let floor = entry.as_ref().map(|entry| entry.covered_through.clone());
    let boundary = floor
        .clone()
        .or_else(|| marker.map(|window| window.as_str().to_owned()));
    let is_new = |stored: &Stored| {
        options.replay
            || stored
                .window
                .as_deref()
                .is_some_and(|window| after(window, boundary.as_deref()))
    };
    let (context_answer, context_withheld) = access.answer(context, input)?;

    let citing_paths: Vec<&str> = citing.records(&key).collect();
    let (records, cited_here) = citing_records(&sources, &key, &citing_paths)?;
    let messages: Vec<Message> = eligible
        .iter()
        .map(|stored| Message {
            pointer: stored.record.pointer.clone(),
            window: stored.window.clone(),
            ts: stored.record.ts,
            stream: stored.record.stream.clone(),
            author: stored.record.author.clone(),
            author_id: stored.record.author_id.clone(),
            author_kind: eligibility.verdict(&stored.record).author_kind.name(),
            title: stored.record.title.clone(),
            text: stored.record.text.clone(),
            new: is_new(stored),
            cited: cited_here.contains(&stored.record.pointer),
        })
        .collect();

    let new_messages: Vec<&Stored> = eligible
        .iter()
        .copied()
        .filter(|stored| is_new(stored))
        .collect();
    let citing_set: BTreeSet<&str> = citing_paths.iter().copied().collect();
    let joined = joins::find(&sources, &key, &new_messages, &citing_set)?;
    let mut candidates = Vec::new();
    for (path, found_by) in joined.candidates {
        if let Some(doc) = sources.docs.get(path.as_str()) {
            candidates.push(Candidate {
                record: view(&sources, doc, &key)?,
                found_by,
            });
        }
    }
    let (cited, cited_omitted) = cited_excerpts(
        &sources,
        &eligibility,
        &key,
        citing_paths.iter().copied().chain(
            candidates
                .iter()
                .map(|candidate| candidate.record.path.as_str()),
        ),
    )?;
    let unit = Unit {
        thread_key: key.clone(),
        thread_version: thread_version(&eligible),
        stored_messages: eligible.len(),
        replay: options.replay,
        covered_through: None,
        messages: Vec::new(),
        omitted: 0,
        omitted_from: None,
        omitted_to: None,
        records,
        cited,
        cited_omitted,
        candidates,
        series: series(&sources, &eligible)?,
        context: context_answer,
        context_withheld,
        zone_misses: joined.zone_misses,
        ledger: entry,
    };
    let bounds = Bounds {
        floor: floor.as_deref(),
        newest_stored: newest_window(&stored),
    };
    fit(unit, messages, options, bounds)
}

/// Whether `window` is after `boundary`: every window is after none.
fn after(window: &str, boundary: Option<&str>) -> bool {
    boundary.is_none_or(|boundary| window > boundary)
}

/// The context source's answer for the thread `input` names, read here, or `None` when the tree
/// has no context source.
fn read_context(context: &Context, input: &str) -> Result<Option<WindowContext>> {
    Ok(context_source::scope::prepare(
        context,
        Scope::Thread(input),
        context_source::Limits::default(),
    )?
    .map(context_source::read))
}

/// The views of the records at `paths`, which cite the thread `key`, and the pointers of the
/// thread's messages they cite.
fn citing_records(
    sources: &Sources<'_>,
    key: &str,
    paths: &[&str],
) -> Result<(Vec<RecordView>, BTreeSet<String>)> {
    let mut cited_here = BTreeSet::new();
    let mut records = Vec::new();
    for path in paths {
        let Some(doc) = sources.docs.get(*path) else {
            continue;
        };
        for pointer in sources.citing.pointers_of(path) {
            if sources.key_of(pointer)? == key {
                cited_here.insert(pointer.to_owned());
            }
        }
        records.push(view(sources, doc, key)?);
    }
    Ok((records, cited_here))
}

/// The longest a window id is written, which the unit reserves room for before it knows which
/// window it covers.
const WINDOW_ROOM: usize = 32;

/// What bounds the window a unit covers: the thread's own ledger entry's `covered_through`,
/// below which it never falls, and the newest window of the thread's stored messages, past
/// which it never goes.
#[derive(Clone, Copy)]
struct Bounds<'a> {
    floor: Option<&'a str>,
    newest_stored: Option<&'a str>,
}

/// `unit` with the `messages` its cap keeps, what it left out counted, and the window it covers
/// within `bounds`.
fn fit(
    mut unit: Unit,
    messages: Vec<Message>,
    options: Options,
    bounds: Bounds<'_>,
) -> Result<Unit> {
    // The fields set after the cut are counted at their widest, and the commas between the
    // messages beside them, so what the cap bounds stays under it.
    unit.covered_through = Some("0".repeat(WINDOW_ROOM));
    unit.omitted = usize::MAX;
    unit.omitted_from = Some(DateTime::<Utc>::MAX_UTC);
    unit.omitted_to = Some(DateTime::<Utc>::MAX_UTC);
    let fixed = estimated_tokens(serde_json::to_vec(&unit)?.len() + messages.len());
    let kept = within_cap(&messages, fixed, options)?;
    let mut omitted = Vec::new();
    for (message, keep) in messages.into_iter().zip(kept) {
        if keep {
            unit.messages.push(message);
        } else {
            omitted.push(message);
        }
    }
    unit.omitted = omitted.len();
    unit.omitted_from = omitted.iter().map(|message| message.ts).min();
    unit.omitted_to = omitted.iter().map(|message| message.ts).max();
    unit.covered_through = covered_through(&unit.messages, &omitted, bounds).map(str::to_owned);
    Ok(unit)
}

/// The window a unit that `kept` some messages and left out the `omitted` ones covers.
///
/// A new message left out was seen by no one, so the unit covers only the windows before the
/// earliest window of one: the newest it kept there. The first message is always kept; when it
/// is in that window or a later one, which is when the two share it, no kept window is earlier,
/// and the unit covers that window itself, so it is never `null` when it keeps a message. Only a
/// replay leaves a new message out. The result is then raised to the thread's own ledger entry,
/// which no reading of this unit can take back, and lowered to the thread's newest stored
/// window, past which the server refuses a stamp.
fn covered_through<'a>(
    kept: &'a [Message],
    omitted: &'a [Message],
    bounds: Bounds<'a>,
) -> Option<&'a str> {
    let first_unseen = omitted
        .iter()
        .filter(|message| message.new)
        .filter_map(|message| message.window.as_deref())
        .min();
    let kept_windows = kept.iter().filter_map(|message| message.window.as_deref());
    let reach = match first_unseen {
        None => kept_windows.max(),
        Some(unseen) => kept_windows
            .filter(|window| *window < unseen)
            .max()
            .or(Some(unseen)),
    };
    reach
        .max(bounds.floor)
        .map(|window| match bounds.newest_stored {
            Some(newest) if window > newest => newest,
            _ => window,
        })
}

/// Which messages the unit keeps under its cap, `fixed` the estimated tokens of everything but
/// the messages. Over the cap it keeps the first and the newest message, every new message
/// outside a replay, every cited one, then the newest others while they fit.
fn within_cap(messages: &[Message], fixed: usize, options: Options) -> Result<Vec<bool>> {
    let sizes = messages
        .iter()
        .map(|message| Ok(estimated_tokens(serde_json::to_vec(message)?.len())))
        .collect::<Result<Vec<usize>>>()?;
    if fixed + sizes.iter().sum::<usize>() <= options.max_tokens {
        return Ok(vec![true; messages.len()]);
    }
    let last = messages.len().saturating_sub(1);
    let mut kept: Vec<bool> = messages
        .iter()
        .enumerate()
        .map(|(index, message)| {
            index == 0 || index == last || message.cited || (message.new && !options.replay)
        })
        .collect();
    let mut used = fixed
        + sizes
            .iter()
            .zip(&kept)
            .filter(|(_, keep)| **keep)
            .map(|(size, _)| size)
            .sum::<usize>();
    for (keep, size) in kept.iter_mut().zip(&sizes).rev() {
        if *keep {
            continue;
        }
        if used + size > options.max_tokens {
            break;
        }
        *keep = true;
        used += size;
    }
    Ok(kept)
}

/// The SHA-256 of `eligible` as the store holds it: one line a message, its pointer, the window
/// that last delivered it as a new message and the SHA-256 of its text, the lines sorted.
fn thread_version(eligible: &[&Stored]) -> String {
    let mut lines: Vec<String> = eligible
        .iter()
        .map(|stored| {
            format!(
                "{}\t{}\t{}\n",
                stored.record.pointer,
                stored.window.as_deref().unwrap_or_default(),
                sha256_hex(stored.record.text.as_bytes())
            )
        })
        .collect();
    lines.sort();
    sha256_hex(lines.concat().as_bytes())
}

/// A frontmatter value as text: a string as it is, a number or a boolean written out.
fn text_of(value: &serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::String(text) => Some(text.clone()),
        serde_json::Value::Number(number) => Some(number.to_string()),
        serde_json::Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// Each quote a record carries: its single `quote` with its `source`, and each `quotes` entry
/// with its own; a `source` with no quote is a pointer alone.
fn quotes_of(doc: &Doc) -> Vec<Quote> {
    let mut quotes = Vec::new();
    if let Some(source) = doc.front.extra_str("source") {
        quotes.push(Quote {
            pointer: source.to_owned(),
            quote: doc.front.quote.clone(),
        });
    }
    for entry in &doc.front.quotes {
        if let Some(source) = &entry.source {
            quotes.push(Quote {
                pointer: source.clone(),
                quote: Some(entry.quote.clone()),
            });
        }
    }
    quotes
}

/// The record at `doc` as a unit gives it, against the thread `key`.
pub(crate) fn view(sources: &Sources<'_>, doc: &Doc, key: &str) -> Result<RecordView> {
    let front = &doc.front;
    let quotes = quotes_of(doc);
    // The record's `source` is the message that raised its item; with none, its earliest quote.
    let first_source = if front.extra_str("source").is_some() {
        quotes.first().cloned()
    } else {
        let mut earliest: Option<(DateTime<Utc>, &Quote)> = None;
        for quote in &quotes {
            let at = sources
                .store
                .authorship(&quote.pointer)?
                .map_or(DateTime::<Utc>::MAX_UTC, |stored| stored.ts);
            if earliest.is_none_or(|(time, _)| at < time) {
                earliest = Some((at, quote));
            }
        }
        earliest.map(|(_, quote)| quote.clone())
    };
    let mut here = Vec::new();
    let mut other = Vec::new();
    for quote in quotes {
        if sources.key_of(&quote.pointer)? == key {
            if !here.contains(&quote) {
                here.push(quote);
            }
        } else if !other.contains(&quote.pointer) {
            other.push(quote.pointer);
        }
    }
    let extra = |name: &str| front.extra.get(name);
    Ok(RecordView {
        path: doc.rel.to_string_lossy().into_owned(),
        sha256: sha256_hex(doc.raw.as_bytes()),
        kind: front.kind.clone(),
        status: front.status.clone(),
        title: front.title.clone(),
        owner: front.owner.clone(),
        waiting_on: front.waiting_on.clone(),
        due: front.due.map(|day| day.to_string()),
        revisit_by: front.revisit_by.map(|day| day.to_string()),
        date: front.date.map(|day| day.to_string()),
        question: front.question.clone(),
        what: front.what.clone(),
        statement: front.extra_str("statement").map(str::to_owned),
        name: front.name.clone(),
        value: extra("value").cloned(),
        unit: front.extra_str("unit").map(str::to_owned),
        as_of: extra("as_of").and_then(text_of),
        first_source,
        quotes: here,
        other_quotes: other,
        rows: front
            .is_meeting()
            .then(|| meeting::rows(doc, sources.tree))
            .transpose()?,
    })
}

/// The excerpts of what the records at `paths` cite outside the thread `key`: every message
/// whose thread holds no message the eligibility rule keeps, which has no unit of its own, then
/// the newest others within [`CITED_TOKENS`]. Answers them oldest first, and how many the budget
/// left out.
fn cited_excerpts<'p>(
    sources: &Sources<'_>,
    eligibility: &Eligibility,
    key: &str,
    paths: impl Iterator<Item = &'p str>,
) -> Result<(Vec<Cited>, usize)> {
    let mut by_pointer = BTreeMap::<String, (Vec<String>, Option<String>)>::new();
    for path in paths {
        let Some(doc) = sources.docs.get(path) else {
            continue;
        };
        let quotes = quotes_of(doc);
        for pointer in sources.citing.pointers_of(path) {
            if sources.key_of(pointer)? == key {
                continue;
            }
            let quote = quotes
                .iter()
                .find(|quote| quote.pointer == pointer)
                .and_then(|quote| quote.quote.clone());
            let entry = by_pointer.entry(pointer.to_owned()).or_default();
            if !entry.0.iter().any(|known| known == path) {
                entry.0.push(path.to_owned());
            }
            if entry.1.is_none() {
                entry.1 = quote;
            }
        }
    }
    // Whether each cited thread holds a message the eligibility rule keeps, read once a thread.
    let mut has_unit = BTreeMap::<String, bool>::new();
    let mut found = Vec::new();
    for (pointer, (cited_by, quote)) in by_pointer {
        let Some(stored) = sources.store.stored(&pointer)? else {
            continue;
        };
        let thread = sources.key_of(&pointer)?;
        let own_unit = if let Some(known) = has_unit.get(&thread) {
            *known
        } else {
            let kept = sources
                .store
                .thread_stored(&thread)?
                .iter()
                .any(|message| eligibility.admits(&message.record));
            has_unit.insert(thread, kept);
            kept
        };
        let record = stored.record;
        found.push((
            own_unit,
            Cited {
                excerpt: excerpt(&record.text, quote.as_deref()),
                eligible: eligibility.admits(&record),
                pointer,
                cited_by,
                ts: record.ts,
                stream: record.stream,
                author: record.author,
                title: record.title,
            },
        ));
    }
    found.sort_by_key(|(_, cited)| std::cmp::Reverse(cited.ts));
    // The budget takes the newest excerpts while they fit and stops at the first that does not,
    // as the cap on messages does, so no older excerpt is given in place of a newer one.
    let mut used = 0;
    let mut full = false;
    let mut omitted = 0;
    let mut kept = Vec::new();
    for (own_unit, cited) in found {
        if !own_unit {
            kept.push(cited);
            continue;
        }
        let size = estimated_tokens(serde_json::to_vec(&cited)?.len());
        if !full && used + size <= CITED_TOKENS {
            used += size;
            kept.push(cited);
        } else {
            full = true;
            omitted += 1;
        }
    }
    kept.sort_by_key(|cited| cited.ts);
    Ok((kept, omitted))
}

/// At most [`CITED_EXCERPT_TOKENS`] of `text`, centred on `quote` where the text holds it, and
/// from its start otherwise.
fn excerpt(text: &str, quote: Option<&str>) -> String {
    let limit = CITED_EXCERPT_TOKENS * TOKEN_TENTHS_OF_BYTES / 10;
    if text.len() <= limit {
        return text.to_owned();
    }
    let centre = quote
        .and_then(|quote| text.find(quote).map(|at| at + quote.len() / 2))
        .unwrap_or(0);
    let mut start = centre.saturating_sub(limit / 2).min(text.len() - limit);
    while !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + limit).min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text.get(start..end).unwrap_or_default().to_owned()
}

/// The channel or repository a message is in, for the joins and the metric series: a Slack
/// message's channel and a GitHub message's repository are its stream, a Gmail message's is its
/// thread. Other sources have none.
pub(crate) fn container(kind: Option<&str>, stream: &str, thread_key: &str) -> Option<String> {
    match kind {
        Some("slack" | "github") => Some(stream.to_owned()),
        Some("gmail") => Some(thread_key.to_owned()),
        _ => None,
    }
}

/// The metric series the current metric records of the thread's channel or repository hold,
/// each at its newest `as_of`.
fn series(sources: &Sources<'_>, eligible: &[&Stored]) -> Result<Vec<Series>> {
    let Some(here) = eligible.iter().find_map(|stored| {
        container(
            sources.kind(&stored.source),
            &stored.record.stream,
            &stored.record.thread_key(),
        )
    }) else {
        return Ok(Vec::new());
    };
    let mut newest = BTreeMap::<String, Series>::new();
    for doc in &sources.tree.docs {
        let front = &doc.front;
        if front.kind.as_deref() != Some("metric") || front.status.as_deref() != Some("current") {
            continue;
        }
        let (Some(name), Some(as_of)) = (
            front.name.clone(),
            front.extra.get("as_of").and_then(text_of),
        ) else {
            continue;
        };
        let mut in_here = false;
        for pointer in sources.citing.pointers_of(&doc.rel.to_string_lossy()) {
            if let Some(found) = sources.store.authorship(pointer)? {
                if container(
                    sources.kind(&found.source),
                    &found.stream,
                    &found.thread_key,
                )
                .as_deref()
                    == Some(here.as_str())
                {
                    in_here = true;
                    break;
                }
            }
        }
        if !in_here {
            continue;
        }
        if newest.get(&name).is_some_and(|known| known.as_of >= as_of) {
            continue;
        }
        newest.insert(
            name.clone(),
            Series {
                name,
                as_of,
                value: front.extra.get("value").cloned(),
                unit: front.extra_str("unit").map(str::to_owned),
            },
        );
    }
    Ok(newest.into_values().collect())
}

/// Prints a unit's summary, without source control characters.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print(unit: &Unit, out: &mut dyn Write) -> std::io::Result<()> {
    let new = unit.messages.iter().filter(|message| message.new).count();
    writeln!(
        out,
        "{}: {} messages ({new} new, {} omitted), {} records, {} candidates, version {}",
        printable(&unit.thread_key),
        unit.messages.len(),
        unit.omitted,
        unit.records.len(),
        unit.candidates.len(),
        unit.thread_version
    )?;
    for record in &unit.records {
        writeln!(out, "  {}", printable(&record.path))?;
    }
    for candidate in &unit.candidates {
        writeln!(out, "  candidate {}", printable(&candidate.record.path))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ContextAccess;

    /// The first take gives what the caller was granted, and every later one withholds.
    #[test]
    fn a_taken_context_access_leaves_withheld_behind() {
        let mut access = ContextAccess::Read;
        assert!(matches!(access.take(), ContextAccess::Read));
        assert!(matches!(access.take(), ContextAccess::Withheld));
        assert!(matches!(access, ContextAccess::Withheld));
    }
}
