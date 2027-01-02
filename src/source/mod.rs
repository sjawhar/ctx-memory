//! Source protocol types and validation shared by built-in and external sources.

mod calendar;
mod content_net;
mod drive;
mod external;
pub mod github;
pub mod gmail;
mod matrix;
pub mod slack;
mod warning;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::config::{default_scheme, SourceConfig};
use crate::pointer::Schemes;
use crate::record::Record;
use crate::tree::Tree;

pub use calendar::CalendarSource;
pub use drive::DriveSource;
pub use external::External;
pub use github::GithubSource;
pub use gmail::GmailSource;
pub use matrix::MatrixSource;
pub use slack::SlackSource;
pub use warning::{SourceWarning, Warning};

/// The version of the JSONL source protocol understood by this crate.
pub const PROTOCOL_VERSION: u32 = 1;

/// The longest pointer, or thread pointer, a source may name a record with.
pub const MAX_POINTER_BYTES: usize = 2048;

/// A request sent to a configured source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Fetch a bounded window of records.
    Fetch(FetchRequest),
    /// Resolve specific pointers that were absent from the local store.
    Resolve(ResolveRequest),
}

impl Request {
    /// Returns the configured source named by this request.
    #[must_use]
    pub fn source(&self) -> &SourceRef {
        match self {
            Self::Fetch(request) => &request.source,
            Self::Resolve(request) => &request.source,
        }
    }

    /// Returns the operation requested from the source.
    #[must_use]
    pub const fn op(&self) -> Op {
        match self {
            Self::Fetch(_) => Op::Fetch,
            Self::Resolve(_) => Op::Resolve,
        }
    }
}

/// Fetch operation input supplied to a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FetchRequest {
    pub protocol: u32,
    pub source: SourceRef,
    pub config: serde_json::Value,
    pub window_end: DateTime<Utc>,
    pub backfill_hours: u32,
    pub cursors: BTreeMap<String, String>,
    pub discovered: Vec<DiscoveredStream>,
    /// `<data_dir>/sources/<id>`: what the source keeps between fetches, shared by every
    /// machine that fetches this tree, so a fetch elsewhere still reaches it.
    pub state_dir: PathBuf,
    /// The deployment's exclusion patterns ([`crate::exclude`]). The fetch drops every record
    /// one names, so a source may skip reading them; a source that ignores this loses nothing
    /// but the requests. Omitted when there are none, so a source written before it existed
    /// reads the same request.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude: Vec<String>,
}

/// Live pointer resolution input supplied to a source.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    pub protocol: u32,
    pub source: SourceRef,
    pub config: serde_json::Value,
    pub pointers: Vec<String>,
    /// `<state_dir>/sources/<id>`: scratch space on this machine. A resolve is a read, and a
    /// read never writes the shared data directory.
    pub state_dir: PathBuf,
}

/// Identifies one configured source and its pointer scheme.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceRef {
    pub id: String,
    pub kind: String,
    pub scheme: String,
}

/// A stream discovered from a tree record's configured frontmatter field.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq, Ord, PartialOrd)]
#[serde(deny_unknown_fields)]
pub struct DiscoveredStream {
    pub stream: String,
    pub owner: String,
}

/// One message emitted by a source over the protocol stream.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Message {
    /// Declares a source's protocol version, scheme, capabilities, and attempted streams.
    Hello {
        protocol: u32,
        scheme: String,
        ops: Vec<Op>,
        verbatim: bool,
        #[serde(default)]
        streams: Vec<String>,
        /// Whether the source could list none of its streams this run, as when GitHub refuses
        /// every repository listing and no listing recorded an id: `streams` is then empty for
        /// want of an answer, not because the source has none. Absent means `streams` is the
        /// source's own list, so a source that always lists its streams leaves it out.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        unlisted: bool,
    },
    /// Delivers one normalized record.
    Record(Box<Record>),
    /// Reports a non-fatal source warning. A built-in source says beside its words what keeps
    /// them from the window ([`Warning`]); those fields are never on the wire, so an external
    /// source's warning is its words alone, which the fetch writes only to the job log.
    Warning {
        #[serde(default)]
        stream: Option<String>,
        message: String,
        /// [`Warning::about`].
        #[serde(skip)]
        about: Option<String>,
        /// [`Warning::excluded`].
        #[serde(skip)]
        excluded: bool,
        /// [`Warning::detail`].
        #[serde(skip)]
        detail: Option<String>,
    },
    /// Marks one fetch stream as complete or failed.
    StreamEnd {
        stream: String,
        status: StreamStatus,
        #[serde(default)]
        cursor: Option<String>,
        #[serde(default)]
        error: Option<String>,
        /// Whether a successful stream stopped before it read to the window end, as a stream
        /// whose request budget ran out does. Absent means it read to its end, so a source
        /// that never stops short leaves it out, and a stream that read to its end is written
        /// without it.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        stopped: bool,
        /// The pointers of the stream's records written more than a day before the time their
        /// item is read from ([`SourceOutcome::history`]). Only a built-in source names them, so
        /// they are never read from or written to a protocol line.
        #[serde(skip)]
        history: BTreeSet<String>,
    },
    /// Ends a planned stream that the source no longer covers, without moving its cursor.
    StreamRetired { stream: String },
}

