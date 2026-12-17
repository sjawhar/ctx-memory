//! Slack channel discovery, thread state and index, history reads, and resolve.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::ops::ControlFlow;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound as _, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::slack::{MethodCalls, SlackClient, SlackFailure, HISTORY_PAGE};
use crate::atomic::write_replace;
use crate::exclude::Exclusion;
use crate::record::Record;
use crate::source::content_net;
use crate::source::{
    slice_end, window_start, FetchRequest, Message, Op, ResolveRequest, StreamStatus, Warning,
    MAX_SLICE_DAYS, PROTOCOL_VERSION,
};

use super::auth::SlackAuth;
use super::content::{net_hit, visit_mentions};
use super::records::{
    apply_scheme, is_timestamp, message_timestamp, record_from_message, slack_timestamp, Mention,
};
use super::{PrivateChannels, SlackConfig, DEFAULT_THREAD_POLL_DAYS};

/// How far back from the cursor, or from the window end without one, the history is read so
/// that a message nobody had answered is shown again with the `latest_reply` its first reply
/// gave it, capped by `thread_poll_days`. This bounds the history read, not the delay between a
/// parent and its first reply: a message posted earlier is shown only when the history is read
/// back past it for a followed thread (`read_back`).
const FIRST_REPLY_HOURS: i64 = 48;
pub(super) const THREAD_INDEX_FILE: &str = "threads.json";
pub(super) const ARCHIVE_INDEX_FILE: &str = "archives.json";

/// One page of a channel's history, newest message first, as a [`SlackApi::history`] read
/// hands it over; the reader says whether to read the next.
pub(super) type HistoryPage<'p> = dyn FnMut(Vec<Value>) -> Result<ControlFlow<()>> + 'p;

pub(super) trait SlackApi {
    /// Reads `channel`'s messages from `latest` back to `oldest`, both inclusive, one page at a
    /// time, newest first as `conversations.history` pages them, until `page` breaks or the
    /// messages run out.
    fn history(
        &self,
        channel: &str,
        oldest: DateTime<Utc>,
        latest: DateTime<Utc>,
        page: &mut HistoryPage<'_>,
    ) -> Result<()>;
    fn thread_messages(&self, channel: &str, thread_ts: &str) -> Result<Vec<Value>>;
    fn channel_info(&self, channel: &str) -> Result<Value>;
    fn user_info(&self, user: &str) -> Result<Option<Value>>;
    /// Every conversation of `types` (`conversations.list`), archived ones included, used to
    /// discover membership.
    fn list_conversations(&self, types: &str) -> Result<Vec<Value>>;
}

impl SlackApi for SlackClient<'_> {
    fn history(
        &self,
        channel: &str,
        oldest: DateTime<Utc>,
        latest: DateTime<Utc>,
        page: &mut HistoryPage<'_>,
    ) -> Result<()> {
        Self::history(self, channel, oldest, latest, page)
    }

    fn thread_messages(&self, channel: &str, thread_ts: &str) -> Result<Vec<Value>> {
        Self::thread_messages(self, channel, thread_ts)
    }

    fn channel_info(&self, channel: &str) -> Result<Value> {
        Self::channel_info(self, channel)
    }

    fn user_info(&self, user: &str) -> Result<Option<Value>> {
        match self.call("users.info", &[("user", user.to_owned())]) {
            Ok(body) => body
                .get("user")
                .cloned()
                .map(Some)
                .ok_or_else(|| anyhow!("slack users.info {user}: missing 'user' in response")),
            Err(error) if is_absent_user(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn list_conversations(&self, types: &str) -> Result<Vec<Value>> {
        Self::list_conversations(self, types)
    }
}

fn slack_failure(error: &anyhow::Error) -> Option<&SlackFailure> {
    error.downcast_ref::<SlackFailure>().or_else(|| {
        error
            .downcast_ref::<LookupFailure>()
            .and_then(|failure| failure.slack.as_ref())
    })
}

fn is_absent_user(error: &anyhow::Error) -> bool {
    slack_failure(error).is_some_and(|failure| {
        failure.method == "users.info"
            && matches!(failure.code.as_str(), "user_not_found" | "users_not_found")
    })
}

fn is_missing_scope(error: &anyhow::Error) -> bool {
    slack_failure(error).is_some_and(|failure| {
        failure.method == "conversations.list" && failure.code == "missing_scope"
    })
}

fn is_absent_channel(error: &LookupFailure) -> bool {
    error.slack.as_ref().is_some_and(|failure| {
        failure.method == "conversations.info" && failure.code == "channel_not_found"
    })
}

/// Resolves the token, discovers the streams, and fetches them, then logs what that cost Slack
/// ([`log_calls`]), whether the fetch succeeded or not.
pub(super) fn run_fetch(
    request: &FetchRequest,
    config: &SlackConfig,
    api: Option<&str>,
    auth: &dyn SlackAuth,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let token = auth.access_token()?;
    let client = match api {
        Some(api) => SlackClient::with_api(&token, api),
        None => SlackClient::new(&token),
    };
    let fetched = fetch_pipeline(request, config, &client, sink);
    log_calls(
        &request.source.id,
        &client.calls(),
        fetched.as_ref().ok().copied(),
    );
    fetched.map(|_| ())
}

/// Logs to standard error, in one line, what a fetch of the source `source` cost Slack: for
/// each method it called, the requests it sent, retries included, and how many of them Slack
/// answered with a rate limit; then how many threads it read had a reply newer than the
/// `latest_reply` the history showed (`behind`), or `unknown` when the fetch failed.
fn log_calls(source: &str, calls: &BTreeMap<String, MethodCalls>, behind: Option<usize>) {
    let methods = calls
        .iter()
        .map(|(method, counted)| {
            format!("{method} {}, 429s {}", counted.sent, counted.rate_limited)
        })
        .collect::<Vec<_>>();
    let methods = if methods.is_empty() {
        "none".to_owned()
    } else {
        methods.join("; ")
    };
    let behind = behind.map_or_else(|| "unknown".to_owned(), |count| count.to_string());
    let line = format!(
        "ctx fetch: source {source}: calls {methods}; threads with a reply newer than latest_reply {behind}"
    );
    log(&line);
}

/// Writes one log line to standard error, as the fetch's other lines go.
fn log(line: &str) {
    eprintln!("{line}");
    #[cfg(test)]
    crate::source::content_net::tests::LOGGED
        .with(|logged| logged.borrow_mut().push(line.to_owned()));
}

/// Discovers the streams and fetches them; answers how many threads it read had a reply newer
/// than the `latest_reply` the history showed.
pub(super) fn fetch_pipeline<C: SlackApi + ?Sized>(
    request: &FetchRequest,
    config: &SlackConfig,
    client: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<usize> {
    let (archives, unreadable) = load_archive_index(&request.state_dir);
    if let Some(Unreadable::Unopened(unreadable) | Unreadable::Damaged(unreadable)) = unreadable {
        log(&format!(
            "ctx fetch: source {}: {unreadable}; each archived channel it does not hold is read again",
            request.source.id
        ));
    }
    let mut kept_archived = BTreeSet::new();
    let (mut streams, warnings) = discover_streams(client, config, &mut |channel| {
        let keep = archive_unread(&request.cursors, &archives, channel);
        if keep {
            kept_archived.insert(channel.to_owned());
        }
        keep
    })?;
    // A channel whose every pointer a pattern names is not planned, as a calendar or a room is:
    // its id would name it in the window, and the fetch would drop all it read there.
    let exclusion = Exclusion::new(&request.exclude)?;
    let covered =
        |channel: &str| exclusion.covers(&format!("{}:{channel}/", request.source.scheme));
    streams.retain(|channel| !covered(channel));
    kept_archived.retain(|channel| !covered(channel));
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch, Op::Resolve],
        verbatim: true,
        streams: streams.clone(),
        unlisted: false,
    })?;
    for warning in warnings {
        sink(rescheme(warning, &request.source.scheme).into_message(None))?;
    }
    fetch_with_api(request, config, &streams, &kept_archived, client, sink)
}