/// A source operation advertised in its hello message.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    Fetch,
    Resolve,
}

/// The terminal state of a fetch stream.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum StreamStatus {
    Ok,
    Error,
}

/// Runs one source request and forwards its messages to `sink`.
pub trait Source {
    /// Emits `Hello` first, then messages. Returning an error fails every unfinished stream.
    ///
    /// # Errors
    ///
    /// Returns an error when source execution or the message sink fails.
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()>;
}

/// State owned by one fetch and borrowed by its GitHub source lane after seeding.
#[derive(Default)]
pub(crate) struct FetchRun {
    github: github::RunLimit,
    github_capture: Option<github::capture::Capture>,
}

impl FetchRun {
    pub(crate) fn with_github_capture(github_capture: Option<github::capture::Capture>) -> Self {
        Self {
            github_capture,
            ..Self::default()
        }
    }

    pub(crate) fn publish_github_capture(self) -> Result<()> {
        if let Some(capture) = self.github_capture {
            capture.publish()?;
        }
        Ok(())
    }

    pub(crate) fn owns(kind: &str) -> bool {
        kind == "github"
    }

    pub(crate) fn github_stopped(&self) -> bool {
        self.github.stopped()
    }

    pub(crate) fn open_requests(
        &mut self,
        config: &serde_json::Value,
        repository: &str,
    ) -> Result<github::OpenRequests> {
        github::open_requests_in_run(config, repository, &mut self.github)
    }

    pub(crate) fn run(
        &mut self,
        request: &Request,
        sink: &mut dyn FnMut(Message) -> Result<()>,
    ) -> Result<()> {
        github::run_with_limit(
            request,
            sink,
            &mut self.github,
            self.github_capture.as_mut(),
        )
    }
}

struct Builtin {
    open: fn() -> Box<dyn Source>,
    validate: fn(&serde_json::Value, &str) -> Result<()>,
    scheme: &'static str,
    ops: &'static [Op],
}

fn builtin(kind: &str) -> Option<Builtin> {
    Some(match kind {
        "calendar" => Builtin {
            open: || Box::new(CalendarSource::new()),
            validate: |value, _| calendar::validate_config(value),
            scheme: "gcal",
            ops: calendar::OPS,
        },
        "drive" => Builtin {
            open: || Box::new(DriveSource::new()),
            validate: |value, _| drive::validate_config(value),
            scheme: "drive",
            ops: drive::OPS,
        },
        "github" => Builtin {
            open: || Box::new(GithubSource::new()),
            validate: |value, _| github::parse_config(value).map(drop),
            scheme: "github",
            ops: github::OPS,
        },
        "gmail" => Builtin {
            open: || Box::new(GmailSource::new()),
            validate: |value, _| gmail::validate_config(value),
            scheme: "gmail",
            ops: gmail::OPS,
        },
        "matrix" => Builtin {
            open: || Box::new(MatrixSource::new()),
            validate: matrix::validate_config,
            scheme: matrix::SCHEME,
            ops: matrix::OPS,
        },
        "slack" => Builtin {
            open: || Box::new(SlackSource::new()),
            validate: |value, _| slack::validate_config(value),
            scheme: "slack",
            ops: slack::OPS,
        },
        _ => return None,
    })
}

pub(crate) fn builtin_scheme(kind: &str) -> Option<&'static str> {
    builtin(kind).map(|source| source.scheme)
}

/// Opens the source implementation configured by `spec`.
///
/// # Errors
///
/// Returns an error when an external executable is not available on `PATH`.
pub fn open(spec: &SourceConfig, scheme: &str) -> Result<Box<dyn Source>> {
    if let Some(source) = builtin(&spec.kind) {
        return Ok((source.open)());
    }
    let external = External::find(&spec.kind)
        .with_context(|| format!("opening source {} for scheme {scheme}", spec.id))?;
    Ok(Box::new(external.with_timeout_secs(spec.timeout_secs)))
}

/// The operations a built-in source declares in its hello, by kind: the same declaration its
/// fetch and its resolve send. `None` for any other kind, whose source declares its own.
#[must_use]
pub(crate) fn builtin_ops(kind: &str) -> Option<&'static [Op]> {
    builtin(kind).map(|source| source.ops)
}

/// What a built-in source of `kind` is taken to store when no hello has declared it, which
/// [`crate::resolve`] reads: Slack, Gmail, Drive, GitHub and Matrix keep the text their API
/// returned, and the Calendar source renders an event. A kind no built-in source has is not
/// one of these: what such a source keeps is known only from the verbatim declaration its
/// fetch writes, so this is no answer about it.
///
/// The five kinds are also the five schemes, so the same answer holds for a scheme with no
/// configured source.
#[must_use]
pub(crate) fn stores_verbatim(kind: &str) -> bool {
    matches!(kind, "slack" | "gmail" | "drive" | "github" | "matrix")
}

/// Resolves the pointer scheme assigned to a configured source.
///
/// # Errors
///
/// Returns an error if neither the source configuration nor its source kind supplies a scheme.
pub fn scheme(spec: &SourceConfig) -> Result<String> {
    spec.scheme
        .clone()
        .or_else(|| default_scheme(&spec.kind).map(str::to_owned))
        .ok_or_else(|| anyhow!("source {} has no pointer scheme", spec.id))
}

/// Builds the pointer parser registry for every configured source. A GitHub source's scheme
/// uses the GitHub grammar, whatever it is called.
///
/// # Errors
///
/// Returns an error when a configured source has no assigned scheme.
pub fn configured_schemes(sources: &[SourceConfig]) -> Result<Schemes> {
    let schemes = sources
        .iter()
        .filter(|source| source.kind != "github")
        .map(scheme)
        .collect::<Result<Vec<_>>>()?;
    Ok(Schemes::new(schemes).with_github_grammar(github_schemes(sources)?))
}

/// The pointer scheme of each configured GitHub source, whatever it is called: the schemes whose
/// pointers name a repository GitHub names in any case ([`crate::exclude::Exclusion`]).
///
/// # Errors
///
/// Returns an error when a GitHub source has no assigned scheme.
pub fn github_schemes(sources: &[SourceConfig]) -> Result<Vec<String>> {
    sources
        .iter()
        .filter(|source| source.kind == "github")
        .map(scheme)
        .collect()
}

/// Serializes source-specific settings for the wire request.
///
/// # Errors
///
/// Returns an error when the settings table cannot be represented as JSON.
pub fn config_json(spec: &SourceConfig) -> Result<serde_json::Value> {
    serde_json::to_value(&spec.settings)
        .with_context(|| format!("serializing {} source {} configuration", spec.kind, spec.id))
}

/// Checks settings with the built-in fetch parser, without opening the source. Only the
/// external source program knows the schema for its own settings.
pub(crate) fn validate_settings(spec: &SourceConfig) -> Result<()> {
    let Some(source) = builtin(&spec.kind) else {
        return Ok(());
    };
    let scheme = spec.scheme.as_deref().unwrap_or(source.scheme);
    (source.validate)(&config_json(spec)?, scheme).with_context(|| {
        format!(
            "invalid settings in ctx.toml for {} source {}",
            spec.kind, spec.id
        )
    })
}

/// Why a Matrix source's streams cannot be rewound ([`check_rewind_stream`]).
const MATRIX_REWIND_REFUSED: &str = "a Matrix room's timeline order and its message dates disagree when a bridge delivers messages late, so a rewind could not promise to lose nothing, and Matrix rooms are not rewound";

/// Checks that `stream` is a stream a source of `spec`'s kind can have and whose cursor a bare
/// RFC 3339 time can name, so that `[[ingest.rewind]]` may hand it one ([`crate::rewind`]): a
/// Gmail, Drive or Calendar stream, which lists from the time a cursor names ([`cursor_time`]), a
/// GitHub stream with the head it keeps, and a Slack channel as [`window_start`] reads every
/// cursor. This checks the stream's shape alone: whether the source's configuration reads it is
/// [`check_rewind_stream_read`]'s, which the fetch asks, so an edit that takes a stream out of a
/// source never stops the tree from loading.
///
/// # Errors
///
/// Returns an error when `stream` is not the shape of a stream of its kind; when the source is a
/// Matrix source, whose rooms are not rewound ([`MATRIX_REWIND_REFUSED`]); or when the source
/// is external: its cursors are its own, which `ctx` cannot read.
pub fn check_rewind_stream(spec: &SourceConfig, stream: &str) -> Result<()> {
    match spec.kind.as_str() {
        "drive" => drive::check_rewind_stream(stream),
        "gmail" => gmail::check_rewind_stream(stream),
        "calendar" => calendar::check_rewind_stream(stream),
        "slack" => slack::check_rewind_stream(&config_json(spec)?, stream),
        "github" => github::check_rewind_stream(stream),
        "matrix" => bail!("source {} is a Matrix source: {MATRIX_REWIND_REFUSED}", spec.id),
        kind => bail!(
            "source {} is of kind {kind}, an external source whose cursors are its own and which ctx cannot read, so none of its streams can be rewound",
            spec.id
        ),
    }
}