pub(super) fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch, Op::Resolve],
        verbatim: true,
        streams: Vec::new(),
        unlisted: false,
    })
}

/// A fetch and a resolve discover the same conversations, apart from archived channels, which
/// take no new messages. A resolve keeps every one, since what a fetch read there before is
/// still in scope; a fetch keeps one only while `keep_archived` says it can still hold messages
/// no fetch read ([`archive_unread`]). A configured channel that a fetch leaves out for that
/// reason gets a warning of its own. Each warning of a configured channel is about every
/// pointer of it, under the scheme `slack` ([`rescheme`]), so a channel the deployment
/// excludes by pattern is named in the job log alone.
pub(super) fn discover_streams<C: SlackApi + ?Sized>(
    api: &C,
    config: &SlackConfig,
    keep_archived: &mut dyn FnMut(&str) -> bool,
) -> Result<(Vec<String>, Vec<Warning>)> {
    let listing = match api.list_conversations(conversation_types(config)) {
        Ok(listing) => listing,
        Err(error) if is_missing_scope(&error) => bail!(
            "Slack refused conversations.list for lack of a scope; direct_messages needs im:read and mpim:read, and private_channels = \"member\" needs groups:read: update the app to the manifest ctx slack manifest prints and run ctx slack login: {error:#}"
        ),
        Err(error) => return Err(error).context("listing Slack conversations"),
    };
    let mut listed = BTreeMap::new();
    let mut archived = BTreeSet::new();
    let mut streams = BTreeSet::new();
    let mut warnings = Vec::new();
    for conversation in &listing {
        let Some(id) = conversation.get("id").and_then(Value::as_str) else {
            continue;
        };
        if is_direct(conversation)
            && conversation.get("user").and_then(Value::as_str) == Some("USLACKBOT")
        {
            continue;
        }
        if flag(conversation, "is_archived") && !keep_archived(id) {
            archived.insert(id);
            continue;
        }
        listed.insert(id, conversation);
        if discovered(conversation, config) {
            streams.insert(id.to_owned());
        }
    }
    for channel in &config.channels {
        let conversation = listed.get(channel.as_str());
        let direct =
            conversation.map_or_else(|| channel.starts_with('D'), |found| is_direct(found));
        if direct && !config.direct_messages {
            warnings.push(Warning::about(format!("slack:{channel}/"), format!(
                "configured Slack channel {channel:?} is a direct or group message, which ctx fetches only with direct_messages = true; skipping"
            )));
        } else if conversation.is_some() {
            streams.insert(channel.clone());
        } else if archived.contains(channel.as_str()) {
            warnings.push(Warning::about(
                format!("slack:{channel}/"),
                format!("configured Slack channel {channel:?} is archived; skipping"),
            ));
        } else {
            let hint = if config.direct_messages {
                ""
            } else {
                "; a group direct message needs direct_messages = true"
            };
            warnings.push(Warning::about(format!("slack:{channel}/"), format!(
                "configured Slack channel {channel:?} is not a conversation you are in that this source reads; skipping{hint}"
            )));
        }
    }
    Ok((streams.into_iter().collect(), warnings))
}

/// `warning`, about pointers under the source's own `scheme` rather than `slack`, as
/// [`apply_scheme`] moves a record's.
fn rescheme(mut warning: Warning, scheme: &str) -> Warning {
    warning.about = warning
        .about
        .map(|about| match about.strip_prefix("slack:") {
            Some(rest) => format!("{scheme}:{rest}"),
            None => about,
        });
    warning
}

/// Whether a fetch still reads the archived `channel`. It must have a cursor, so a fetch read
/// it before. Then it is read unless this source read it through its archive and its cursor
/// lies from the archive to where that read moved it. A cursor before the archive means that
/// read's window was not published; a cursor past where it moved means a fetch read the
/// channel after it, while it was live, so a later archive can follow messages no fetch read.
/// A cursor or a time that does not parse reads the channel again rather than lose them.
fn archive_unread(
    cursors: &BTreeMap<String, String>,
    archives: &ArchiveIndex,
    channel: &str,
) -> bool {
    let Some(cursor) = cursors.get(channel) else {
        return false;
    };
    let Some(entry) = archives.get(channel) else {
        return true;
    };
    match (
        archive_time(cursor),
        archive_time(&entry.archived_at),
        archive_time(&entry.read_through),
    ) {
        (Ok(cursor), Ok(archived_at), Ok(read_through)) => {
            cursor < archived_at || cursor > read_through
        }
        _ => true,
    }
}

fn discovered(conversation: &Value, config: &SlackConfig) -> bool {
    let member = flag(conversation, "is_member");
    if is_direct(conversation) {
        return config.direct_messages;
    }
    if flag(conversation, "is_private") {
        return member && config.private_channels == PrivateChannels::Member;
    }
    member
}

fn is_direct(conversation: &Value) -> bool {
    flag(conversation, "is_im") || flag(conversation, "is_mpim")
}

pub(super) fn conversation_types(config: &SlackConfig) -> &'static str {
    if config.direct_messages {
        "public_channel,private_channel,mpim,im"
    } else {
        "public_channel,private_channel"
    }
}