/// Checks that the configured source `spec` reads `stream`, where its configuration names the
/// streams it reads: a Drive source's `drive` stream, Meet folder and shared drives, and a
/// Calendar source's calendars. A source that finds its streams as it fetches passes. A Matrix
/// source is refused here too, as loading the tree refuses it, so a fetch never rewinds one.
///
/// # Errors
///
/// Returns an error, saying which streams it reads, when the configuration does not read it,
/// and the reason a Matrix source is not rewound.
pub fn check_rewind_stream_read(spec: &SourceConfig, stream: &str) -> Result<()> {
    match spec.kind.as_str() {
        "drive" => drive::check_rewind_stream_read(&config_json(spec)?, stream),
        "calendar" => calendar::check_rewind_stream_read(&config_json(spec)?, stream),
        "matrix" => bail!(
            "source {} is a Matrix source: {MATRIX_REWIND_REFUSED}",
            spec.id
        ),
        _ => Ok(()),
    }
}

/// The cursor a rewind ([`crate::rewind`]) hands a stream of a source of `kind`, whose stored
/// cursor is `stored`, so it reads from `from`.
///
/// A GitHub stream keeps the head it held and compares from it once its history since `from` is
/// read ([`github::rewind_cursor`]). Every other stream is handed the bare time: a Gmail, Drive or
/// Calendar stream lists by time through Google's MCP tools, which keep no token a rewind could
/// carry, and a Slack channel's cursor is a time.
#[must_use]
pub fn rewind_cursor(kind: &str, stored: Option<&str>, from: DateTime<Utc>) -> String {
    if kind == "github" {
        return github::rewind_cursor(stored, from);
    }
    from.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

/// The time a stored cursor says its stream is read through, when it names one: the time of a
/// [`SeenCursor`], where a sliced listing's slices reach, a bare time, or the time beside a token.
#[must_use]
pub fn cursor_time(cursor: &str) -> Option<DateTime<Utc>> {
    if let Some(seen) = SeenCursor::parse(cursor) {
        return Some(seen.through);
    }
    if let Some(through) = slice_through(cursor) {
        return Some(through);
    }
    match TokenCursor::parse(cursor) {
        TokenCursor::Time(time) => Some(time),
        TokenCursor::Token { stored_through, .. } => stored_through,
    }
}

/// The value of the environment variable `name`, or `None` when it is not set.
///
/// # Errors
///
/// Returns an error when it is set to a value that is not Unicode, so a setting that cannot be
/// read is never taken for one that is not set.
pub(crate) fn environment(name: &str) -> Result<Option<String>> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => {
            bail!("{name} is set to a value that is not Unicode")
        }
    }
}

/// The variables that set an exclusion setting of a built-in source, which only
/// `--content-net` lets a source apply.
pub const EXCLUSION_VARIABLES: [&str; 6] = [
    gmail::EXCLUDE_LIST_IDS_ENV,
    github::EXCLUDE_REPOSITORY_IDS_ENV,
    content_net::EXCLUDE_KEYS_ENV,
    content_net::EXCLUDE_TERMS_ENV,
    content_net::EXCLUDE_REPOSITORIES_ENV,
    content_net::EXCLUDE_EMAILS_ENV,
];

/// Turns the exclusion settings of the built-in sources on, as `--content-net` does. Until
/// then a source refuses each it is given, so a deployment that sets them runs only a ctx that
/// takes `--content-net`, which every ctx that applies them does.
pub fn enable_content_net() {
    content_net::enable();
}

/// Refuses each of [`EXCLUSION_VARIABLES`] that names anything, unless [`enable_content_net`]
/// turned the settings on: `fetch` and `serve` call it before they read anything.
///
/// # Errors
///
/// Returns an error naming the first such variable, or one that cannot be read.
pub fn refuse_exclusions_without_content_net() -> Result<()> {
    content_net::refuse_unless_enabled(&EXCLUSION_VARIABLES)
}

/// Returns every tree record whose `field` starts with a stream identifier.
#[must_use]
pub fn discover_streams(tree: &Tree, field: &str) -> Vec<DiscoveredStream> {
    tree.docs
        .iter()
        .filter_map(|document| {
            document
                .front
                .extra_str(field)
                .and_then(|value| value.split_whitespace().next())
                .filter(|stream| !stream.is_empty())
                .map(|stream| DiscoveredStream {
                    stream: stream.to_owned(),
                    owner: document.rel.to_string_lossy().into_owned(),
                })
        })
        .collect()
}

/// Returns the start of a time-based source window.
///
/// # Errors
///
/// Returns an error when a present cursor is not an RFC 3339 timestamp.
pub fn window_start(
    cursor: Option<&str>,
    window_end: DateTime<Utc>,
    backfill_hours: u32,
) -> Result<DateTime<Utc>> {
    match cursor {
        Some(cursor) => DateTime::parse_from_rfc3339(cursor)
            .map(|timestamp| timestamp.with_timezone(&Utc))
            .with_context(|| format!("parsing source cursor {cursor}")),
        None => Ok(window_end - Duration::hours(i64::from(backfill_hours))),
    }
}