pub(super) fn flag(conversation: &Value, key: &str) -> bool {
    conversation
        .get(key)
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Whether `channel` is an id a fetch can read: `C` for a public or newer private channel, `G`
/// for an older private channel or a group message, and, with `direct_messages`, `D` for a
/// direct message. Only the conversation listing tells a private channel and a group message
/// apart (`discover_streams`).
pub(super) fn is_conversation_id(channel: &str, direct_messages: bool) -> bool {
    let mut bytes = channel.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    channel.len() >= 9
        && (matches!(first, b'C' | b'G') || (direct_messages && first == b'D'))
        && bytes.all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
}

/// The time both fetch horizons and thread-index retention count back from.
fn horizon_base(request: &FetchRequest, channel: &str) -> Result<DateTime<Utc>> {
    window_start(
        request.cursors.get(channel).map(String::as_str),
        request.window_end,
        0,
    )
}

/// Fetches `streams` and saves the thread index and the archive index; answers how many threads
/// it read had a reply newer than the `latest_reply` the history showed. `archived` holds the
/// streams discovery found archived.
pub(super) fn fetch_with_api<C: SlackApi + ?Sized>(
    request: &FetchRequest,
    config: &SlackConfig,
    streams: &[String],
    archived: &BTreeSet<String>,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<usize> {
    let mut thread_index = read_thread_index(&request.state_dir)?;
    let exclusion = Exclusion::new(&request.exclude)?;
    let mut names = Names::new(streams);
    let mut skipped_threads = 0_usize;
    let mut behind_latest_reply = 0_usize;
    // A stream that ends Ok moves its cursor past this window, and the threads found in it are
    // polled again only through the index. So no stream ends until the index is saved: a save
    // that fails fails the run, and `Session::finish` ends every stream as an error, its cursor
    // unmoved. The archive index is saved the same way.
    let mut ends = Vec::with_capacity(streams.len());
    // Each stream read through this window: the archive event its read found, and its end.
    let mut archive_reads = Vec::with_capacity(streams.len());

    for channel in streams {
        let result = read_stream(request, config, api, channel, &mut thread_index, &mut names);
        match result {
            Ok((read, span)) => {
                let ChannelRead {
                    records,
                    idle_threads,
                    behind,
                    archive_event,
                } = read;
                skipped_threads += idle_threads;
                behind_latest_reply += behind;
                archive_reads.push((channel.clone(), archive_event, span.end));
                let end = channel_cursor(span.end);
                if span.end < span.window_end {
                    sink(
                        Warning::new(format!(
                            "{channel} is stored through {}, more than {MAX_SLICE_DAYS} days before the window end; this fetch reads it through {end} and the next reads on from there",
                            span.start.to_rfc3339_opts(SecondsFormat::Secs, true)
                        ))
                        .into_message(Some(channel.clone())),
                    )?;
                }
                for record in records {
                    if let Some(hit) = net_hit(&config.net, &record, names.named()) {
                        content_net::withheld(&hit, &record.pointer);
                        continue;
                    }
                    names.sent(&record, &exclusion, &request.source.scheme);
                    sink(Message::Record(Box::new(record)))?;
                }
                ends.push(successful_channel_end(
                    channel,
                    end,
                    span.end < span.window_end,
                ));
            }
            Err(error) if unavailable_discovered_channel(&error, channel, config) => {
                let end = channel_cursor(request.window_end);
                sink(
                    Warning::new(format!(
                        "{channel}: channel_not_found; skipping discovered conversation"
                    ))
                    .into_message(Some(channel.clone())),
                )?;
                let not_found = ArchiveEvent {
                    at: request.window_end,
                    through: ReadThrough::NotFound,
                };
                archive_reads.push((channel.clone(), not_found, request.window_end));
                ends.push(successful_channel_end(channel, end, false));
            }
            Err(error) => {
                ends.push(Message::StreamEnd {
                    stream: channel.clone(),
                    status: StreamStatus::Error,
                    cursor: None,
                    error: Some(format!("{error:#}")),
                    stopped: false,
                });
            }
        }
    }

    if skipped_threads > 0 {
        sink(
            Warning::new(format!(
                "{skipped_threads} tracked thread(s) idle over {} days not polled",
                config.thread_poll_days
            ))
            .into_message(None),
        )?;
    }
    if let Some(warning) = names.warning() {
        sink(warning.into_message(None))?;
    }
    save_thread_index(request, config, &thread_index)?;
    record_archives(request, archived, archive_reads)?;
    for end in ends {
        sink(end)?;
    }
    Ok(behind_latest_reply)
}

/// Reads one stream from its cursor, or from the backfill start without one, through the end
/// of this run's slice.
fn read_stream<C: SlackApi + ?Sized>(
    request: &FetchRequest,
    config: &SlackConfig,
    api: &C,
    channel: &str,
    thread_index: &mut ThreadIndex,
    names: &mut Names<'_>,
) -> Result<(ChannelRead, Span)> {
    let base = horizon_base(request, channel)?;
    let has_cursor = request.cursors.contains_key(channel);
    let start = if has_cursor {
        base
    } else {
        window_start(None, request.window_end, request.backfill_hours)?
    };
    let span = Span {
        start,
        end: slice_end(start, request.window_end),
        window_end: request.window_end,
        base,
        has_cursor,
    };
    let read = fetch_channel(
        api,
        channel,
        span,
        config,
        &request.source.scheme,
        thread_index,
        names,
    )?;
    Ok((read, span))
}

/// Saves what each stream's read, through `end` with the archive `event` it stands for, tells
/// the archive index (`archived` holds the streams discovery found archived), and logs each
/// channel it records as read through a new archive.
///
/// Only a read through the window end counts: an earlier archive in a slice that ends before
/// it can be one the channel was unarchived from. Slack lists a channel as archived only after
/// its archive; were it archived between the window end and the listing, what was posted then
/// would not be read.
fn record_archives(
    request: &FetchRequest,
    archived: &BTreeSet<String>,
    reads: Vec<(String, ArchiveEvent, DateTime<Utc>)>,
) -> Result<()> {
    let reads = reads
        .into_iter()
        .map(|(channel, event, end)| {
            let read = if !archived.contains(&channel) {
                ArchiveRead::Live
            } else if end < request.window_end {
                ArchiveRead::Short
            } else {
                ArchiveRead::Through {
                    event,
                    read_through: end,
                }
            };
            (channel, read)
        })
        .collect();
    for (channel, event) in save_archive_index(&request.state_dir, reads)? {
        let through = match event.through {
            ReadThrough::Event => "its archive event".to_owned(),
            ReadThrough::WindowEnd { from } => format!(
                "the window end, as its history from {} shows no archive event that still holds",
                channel_cursor(from)
            ),
            ReadThrough::NotFound => {
                "the window end, as Slack answers channel_not_found for it".to_owned()
            }
        };
        log(&format!(
            "ctx fetch: source {}: Slack channel {channel} is archived, and this fetch read it through {through} ({}); later fetches leave it out",
            request.source.id,
            channel_cursor(event.at)
        ));
    }
    Ok(())
}

/// The cursor a channel read through `at` moves to: `at` to the microsecond a Slack timestamp
/// holds. In whole seconds, it would hand the next run again each message of the last fraction
/// of a second before `at`.
fn channel_cursor(at: DateTime<Utc>) -> String {
    at.trunc_subsecs(6)
        .to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

fn successful_channel_end(channel: &str, cursor: String, stopped: bool) -> Message {
    Message::StreamEnd {
        stream: channel.to_owned(),
        status: StreamStatus::Ok,
        cursor: Some(cursor),
        error: None,
        stopped,
    }
}

fn unavailable_discovered_channel(
    error: &anyhow::Error,
    channel: &str,
    config: &SlackConfig,
) -> bool {
    !config
        .channels
        .iter()
        .any(|configured| configured == channel)
        && slack_failure(error).is_some_and(|failure| {
            matches!(
                failure.method.as_str(),
                "conversations.info" | "conversations.history"
            ) && failure.code == "channel_not_found"
        })
}

/// The times one channel's fetch reads between.
#[derive(Clone, Copy)]
struct Span {
    /// The channel's cursor or backfill start: messages after it are emitted.
    start: DateTime<Utc>,
    /// The end of this run's slice: messages up to it are emitted, and the cursor moves to it.
    end: DateTime<Utc>,
    /// The window's end: the slice ends before it when the cursor is more than a slice behind,
    /// and a reply posted after it says nothing about `latest_reply`.
    window_end: DateTime<Utc>,
    /// The time both horizons count back from: the cursor, or the window end without one.
    base: DateTime<Utc>,
    /// Whether the channel has a cursor, which decides how far the read-back reads
    /// (`read_back`).
    has_cursor: bool,
}

impl Span {
    /// Where the first-reply read begins: `FIRST_REPLY_HOURS` back from the horizon base, but not
    /// before `horizon`, and no later than the cursor or backfill start.
    fn read_from(&self, horizon: DateTime<Utc>) -> DateTime<Utc> {
        self.start
            .min((self.base - Duration::hours(FIRST_REPLY_HOURS)).max(horizon))
    }
}

/// What one channel's fetch brought back.
struct ChannelRead {
    records: Vec<Record>,
    /// Tracked threads idle longer than `thread_poll_days`, which were not read.
    idle_threads: usize,
    /// Threads read whose newest reply was newer than the `latest_reply` the history showed.
    behind: usize,
    /// What the read stands for if the channel is archived: the newest archive event in the
    /// history it went through, the part before the cursor included, unless an unarchive event
    /// came after it; else the end of the read.
    archive_event: ArchiveEvent,
}

/// The time a channel was archived, as a fetch read it.
struct ArchiveEvent {
    at: DateTime<Utc>,
    through: ReadThrough,
}

impl ArchiveEvent {
    /// What a read through `end`, of the history from `from`, stands for, given its newest
    /// archive change.
    fn read(
        change: Option<(DateTime<Utc>, bool)>,
        end: DateTime<Utc>,
        from: DateTime<Utc>,
    ) -> Self {
        match change {
            Some((at, true)) => Self {
                at,
                through: ReadThrough::Event,
            },
            _ => Self {
                at: end,
                through: ReadThrough::WindowEnd { from },
            },
        }
    }
}

/// What a fetch read through to stop reading an archived channel.
#[derive(Clone, Copy)]
enum ReadThrough {
    /// The archive event in the channel's history.
    Event,
    /// The window end, for a channel whose history from `from` shows no archive event that an
    /// unarchive did not undo. An archive older than `from`, as a channel archived long ago
    /// has, is not in it.
    WindowEnd { from: DateTime<Utc> },
    /// The window end, for a channel Slack answers `channel_not_found` for.
    NotFound,
}

/// Keeps in `newest` the newest archive or unarchive event `message` is, the time with whether
/// it archived the channel. Slack writes `channel_archive` and `channel_unarchive` into the
/// channel's history, or `group_archive` and `group_unarchive` for a private channel it still
/// keeps as a group.
fn keep_newest_archive_change(
    newest: &mut Option<(DateTime<Utc>, bool)>,
    message: &Value,
) -> Result<()> {
    let archived = match message.get("subtype").and_then(Value::as_str) {
        Some("channel_archive" | "group_archive") => true,
        Some("channel_unarchive" | "group_unarchive") => false,
        _ => return Ok(()),
    };
    let at = slack_timestamp(message_timestamp(message)?)?;
    if newest.is_none_or(|(kept, _)| kept < at) {
        *newest = Some((at, archived));
    }
    Ok(())
}

/// What one stream's read tells the archive index.
enum ArchiveRead {
    /// The channel is not archived, so the index holds nothing for it.
    Live,
    /// The channel is archived, and the read ended before the window end.
    Short,
    /// The channel is archived, and the read went through `event` to the window end,
    /// `read_through`, where it moved the channel's cursor.
    Through {
        event: ArchiveEvent,
        read_through: DateTime<Utc>,
    },
}

fn fetch_channel<C: SlackApi + ?Sized>(
    api: &C,
    channel: &str,
    span: Span,
    config: &SlackConfig,
    scheme: &str,
    thread_index: &mut ThreadIndex,
    names: &mut Names<'_>,
) -> Result<ChannelRead> {
    let Span { start, end, .. } = span;
    let label = names.channel_label(api, channel)?;
    let horizon = span.base - Duration::days(i64::from(config.thread_poll_days));
    // A thread reply is not in the channel's history unless it was also sent to the channel,
    // and a message nobody had answered when it was read carries no `latest_reply` to track its
    // thread by. Reading the history back `FIRST_REPLY_HOURS` from the cursor, or from the
    // window end without one, shows each such message again with the `latest_reply` its first
    // reply gave it; a thread with replies is then followed through the index for
    // `thread_poll_days` after its last reply, counted from the same time, and the history is
    // read on back toward its parent (`read_back`) so that it shows that thread's
    // `latest_reply` too. Only messages inside the cursor's window are emitted.
    let read_from = span.read_from(horizon);
    let (followed, skipped_threads) = followed_threads(thread_index, channel, horizon)?;
    // Each thread parent the history shows, with its `latest_reply`.
    let mut shown = BTreeMap::new();
    let mut messages = Vec::new();
    let mut emitted = BTreeSet::new();
    let mut archive_change = None;
    api.history(channel, read_from, end, &mut |page| {
        for message in page {
            let timestamp = message_timestamp(&message)?;
            note_thread(&message, timestamp, &mut shown);
            keep_newest_archive_change(&mut archive_change, &message)?;
            if inside_window(&message, start, end)? && emitted.insert(timestamp.to_owned()) {
                messages.push(message);
            }
        }
        Ok(ControlFlow::Continue(()))
    })
    .with_context(|| format!("reading Slack history for {channel}"))?;
    read_back(api, channel, span, horizon, &followed, &mut shown)
        .with_context(|| format!("reading Slack history for {channel} back to its threads"))?;

    // A thread is read only when a reply since the cursor can be in it: the history shows its
    // `latest_reply` after the cursor, or does not show its parent at all. A reply at or before
    // the cursor is never emitted (`inside_window`), so a thread whose latest reply is no later
    // holds nothing this run would store. This trusts `latest_reply` to be current: one that
    // lagged a new reply would lose that reply, since the cursor moves past it. The cursor
    // decides, not the index: the index already holds a reply posted after the window end,
    // which the run that saw it left for this one.
    let mut reply_parents = BTreeSet::new();
    for (parent, latest) in &shown {
        update_thread_activity(thread_index, channel, parent, latest)?;
        let latest_at = slack_timestamp(latest)?;
        if latest_at > start && (latest_at >= horizon || followed.contains_key(parent)) {
            reply_parents.insert(parent.clone());
        }
    }
    reply_parents.extend(
        followed
            .keys()
            .filter(|parent| !shown.contains_key(*parent))
            .cloned(),
    );

    let mut replies = Vec::new();
    let mut contexts = Vec::new();
    let mut behind = 0_usize;
    for parent in reply_parents {
        let found = api
            .thread_messages(channel, &parent)
            .with_context(|| format!("reading Slack replies for {channel}/{parent}"))?;
        let mut parent_message = None;
        let mut emitted_reply = false;
        let mut newest = None;
        for reply in found {
            let timestamp = message_timestamp(&reply)?;
            if timestamp == parent {
                parent_message = Some(reply);
                continue;
            }
            // A reply posted after the window end can come while the run reads, after the
            // history was read; only a reply by then says anything about `latest_reply`.
            let posted = slack_timestamp(timestamp)?;
            if posted <= span.window_end {
                newest = newest.max(Some(posted));
            }
            update_thread_activity(thread_index, channel, &parent, timestamp)?;
            if inside_window(&reply, start, end)? && emitted.insert(timestamp.to_owned()) {
                emitted_reply = true;
                replies.push(reply);
            }
        }
        // The history's `latest_reply` decided which threads were read; a newer reply by the
        // window end here says it lagged, and a thread it kept unread would have lost such a
        // reply.
        if let (Some(newest), Some(shown)) = (newest, shown.get(&parent)) {
            if newest > slack_timestamp(shown)? {
                behind += 1;
            }
        }
        if emitted_reply && !emitted.contains(&parent) {
            contexts.push(parent_message.ok_or_else(|| {
                anyhow!("Slack thread {channel}/{parent} did not return its parent message")
            })?);
        }
    }

    names.learn(
        api,
        contexts.iter().chain(messages.iter()).chain(replies.iter()),
    )?;
    let mut records = Vec::with_capacity(contexts.len() + messages.len() + replies.len());
    for message in contexts {
        let mut record =
            record_from_message(&message, channel, &label, names.named(), &config.workspace)?;
        record.context = true;
        apply_scheme(&mut record, scheme);
        records.push(record);
    }
    for message in messages.into_iter().chain(replies) {
        let mut record =
            record_from_message(&message, channel, &label, names.named(), &config.workspace)?;
        apply_scheme(&mut record, scheme);
        records.push(record);
    }
    Ok(ChannelRead {
        records,
        idle_threads: skipped_threads,
        behind,
        archive_event: ArchiveEvent::read(archive_change, end, read_from),
    })
}

fn is_thread_parent(message: &Value) -> bool {
    let has_replies = message
        .get("reply_count")
        .and_then(Value::as_u64)
        .is_some_and(|count| count > 0)
        || message
            .get("latest_reply")
            .and_then(Value::as_str)
            .is_some();
    let timestamp = message.get("ts").and_then(Value::as_str);
    let thread = message.get("thread_ts").and_then(Value::as_str);
    has_replies && (thread.is_none() || thread == timestamp)
}

/// Notes the `latest_reply` of `message`, sent at `timestamp`, when it is a thread's parent.
/// Slack gives a thread's parent message `reply_count`, `reply_users` and `latest_reply`, the
/// timestamp of its newest reply
/// (<https://docs.slack.dev/messaging/retrieving-messages#pulling_threads>), and
/// `conversations.history` returns that parent message.
fn note_thread(message: &Value, timestamp: &str, shown: &mut BTreeMap<String, String>) {
    if !is_thread_parent(message) {
        return;
    }
    if let Some(latest) = message.get("latest_reply").and_then(Value::as_str) {
        shown.insert(timestamp.to_owned(), latest.to_owned());
    }
}

/// The threads of `channel` the index still follows, each by its parent's timestamp with the
/// time the parent was posted, and how many it follows no longer: those whose last reply is
/// older than `horizon`.
fn followed_threads(
    index: &ThreadIndex,
    channel: &str,
    horizon: DateTime<Utc>,
) -> Result<(BTreeMap<String, DateTime<Utc>>, usize)> {
    let mut followed = BTreeMap::new();
    let mut idle = 0_usize;
    for (parent, latest) in index.get(channel).into_iter().flatten() {
        let tracked = || format!("parsing tracked Slack thread {channel}/{parent}");
        if slack_timestamp(latest).with_context(tracked)? >= horizon {
            followed.insert(
                parent.clone(),
                slack_timestamp(parent).with_context(tracked)?,
            );
        } else {
            idle += 1;
        }
    }
    Ok((followed, idle))
}

/// Reads `channel`'s history on back from where the first-reply read began, toward the oldest
/// parent of a `followed` thread posted since `horizon`, so that `shown` gets that thread's
/// `latest_reply` and the thread itself need not be read. It never reads past that oldest
/// parent. A followed thread it does not reach, like one posted before `horizon`, is read.
///
/// A channel busy with other messages can need many pages to reach a few parents, so the read
/// is bounded by the threads it counts ([`CountedReach`]) for a channel with a cursor. Without
/// one, it stops once it has read as many pages as followed threads remain older than the
/// oldest message it reached.
fn read_back<C: SlackApi + ?Sized>(
    api: &C,
    channel: &str,
    span: Span,
    horizon: DateTime<Utc>,
    followed: &BTreeMap<String, DateTime<Utc>>,
    shown: &mut BTreeMap<String, String>,
) -> Result<()> {
    let read_from = span.read_from(horizon);
    let mut unreached: BTreeMap<&str, DateTime<Utc>> = followed
        .iter()
        .filter(|(parent, posted)| {
            (horizon..read_from).contains(*posted) && !shown.contains_key(parent.as_str())
        })
        .map(|(parent, posted)| (parent.as_str(), *posted))
        .collect();
    let Some(oldest) = unreached.values().min().copied() else {
        return Ok(());
    };
    // The first-reply read already read `read_from` itself.
    let latest = read_from - Duration::microseconds(1);
    if span.has_cursor {
        let mut reach = CountedReach::new(unreached.len());
        return api.history(channel, oldest, latest, &mut |page| {
            for message in &page {
                let timestamp = message_timestamp(message)?;
                note_thread(message, timestamp, shown);
                if unreached.remove(timestamp).is_some() {
                    reach.reach_counted();
                } else if let Some(latest_reply) = shown.get(timestamp) {
                    reach.examine(slack_timestamp(latest_reply)? >= horizon);
                } else {
                    reach.examine(false);
                }
                if !reach.examines_next() {
                    return Ok(ControlFlow::Break(()));
                }
            }
            Ok(ControlFlow::Continue(()))
        });
    }
    let mut pages = 0_usize;
    api.history(channel, oldest, latest, &mut |page| {
        let mut reached = latest;
        for message in &page {
            let timestamp = message_timestamp(message)?;
            reached = reached.min(slack_timestamp(timestamp)?);
            unreached.remove(timestamp);
            note_thread(message, timestamp, shown);
        }
        pages += 1;
        let beyond = unreached
            .values()
            .filter(|posted| **posted < reached)
            .count();
        Ok(if pages < beyond {
            ControlFlow::Continue(())
        } else {
            ControlFlow::Break(())
        })
    })
}

/// How far a cursor's read-back reads, counted in the messages it examines, newest first: row 1
/// is the first message below where the first-reply read began.
///
/// It counts each followed thread whose parent the first-reply read did not show, and each
/// parent it examines whose `latest_reply` is within the thread horizon. With N counted threads
/// whose parents lie at rows `P₁ ≥ P₂ ≥ …`, a parent not reached yet being below every
/// examined row, it examines row y when `y ≤ 999`, or when `k = ⌈y / 999⌉ ≤ N` and
/// `P_k ≥ y − 998`: as far as the page-counted read-back over those threads, which reads on
/// while more of them lie beyond the page it reached than it has read pages, can reach under
/// any page sizes Slack returns. It examines at most 999 rows per counted thread.
struct CountedReach {
    /// Counted threads whose parents the read has not reached.
    unreached: usize,
    /// The rows of the counted parents it has reached, in the order it reached them, which is
    /// shallowest first.
    reached: Vec<usize>,
    /// The last row examined.
    row: usize,
}

impl CountedReach {
    fn new(unreached: usize) -> Self {
        Self {
            unreached,
            reached: Vec::new(),
            row: 0,
        }
    }

    /// Examines the next row, which holds a counted parent not reached before.
    fn reach_counted(&mut self) {
        self.row += 1;
        self.unreached -= 1;
        self.reached.push(self.row);
    }

    /// Examines the next row, which holds no counted parent; `counts` says whether it holds a
    /// parent the read counts from now on.
    fn examine(&mut self, counts: bool) {
        self.row += 1;
        if counts {
            self.reached.push(self.row);
        }
    }

    /// Whether the read examines the row after the last one it examined.
    fn examines_next(&self) -> bool {
        let next = self.row + 1;
        if next <= HISTORY_PAGE {
            return true;
        }
        let k = next.div_ceil(HISTORY_PAGE);
        if k > self.unreached + self.reached.len() {
            return false;
        }
        // A parent not reached yet is deeper than `next`, so the k deepest include it first.
        k <= self.unreached
            || self
                .reached
                .get(self.reached.len() + self.unreached - k)
                .is_some_and(|row| row + (HISTORY_PAGE - 1) >= next)
    }
}

pub(super) fn resolve_with_api<C: SlackApi + ?Sized>(
    request: &ResolveRequest,
    config: &SlackConfig,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    // A pointer that names no channel is refused before any call to Slack.
    let pointers = request
        .pointers
        .iter()
        .map(|pointer| parse_pointer(pointer, &request.source.scheme, config.direct_messages))
        .collect::<Result<Vec<_>>>()?;
    // A resolve is reachable from any caller the server admits, so it reads only what a fetch
    // reads: the fetch's own discovery decides, before any message is read, rather than the
    // token's wider scopes.
    let (readable, _warnings) = discover_streams(api, config, &mut |_| true)?;
    let mut names = Names::new(&readable);
    let mut found: Vec<(String, String, Value)> = Vec::new();
    for (channel, timestamp) in pointers {
        if !readable.iter().any(|stream| stream == channel) {
            bail!(
                "Slack conversation {channel} is not one this source fetches: ctx reads the public channels you are in, the private channels `channels` lists or, with private_channels = \"member\", every private channel you are in, and a direct or group message only with direct_messages = true"
            );
        }
        let messages = resolve_messages(api, channel, timestamp)?;
        if messages.is_empty() {
            continue;
        }
        let label = names.channel_label(api, channel)?;
        for message in messages {
            found.push((channel.to_owned(), label.clone(), message));
        }
    }
    names.learn(api, found.iter().map(|(_, _, message)| message))?;
    for (channel, label, message) in found {
        let mut record =
            record_from_message(&message, &channel, &label, names.named(), &config.workspace)?;
        apply_scheme(&mut record, &request.source.scheme);
        if let Some(hit) = net_hit(&config.net, &record, names.named()) {
            content_net::withheld(&hit, &record.pointer);
            continue;
        }
        // A resolve request carries no patterns: its records are the ones a caller named.
        names.sent(&record, &Exclusion::default(), &request.source.scheme);
        sink(Message::Record(Box::new(record)))?;
    }
    if let Some(warning) = names.warning() {
        sink(warning.into_message(None))?;
    }
    Ok(())
}

fn parse_pointer<'a>(
    pointer: &'a str,
    scheme: &str,
    direct_messages: bool,
) -> Result<(&'a str, &'a str)> {
    let (channel, timestamp) = pointer
        .strip_prefix(scheme)
        .and_then(|rest| rest.strip_prefix(':'))
        .and_then(|locator| locator.split_once('/'))
        .filter(|(_, timestamp)| is_timestamp(timestamp))
        .ok_or_else(|| anyhow!("{pointer} is not a Slack message pointer"))?;
    if !is_conversation_id(channel, direct_messages) {
        bail!(
            "{pointer} does not name a conversation this source fetches: ctx reads a direct or group message only with direct_messages = true"
        );
    }
    Ok((channel, timestamp))
}

fn resolve_messages<C: SlackApi + ?Sized>(
    api: &C,
    channel: &str,
    timestamp: &str,
) -> Result<Vec<Value>> {
    let mut messages = api.thread_messages(channel, timestamp).unwrap_or_default();
    if !messages
        .iter()
        .any(|message| message.get("ts").and_then(Value::as_str) == Some(timestamp))
    {
        let timestamp_at = slack_timestamp(timestamp)?;
        api.history(channel, timestamp_at, timestamp_at, &mut |page| {
            messages.extend(page);
            Ok(ControlFlow::Continue(()))
        })
        .with_context(|| format!("reading Slack message {channel}/{timestamp}"))?;
    }
    if !messages
        .iter()
        .any(|message| message.get("ts").and_then(Value::as_str) == Some(timestamp))
    {
        return Ok(Vec::new());
    }
    let mut seen = BTreeSet::new();
    Ok(messages
        .into_iter()
        .filter(|message| {
            message
                .get("ts")
                .and_then(Value::as_str)
                .is_some_and(|value| seen.insert(value.to_owned()))
        })
        .collect())
}

#[derive(Clone, Debug)]
struct LookupFailure {
    diagnostic: String,
    slack: Option<SlackFailure>,
}

impl From<anyhow::Error> for LookupFailure {
    fn from(error: anyhow::Error) -> Self {
        Self {
            slack: slack_failure(&error).cloned(),
            diagnostic: format!("{error:#}"),
        }
    }
}

impl std::fmt::Display for LookupFailure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.diagnostic)
    }
}

impl std::error::Error for LookupFailure {}

/// What one fetch or resolve run has learned from Slack about the ids in the messages it
/// read: the name of each person who wrote or is mentioned in one, of each channel it reads,
/// and of each channel a message mentions without a name. Slack is asked about each id once
/// per run, and the answer, a failure included, holds for the rest of the run. A person's name
/// is the one the author line gives them.
struct Names<'r> {
    /// The channels this run reads. A private channel's name is shown only for one of these.
    readable: &'r [String],
    /// Each id Slack named, as `record_from_message` takes them.
    named: BTreeMap<String, String>,
    /// Each id Slack answered for with no name to show: a user it does not know or gave no
    /// name, and a private channel this run does not read.
    unnamed: BTreeSet<String>,
    /// Each id whose lookup failed, with the error.
    failed: BTreeMap<String, LookupFailure>,
    failed_mentions_in_sent_records: BTreeSet<String>,
    direct_message_users: BTreeMap<String, String>,
}

impl<'r> Names<'r> {
    const fn new(readable: &'r [String]) -> Self {
        Self {
            readable,
            named: BTreeMap::new(),
            unnamed: BTreeSet::new(),
            failed: BTreeMap::new(),
            failed_mentions_in_sent_records: BTreeSet::new(),
            direct_message_users: BTreeMap::new(),
        }
    }