/// The longest stretch of time one run lists for a stream that lists by time.
///
/// A stream whose position is far behind its window end — after an outage, or on a first fetch
/// with a long backfill — reads the gap a slice at a time, oldest first, and names the slice's
/// end as its cursor, so one run's requests stay bounded and every run moves the stream on.
/// Seven days bounds the listing pages and item reads one run asks of a stream that far behind,
/// while a stream a month behind still catches up in five runs.
pub const MAX_SLICE_DAYS: i64 = 7;

/// Where the slice a run lists from `start` ends: `MAX_SLICE_DAYS` after `start`, or the window
/// end when that comes first.
#[must_use]
pub fn slice_end(start: DateTime<Utc>, window_end: DateTime<Utc>) -> DateTime<Utc> {
    (start + Duration::days(MAX_SLICE_DAYS)).min(window_end)
}

/// How far past the moment a run reads an item its own date may lie and still be the time it
/// changed or arrived: room for this machine's clock to run behind the service's.
pub const CLOCK_SKEW_MARGIN: Duration = Duration::minutes(10);

/// The latest date an item read now can carry and still be a change that happened: the later of
/// the window end and now, plus [`CLOCK_SKEW_MARGIN`].
///
/// A service takes an item's date from what a client or a sender wrote — a file's modified time,
/// a message's arrival date, a chat message's send time on a bridged network — so it can lie in
/// the future. Such an item has not changed after the window; its date is wrong. A source that
/// held its cursor for it would hold every later change behind it until the clock passed the
/// date, so it stores the item in the current window instead. An item dated at or before this
/// bound and after the window end did change after the window, and waits for the next one. A
/// source takes the bound once, just after it reads the listing, page or history that names the
/// item.
#[must_use]
pub fn latest_believable(window_end: DateTime<Utc>) -> DateTime<Utc> {
    window_end.max(Utc::now()) + CLOCK_SKEW_MARGIN
}

/// What separates a token from the time beside it in a cursor.
const STORED_THROUGH: char = '@';

/// What a cursor names when a stream's position is a token its service issued.
///
/// A token — a Matrix event ID, or the Gmail history ID, Drive changes token or Calendar sync
/// token an earlier build wrote — says nothing about time, so a run whose token the service no
/// longer holds, or that no longer follows it, cannot tell what the stream already stored, and
/// listing the backfill window instead would step over everything older than it. Writing the time
/// beside the token, as `<token>@<rfc3339>`, lets that run list from what is stored.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TokenCursor<'a> {
    /// A token, with the time through which the stream is stored when the cursor carries one.
    Token {
        token: &'a str,
        stored_through: Option<DateTime<Utc>>,
    },
    /// A time, which a stream names when it holds no token to follow.
    Time(DateTime<Utc>),
}

impl<'a> TokenCursor<'a> {
    /// Reads a stored cursor. A cursor an earlier build wrote names no time.
    #[must_use]
    pub fn parse(cursor: &'a str) -> Self {
        if let Some((token, time)) = cursor.rsplit_once(STORED_THROUGH) {
            if let Some(stored_through) = timestamp(time) {
                return Self::Token {
                    token,
                    stored_through: Some(stored_through),
                };
            }
        }
        timestamp(cursor).map_or(
            Self::Token {
                token: cursor,
                stored_through: None,
            },
            Self::Time,
        )
    }
}

/// Writes the cursor of a stream that holds `token` and is stored through `stored_through`.
#[must_use]
pub fn token_cursor(token: &str, stored_through: DateTime<Utc>) -> String {
    format!(
        "{token}{STORED_THROUGH}{}",
        stored_through.to_rfc3339_opts(SecondsFormat::Secs, true)
    )
}

/// What separates the times a sliced listing covers from the token taken before its first slice.
const TAKEN_FIRST: char = '#';
/// What separates the time a catch-up began from the time its slices reach, as an ISO 8601
/// interval does.
const BEGAN: char = '/';

/// The time the slices of a stream that listed a long gap a slice at a time reach, as the Gmail
/// and Drive sources of earlier builds and their rewinds wrote its cursor, or `None` for any
/// other cursor.
///
/// Written `<rfc3339>#<token>`, the time the slices listed so far reach and the token taken
/// before the first slice, or `<began>/<rfc3339>#<token>` for a stream whose token could expire,
/// with the time its catch-up began. No source writes it now: a Gmail, Drive or Calendar stream
/// lists from the time it names ([`cursor_time`]).
fn slice_through(cursor: &str) -> Option<DateTime<Utc>> {
    let (times, token) = cursor.split_once(TAKEN_FIRST)?;
    if token.is_empty() {
        return None;
    }
    match times.split_once(BEGAN) {
        Some((began, through)) => {
            timestamp(began)?;
            timestamp(through)
        }
        None => timestamp(times),
    }
}

/// What separates the time a listing reaches from the items it saw last, in a [`SeenCursor`].
const SEEN: char = ';';
/// What separates one seen item from the next in a [`SeenCursor`].
const SEEN_ITEM: char = ',';