    /// The names learned so far.
    const fn named(&self) -> &BTreeMap<String, String> {
        &self.named
    }

    fn asked(&self, id: &str) -> bool {
        self.named.contains_key(id) || self.unnamed.contains(id) || self.failed.contains_key(id)
    }

    fn channel_label<C: SlackApi + ?Sized>(&mut self, api: &C, channel: &str) -> Result<String> {
        self.look_up_channel(api, channel);
        if let Some(error) = self.failed.get(channel) {
            return Err(anyhow::anyhow!(error.clone()))
                .with_context(|| format!("reading Slack channel {channel}"));
        }
        if let Some(person) = self.direct_message_users.get(channel).cloned() {
            self.look_up_user(api, &person);
            if let Some(error) = self.failed.get(&person) {
                return Err(anyhow!(error.clone()))
                    .with_context(|| format!("reading Slack user {person}"));
            }
            return Ok(format!(
                "@{}",
                self.named
                    .get(&person)
                    .map_or(person.as_str(), String::as_str)
            ));
        }
        Ok(format!(
            "#{}",
            self.named.get(channel).map_or(channel, String::as_str)
        ))
    }

    /// Learns the names `messages` need: each author's, and each mentioned person's and
    /// unnamed channel's. A failed author lookup fails the run's read of these messages, as
    /// it always has; a failed mention lookup leaves that mention its id.
    fn learn<'m, C: SlackApi + ?Sized>(
        &mut self,
        api: &C,
        messages: impl IntoIterator<Item = &'m Value>,
    ) -> Result<()> {
        for message in messages {
            if let Some(author) = message.get("user").and_then(Value::as_str) {
                self.look_up_user(api, author);
                if let Some(error) = self.failed.get(author) {
                    return Err(anyhow!(error.clone()))
                        .with_context(|| format!("reading Slack user {author}"));
                }
            }
            visit_mentions(message, &mut |mention| match mention {
                Mention::User { id, .. } => self.look_up_user(api, id),
                Mention::Channel { id, label: None } => self.look_up_channel(api, id),
                Mention::Channel { .. } | Mention::Group { .. } | Mention::Everyone(_) => {}
            });
        }
        Ok(())
    }

    /// Notes each mention in `record`, which the run sends, whose lookup failed. The fetch drops
    /// a record a pattern of `exclusion` names, so nothing it mentions is said; nor is a
    /// channel whose every pointer a pattern names, under the source's `scheme`.
    fn sent(&mut self, record: &Record, exclusion: &Exclusion, scheme: &str) {
        if self.failed.is_empty() || exclusion.matches(&record.pointer) {
            return;
        }
        visit_mentions(&record.raw, &mut |mention| {
            let Some((sigil, id)) = mention.named() else {
                return;
            };
            if sigil == '#' && exclusion.covers(&format!("{scheme}:{id}/")) {
                return;
            }
            if self
                .failed
                .get(id)
                .is_some_and(|error| !is_absent_channel(error))
            {
                self.failed_mentions_in_sent_records.insert(id.to_owned());
            }
        });
    }

    fn look_up_user<C: SlackApi + ?Sized>(&mut self, api: &C, id: &str) {
        if self.asked(id) {
            return;
        }
        match api.user_info(id) {
            Ok(user) => match user.as_ref().and_then(display_name) {
                Some(name) => {
                    self.named.insert(id.to_owned(), name.to_owned());
                }
                None => {
                    self.unnamed.insert(id.to_owned());
                }
            },
            Err(error) => {
                self.failed.insert(id.to_owned(), error.into());
            }
        }
    }

    /// Learns a channel's name when the channel is public or one this run reads. A private
    /// channel the run does not read keeps its id, so no record shows a name its configuration
    /// did not open. A direct message has no name: it keeps the other person Slack names in it.
    fn look_up_channel<C: SlackApi + ?Sized>(&mut self, api: &C, id: &str) {
        if self.asked(id) {
            return;
        }
        match api.channel_info(id) {
            Ok(info) => {
                if flag(&info, "is_im") {
                    if let Some(person) = info.get("user").and_then(Value::as_str) {
                        self.direct_message_users
                            .insert(id.to_owned(), person.to_owned());
                    }
                }
                let shown =
                    !flag(&info, "is_private") || self.readable.iter().any(|read| read == id);
                match info.get("name").and_then(Value::as_str).filter(|_| shown) {
                    Some(name) => {
                        self.named.insert(id.to_owned(), name.to_owned());
                    }
                    None => {
                        self.unnamed.insert(id.to_owned());
                    }
                }
            }
            Err(error) => {
                self.failed.insert(id.to_owned(), error.into());
            }
        }
    }

    /// The warning for the mentions that kept their id because a lookup failed, if any did.
    /// What Slack answered to each lookup only the job log carries.
    fn warning(&self) -> Option<Warning> {
        if self.failed_mentions_in_sent_records.is_empty() {
            return None;
        }
        let failed = self
            .failed_mentions_in_sent_records
            .iter()
            .filter_map(|id| self.failed.get(id).map(|error| (id, error)));
        let ids = failed
            .clone()
            .map(|(id, _)| id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let failures = failed
            .map(|(id, error)| format!("{id} ({error})"))
            .collect::<Vec<_>>()
            .join("; ");
        let count = self.failed_mentions_in_sent_records.len();
        Some(
            Warning::new(format!(
                "Slack could not name {count} mentioned id(s), which keep their id: {ids}"
            ))
            .with_detail(format!(
                "Slack could not name {count} mentioned id(s), which keep their id: {failures}"
            )),
        )
    }
}