/// How long before the time a [`SeenCursor`] names a listing asks from. Google's search can name
/// an item some minutes after its own date, a message's arrival or a file's modified time, so a
/// listing that asked from that time alone could step over it; the cursor names the items the
/// listing saw in this overlap, and the next listing skips them, so none is read twice.
pub const OVERLAP: Duration = Duration::hours(1);

/// Where a stream that lists by time with an overlap stands: the time it is stored through, and
/// the items its last listing saw at or after that time less the overlap.
///
/// Google's MCP tools give no change feed and no history, so a Gmail or Drive stream finds what
/// is new by listing what changed after a time. A listing asks from a little before the time its
/// cursor names, since Google's search can name an item some minutes after its own date, and
/// skips the items the cursor names, which an earlier fetch read. Written
/// `<rfc3339>;<item>,<item>,…`, with nothing after the `;` when no item was seen; no build before
/// these sources wrote a `;` in a cursor, so every older form reads as before ([`cursor_time`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeenCursor<'a> {
    /// The time the stream is stored through.
    pub through: DateTime<Utc>,
    /// The items the last listing saw in its overlap.
    pub seen: BTreeSet<&'a str>,
}

impl<'a> SeenCursor<'a> {
    /// Reads a cursor written by [`seen_cursor`], or `None` for any other cursor.
    #[must_use]
    pub fn parse(cursor: &'a str) -> Option<Self> {
        let (time, seen) = cursor.split_once(SEEN)?;
        Some(Self {
            through: timestamp(time)?,
            seen: seen
                .split(SEEN_ITEM)
                .filter(|item| !item.is_empty())
                .collect(),
        })
    }

    /// Reads any stored cursor as a listing cursor: one written by [`seen_cursor`] as itself, and
    /// each older form that names a time ([`cursor_time`]) as that time with no item seen; `None`
    /// for a cursor that names no time, as a bare token an earlier build wrote does.
    #[must_use]
    pub fn read(cursor: &'a str) -> Option<Self> {
        Self::parse(cursor).or_else(|| {
            cursor_time(cursor).map(|through| Self {
                through,
                seen: BTreeSet::new(),
            })
        })
    }
}

/// Writes the cursor of a stream stored through `through` whose last listing saw `seen` in its
/// overlap. An item holds neither `;` nor `,`: a Gmail message id, or a Drive file id and its
/// modified time.
#[must_use]
pub fn seen_cursor<'s>(through: DateTime<Utc>, seen: impl IntoIterator<Item = &'s str>) -> String {
    let mut cursor = through.to_rfc3339_opts(SecondsFormat::Secs, true);
    cursor.push(SEEN);
    for (index, item) in seen.into_iter().enumerate() {
        if index > 0 {
            cursor.push(SEEN_ITEM);
        }
        cursor.push_str(item);
    }
    cursor
}

fn timestamp(value: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.with_timezone(&Utc))
}

/// Emits a fetch stream's warnings, then its records, then its terminal `StreamEnd`, for a
/// stream that reads to the window end whenever it succeeds.
///
/// On success the stream ends `Ok` at `cursor`; on failure it ends `Error` with the cause and
/// no cursor, so a failing stream does not advance its position.
///
/// # Errors
///
/// Returns an error when the sink cannot accept a message.
pub fn emit_stream<W: Into<Warning>>(
    stream: &str,
    collected: Result<(Vec<W>, Vec<Record>, String)>,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    emit_stream_with_stop(stream, collected, false, sink)
}

/// Emits a fetch stream as [`emit_stream`] does, and marks its successful end `stopped` when
/// the stream stopped before it read to the window end.
///
/// # Errors
///
/// Returns an error when the sink cannot accept a message.
pub fn emit_stream_with_stop<W: Into<Warning>>(
    stream: &str,
    collected: Result<(Vec<W>, Vec<Record>, String)>,
    stopped: bool,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    emit_stream_with_history(stream, collected, stopped, BTreeSet::new(), sink)
}

/// Emits a fetch stream as [`emit_stream_with_stop`] does, and names on its successful end the
/// pointers of its records written more than a day before the time their item is read from
/// (`history`).
///
/// # Errors
///
/// Returns an error when the sink cannot accept a message.
pub fn emit_stream_with_history<W: Into<Warning>>(
    stream: &str,
    collected: Result<(Vec<W>, Vec<Record>, String)>,
    stopped: bool,
    history: BTreeSet<String>,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    match collected {
        Ok((warnings, records, cursor)) => {
            for warning in warnings {
                sink(warning.into().into_message(Some(stream.to_owned())))?;
            }
            for record in records {
                sink(Message::Record(Box::new(record)))?;
            }
            sink(Message::StreamEnd {
                stream: stream.to_owned(),
                status: StreamStatus::Ok,
                cursor: Some(cursor),
                error: None,
                stopped,
                history,
            })
        }
        Err(error) => sink(Message::StreamEnd {
            stream: stream.to_owned(),
            status: StreamStatus::Error,
            cursor: None,
            error: Some(format!("{error:#}")),
            stopped: false,
            history: BTreeSet::new(),
        }),
    }
}

/// An accepted message kind.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Accepted {
    Hello,
    Record,
    Warning,
    StreamEnd,
}

/// A source's terminal result for one fetch stream.
#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct StreamResult {
    pub status: StreamStatus,
    pub cursor: Option<String>,
    pub error: Option<String>,
    /// Whether the stream ended `Ok` but stopped before it read to the window end.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
}

/// The validated records, stream results, and warnings from one source execution.
#[derive(Clone, Debug, Serialize)]
pub struct SourceOutcome {
    pub records: Vec<Record>,
    pub streams: BTreeMap<String, StreamResult>,
    pub warnings: Vec<SourceWarning>,
    pub verbatim: Option<bool>,
    pub error: Option<String>,
    /// Whether the source's hello said it could list none of its streams this run: the fetch
    /// keeps counting their lag ([`crate::lag`]). It fails nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unlisted: bool,
    /// Whether the source sent its hello. A run without one vouches for no stream list, whatever
    /// streams the session marked failed for it ([`crate::lag`]).
    #[serde(skip)]
    pub hello: bool,
    /// The pointers of the records a built-in source sent that were written more than a day
    /// before the time their item is read from ([`Message::StreamEnd`]'s `history`), which the
    /// fetch keeps only where a window delivered their message before, or as context beside a new
    /// message of the same item. Empty for every other source.
    #[serde(skip_serializing_if = "BTreeSet::is_empty")]
    pub history: BTreeSet<String>,
}

impl SourceOutcome {
    /// Returns whether the source process or any planned stream failed.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        self.error.is_some()
            || self
                .streams
                .values()
                .any(|result| result.status == StreamStatus::Error)
    }
}

/// Validates a source protocol stream against its request.
pub struct Session<'a> {
    request: &'a Request,
    schemes: &'a Schemes,
    seen_end: BTreeSet<String>,
    planned: BTreeSet<String>,
    hello: bool,
    verbatim: Option<bool>,
    unlisted: bool,
    records: Vec<Record>,
    streams: BTreeMap<String, StreamResult>,
    warnings: Vec<SourceWarning>,
    history: BTreeSet<String>,
}

impl<'a> Session<'a> {
    /// Starts validation for `request`.
    #[must_use]
    pub fn new(request: &'a Request, schemes: &'a Schemes) -> Self {
        Self {
            request,
            schemes,
            seen_end: BTreeSet::new(),
            planned: candidate_streams(request),
            hello: false,
            verbatim: None,
            unlisted: false,
            records: Vec::new(),
            streams: BTreeMap::new(),
            warnings: Vec::new(),
            history: BTreeSet::new(),
        }
    }

    /// Validates and retains one source message.
    ///
    /// # Errors
    ///
    /// Returns an error when the message violates the source protocol for this request.
    pub fn accept(&mut self, message: Message) -> Result<Accepted> {
        if !self.hello {
            return self.accept_hello(message);
        }
        match message {
            Message::Hello { .. } => bail!("source emitted hello more than once"),
            Message::Record(record) => self.accept_record(*record),
            Message::Warning {
                stream,
                message,
                about,
                excluded,
                detail,
            } => {
                self.warnings.push(SourceWarning {
                    stream,
                    message,
                    about,
                    excluded,
                    detail,
                });
                Ok(Accepted::Warning)
            }
            Message::StreamEnd {
                stream,
                status,
                cursor,
                error,
                stopped,
                history,
            } => {
                let accepted = self.accept_stream_end(
                    stream,
                    Some(StreamResult {
                        status,
                        cursor,
                        error,
                        stopped: stopped && status == StreamStatus::Ok,
                    }),
                )?;
                self.history.extend(history);
                Ok(accepted)
            }
            Message::StreamRetired { stream } => self.accept_stream_end(stream, None),
        }
    }

    /// Produces source results after a source returns or fails.
    #[must_use]
    pub fn finish(mut self, run: Result<()>) -> SourceOutcome {
        let run_error = run.err().map(|error| format!("{error:#}"));
        if !self.hello {
            let error = run_error.unwrap_or_else(|| "source did not emit hello".to_owned());
            self.mark_unfinished(&error);
            return SourceOutcome {
                records: Vec::new(),
                streams: self.streams,
                warnings: self.warnings,
                verbatim: None,
                error: Some(error),
                unlisted: false,
                hello: false,
                history: BTreeSet::new(),
            };
        }
        if let Some(error) = run_error.as_deref() {
            self.mark_unfinished(error);
        } else {
            self.mark_unfinished("source ended without a terminal message");
        }
        SourceOutcome {
            records: self.records,
            streams: self.streams,
            warnings: self.warnings,
            verbatim: self.verbatim,
            error: run_error,
            unlisted: self.unlisted,
            hello: true,
            history: self.history,
        }
    }