/// The name Slack gives a user, as the author line shows it: the display name, else the real
/// name, else the user name. `None` when Slack gives none of them.
fn display_name(user: &Value) -> Option<&str> {
    let profile = user.get("profile");
    [
        profile
            .and_then(|value| value.get("display_name"))
            .and_then(Value::as_str),
        profile
            .and_then(|value| value.get("real_name"))
            .and_then(Value::as_str),
        user.get("real_name").and_then(Value::as_str),
        user.get("name").and_then(Value::as_str),
    ]
    .into_iter()
    .flatten()
    .find(|name| !name.is_empty())
}

fn inside_window(message: &Value, start: DateTime<Utc>, end: DateTime<Utc>) -> Result<bool> {
    let timestamp = slack_timestamp(message_timestamp(message)?)?;
    Ok(timestamp > start && timestamp <= end)
}

pub(super) fn update_thread_activity(
    index: &mut ThreadIndex,
    channel: &str,
    parent: &str,
    latest: &str,
) -> Result<()> {
    let latest_at = slack_timestamp(latest)?;
    let replace = match index.get(channel).and_then(|threads| threads.get(parent)) {
        Some(current) => slack_timestamp(current)? < latest_at,
        None => true,
    };
    if replace {
        index
            .entry(channel.to_owned())
            .or_default()
            .insert(parent.to_owned(), latest.to_owned());
    }
    Ok(())
}