    fn accept_hello(&mut self, message: Message) -> Result<Accepted> {
        let Message::Hello {
            protocol,
            scheme,
            ops,
            verbatim,
            streams,
            unlisted,
        } = message
        else {
            bail!("source must emit hello before other messages");
        };
        if protocol != PROTOCOL_VERSION {
            bail!("source protocol version must be {PROTOCOL_VERSION}, got {protocol}");
        }
        if scheme != self.request.source().scheme {
            bail!(
                "source declared scheme {scheme}, expected {}",
                self.request.source().scheme
            );
        }
        if !ops.contains(&self.request.op()) {
            bail!("source does not support {:?}", self.request.op());
        }
        if matches!(self.request, Request::Fetch(_)) {
            self.planned = streams.into_iter().collect();
        }
        self.hello = true;
        self.verbatim = Some(verbatim);
        self.unlisted = unlisted;
        Ok(Accepted::Hello)
    }

    fn accept_record(&mut self, record: Record) -> Result<Accepted> {
        // A pointer is a message's identity: every answer quotes it whole, so it is bounded
        // here, where a source hands it over, rather than cut where an answer is sized.
        for pointer in std::iter::once(&record.pointer).chain(record.thread.as_ref()) {
            if pointer.len() > MAX_POINTER_BYTES {
                bail!(
                    "record pointer {}… is longer than {MAX_POINTER_BYTES} bytes",
                    pointer.chars().take(64).collect::<String>()
                );
            }
        }
        let pointer = self
            .schemes
            .parse(&record.pointer)
            .ok_or_else(|| anyhow!("record pointer {} is invalid", record.pointer))?;
        if pointer.scheme != self.request.source().scheme {
            bail!(
                "record pointer {} does not use source scheme {}",
                record.pointer,
                self.request.source().scheme
            );
        }
        if let Request::Fetch(request) = self.request {
            if !self.planned.contains(&record.stream) {
                bail!("record stream {} was not planned", record.stream);
            }
            if self.seen_end.contains(&record.stream) {
                self.streams.insert(
                    record.stream.clone(),
                    StreamResult {
                        status: StreamStatus::Error,
                        cursor: None,
                        error: Some("record emitted after a terminal message".to_owned()),
                        stopped: false,
                    },
                );
                bail!(
                    "record stream {} was emitted after a terminal message",
                    record.stream
                );
            }
            if !record.context && record.ts > request.window_end {
                bail!(
                    "record {} occurs after window end {}",
                    record.pointer,
                    request.window_end
                );
            }
        }
        self.records.push(record);
        Ok(Accepted::Record)
    }

    fn accept_stream_end(
        &mut self,
        stream: String,
        result: Option<StreamResult>,
    ) -> Result<Accepted> {
        if !matches!(self.request, Request::Fetch(_)) {
            bail!("resolve sources must not emit a fetch terminal message");
        }
        if !self.planned.contains(&stream) {
            bail!("terminal message for unplanned stream {stream}");
        }
        if self.seen_end.contains(&stream) {
            let error = format!("stream {stream} ended more than once");
            self.streams.insert(
                stream,
                StreamResult {
                    status: StreamStatus::Error,
                    cursor: None,
                    error: Some(error.clone()),
                    stopped: false,
                },
            );
            bail!("{error}");
        }
        if let Some(result) = result {
            if result.status == StreamStatus::Ok && result.cursor.is_none() {
                bail!("successful stream {stream} did not provide a cursor");
            }
            if result.status == StreamStatus::Error && result.cursor.is_some() {
                bail!("errored stream {stream} must not provide a cursor");
            }
            self.streams.insert(stream.clone(), result);
        } else if self.records.iter().any(|record| record.stream == stream) {
            bail!("retired stream {stream} emitted records");
        }
        self.seen_end.insert(stream);
        Ok(Accepted::StreamEnd)
    }

    fn mark_unfinished(&mut self, error: &str) {
        if !matches!(self.request, Request::Fetch(_)) {
            return;
        }
        for stream in self.planned.clone() {
            if !self.seen_end.contains(&stream) {
                self.streams.insert(
                    stream,
                    StreamResult {
                        status: StreamStatus::Error,
                        cursor: None,
                        error: Some(error.to_owned()),
                        stopped: false,
                    },
                );
            }
        }
    }
}

fn candidate_streams(request: &Request) -> BTreeSet<String> {
    let Request::Fetch(request) = request else {
        return BTreeSet::new();
    };
    let mut streams = request
        .config
        .get("streams")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(serde_json::Value::as_str)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>();
    streams.extend(
        request
            .discovered
            .iter()
            .map(|stream| stream.stream.clone()),
    );
    streams
}

#[cfg(test)]
mod tests;