pub(super) type ThreadIndex = BTreeMap<String, BTreeMap<String, String>>;

pub(super) fn read_thread_index(state_dir: &Path) -> Result<ThreadIndex> {
    let path = state_dir.join(THREAD_INDEX_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => {
            serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(ThreadIndex::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Saves the index, keeping each thread for the longer of `thread_poll_days` and its default after
/// its last reply, so that a setting lowered for a while forgets no thread it follows again once
/// raised back. That time counts back from the cursor of the thread's channel, as the thread
/// horizon does, so that a channel whose cursor is held behind keeps every thread its next fetches
/// still follow, whether or not this run reads that channel. A channel with no cursor, or with one
/// that does not parse, whose fetch fails before it reads, counts back from the window end.
fn save_thread_index(
    request: &FetchRequest,
    config: &SlackConfig,
    index: &ThreadIndex,
) -> Result<()> {
    let retention = Duration::days(i64::from(
        config.thread_poll_days.max(DEFAULT_THREAD_POLL_DAYS),
    ));
    write_thread_index(&request.state_dir, index, |channel| {
        let base = horizon_base(request, channel).unwrap_or(request.window_end);
        base - retention
    })
}

/// Writes the index, keeping every thread the file already holds whose last reply is at or
/// after `kept_since` of its channel, and dropping the rest, so that the file every run reads
/// and writes whole stops growing with threads idle that long.
///
/// The index lives beside the windows, which every machine fetching this tree shares, while
/// the fetch lock stays on one machine (`crate::fetch::acquire_lock`), so another fetch can
/// have added a thread since this one read the file. A thread is only ever added or moved
/// forward here, so merging what is on disk hides nothing and loses no reply.
pub(super) fn write_thread_index(
    state_dir: &Path,
    index: &ThreadIndex,
    kept_since: impl Fn(&str) -> DateTime<Utc>,
) -> Result<()> {
    let path = state_dir.join(THREAD_INDEX_FILE);
    let mut merged = read_thread_index(state_dir)?;
    for (channel, threads) in index {
        for (parent, latest) in threads {
            update_thread_activity(&mut merged, channel, parent, latest)?;
        }
    }
    let mut followed = ThreadIndex::new();
    for (channel, threads) in merged {
        let since = kept_since(&channel);
        let mut kept = BTreeMap::new();
        for (parent, latest) in threads {
            if slack_timestamp(&latest)
                .with_context(|| format!("parsing tracked Slack thread {channel}/{parent}"))?
                >= since
            {
                kept.insert(parent, latest);
            }
        }
        if !kept.is_empty() {
            followed.insert(channel, kept);
        }
    }
    let text = serde_json::to_string(&followed)
        .with_context(|| format!("serializing {}", path.display()))?;
    write_replace(&path, text.as_bytes())
}

/// Each archived channel a fetch read through its archive ([`archive_unread`]).
pub(super) type ArchiveIndex = BTreeMap<String, ArchiveEntry>;

/// One archived channel a fetch read through its archive, each time as a cursor is written.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArchiveEntry {
    /// When the channel was archived.
    archived_at: String,
    /// The cursor the read that went through the archive moved the channel to.
    read_through: String,
}

/// What in the archive index file a fetch could not read.
pub(super) enum Unreadable {
    /// The file could not be opened or read. A save leaves it as it is, since what it holds
    /// may be sound.
    Unopened(String),
    /// The file, or an entry in it, was read and not understood. A save writes the file again
    /// without it.
    Damaged(String),
}

/// The archive index as the file holds it, and what in the file could not be read, if
/// anything. An unreadable file, or an unreadable entry, is left out: a channel the index does
/// not hold is read again, so it never fails the source.
pub(super) fn load_archive_index(state_dir: &Path) -> (ArchiveIndex, Option<Unreadable>) {
    let path = state_dir.join(ARCHIVE_INDEX_FILE);
    let cannot_read = |error: &dyn std::fmt::Display| {
        format!("cannot read the archive index {} ({error})", path.display())
    };
    let entries: BTreeMap<String, Value> = match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str(&text) {
            Ok(entries) => entries,
            Err(error) => {
                return (
                    ArchiveIndex::new(),
                    Some(Unreadable::Damaged(cannot_read(&error))),
                )
            }
        },
        Err(error) if error.kind() == ErrorKind::NotFound => return (ArchiveIndex::new(), None),
        Err(error) => {
            return (
                ArchiveIndex::new(),
                Some(Unreadable::Unopened(cannot_read(&error))),
            )
        }
    };
    let mut index = ArchiveIndex::new();
    let mut skipped = Vec::new();
    for (channel, entry) in entries {
        match serde_json::from_value::<ArchiveEntry>(entry) {
            Ok(entry)
                if archive_time(&entry.archived_at).is_ok()
                    && archive_time(&entry.read_through).is_ok() =>
            {
                index.insert(channel, entry);
            }
            _ => skipped.push(channel),
        }
    }
    let unreadable = (!skipped.is_empty()).then(|| {
        Unreadable::Damaged(format!(
            "the archive index {} holds an entry it cannot read for {}",
            path.display(),
            skipped.join(", ")
        ))
    });
    (index, unreadable)
}

fn archive_time(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|at| at.with_timezone(&Utc))
        .with_context(|| format!("parsing the archive time {value}"))
}

/// Applies each stream's read to the index as the file holds it now, and writes the file when
/// that changed it or left out what it could not understand. A file it could not open it
/// leaves as it is. Answers each channel this save records as read through a new archive.
///
/// Like the thread index, the file can have changed since this run read it. A read only moves
/// an archived channel's entry forward, and removes the entry of a channel that is live again,
/// whose next archive the fetch reads as it did the first; so merging what is on disk hides
/// nothing. A read through an archive older than the one the entry holds moves only the
/// recorded cursor, so that the channel is not read again on every fetch.
fn save_archive_index(
    state_dir: &Path,
    reads: Vec<(String, ArchiveRead)>,
) -> Result<Vec<(String, ArchiveEvent)>> {
    let path = state_dir.join(ARCHIVE_INDEX_FILE);
    let (before, unreadable) = load_archive_index(state_dir);
    if matches!(unreadable, Some(Unreadable::Unopened(_))) {
        return Ok(Vec::new());
    }
    let mut index = before.clone();
    let mut recorded = Vec::new();
    for (channel, read) in reads {
        match read {
            ArchiveRead::Live => {
                index.remove(&channel);
            }
            ArchiveRead::Short => {}
            ArchiveRead::Through {
                event,
                read_through,
            } => {
                let entry = ArchiveEntry {
                    archived_at: channel_cursor(event.at),
                    read_through: channel_cursor(read_through),
                };
                let held = index
                    .get(&channel)
                    .and_then(|held| archive_time(&held.archived_at).ok());
                if held.is_none_or(|held| held <= event.at) {
                    if before
                        .get(&channel)
                        .is_none_or(|held| held.archived_at != entry.archived_at)
                    {
                        recorded.push((channel.clone(), event));
                    }
                    index.insert(channel, entry);
                } else if let Some(kept) = index.get_mut(&channel) {
                    kept.read_through = entry.read_through;
                }
            }
        }
    }
    if index != before || unreadable.is_some() {
        let text = serde_json::to_string(&index)
            .with_context(|| format!("serializing {}", path.display()))?;
        write_replace(&path, text.as_bytes())?;
    }
    Ok(recorded)
}

#[cfg(test)]
mod error_tests {
    use super::*;

    #[test]
    fn a_scope_diagnostic_is_not_a_structured_slack_failure() {
        let error = anyhow!(r#"slack conversations.list: "missing_scope""#);
        assert!(!is_missing_scope(&error));
    }

    #[test]
    fn an_unavailable_diagnostic_is_not_a_structured_slack_failure() -> Result<()> {
        let config = super::super::parse_config(&serde_json::json!({"workspace": "example-org"}))?;
        for method in ["conversations.info", "conversations.history"] {
            let error =
                anyhow!("slack {method}: \"channel_not_found\"").context("reading a channel");
            assert!(
                !unavailable_discovered_channel(&error, "D0MISSING1", &config),
                "{error:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn structured_failures_select_only_the_matching_method_and_code() -> Result<()> {
        let mut config =
            super::super::parse_config(&serde_json::json!({"workspace": "example-org"}))?;
        for (method, code, scope, absent) in [
            ("conversations.list", "missing_scope", true, false),
            ("conversations.info", "channel_not_found", false, true),
            ("conversations.history", "channel_not_found", false, true),
            ("users.info", "channel_not_found", false, false),
            ("conversations.list", "channel_not_found", false, false),
            ("conversations.info", "missing_scope", false, false),
            (
                "conversations.info",
                "channel_not_found_in_proxy_response",
                false,
                false,
            ),
        ] {
            let failure = LookupFailure::from(
                anyhow!(SlackFailure::new(method, code)).context("outer context"),
            );
            assert_eq!(
                failure.to_string(),
                format!("outer context: slack {method}: {code:?}")
            );
            let error = anyhow!(failure).context("reading a channel");
            assert_eq!(is_missing_scope(&error), scope, "{error:#}");
            assert_eq!(
                unavailable_discovered_channel(&error, "D0MISSING1", &config),
                absent,
                "{error:#}"
            );
            config.channels.push("D0MISSING1".to_owned());
            assert!(!unavailable_discovered_channel(
                &error,
                "D0MISSING1",
                &config
            ));
            config.channels.clear();
        }
        Ok(())
    }
}
