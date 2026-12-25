//! Finding a mailbox's new mail and resolving its messages through Gmail's MCP server.

use std::collections::BTreeSet;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::api::google::{Mcp, Product, ToolError, Usage};
use crate::source::{
    emit_stream_with_stop, latest_believable, seen_cursor, slice_end, timestamp, window_start,
    FetchRequest, Message, ResolveRequest, SeenCursor, Warning, CLOCK_SKEW_MARGIN, MAX_SLICE_DAYS,
    OVERLAP, PROTOCOL_VERSION,
};

use super::super::content_net::{self, ContentNet, Hit};
use super::addresses::mailboxes;
use super::lists::ExcludedLists;
use super::render::{
    message_timestamp, plain_text, record_from_message_with_scheme, render_gmail, required_string,
};
use super::{GmailConfig, STREAM};

/// Labels never stored. Gmail's search leaves out mail in spam and the trash, but a thread it
/// lists can hold such a message beside the ones it matched.
const ALWAYS_EXCLUDED: [&str; 2] = ["SPAM", "TRASH"];
/// Threads a search page asks for: the most `search_threads` gives.
const SEARCH_PAGE_SIZE: u32 = 50;
/// The most messages `search_threads` lists of one thread.
const THREAD_LISTS: usize = 5;
/// Whether the search names the times it lists between in seconds since the epoch
/// (`after:<seconds>`), exact to the second, or else by date (`after:YYYY/MM/DD`), which Gmail
/// reads as a midnight ([`time_terms`]). Either way the listing keeps only the messages dated in
/// its span ([`collect`]), so the date form stays exact.
const SEARCH_IN_SECONDS: bool = true;

/// How much of a message `get_message` and `get_thread` give.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Format {
    /// Its id, date and labels, without its text.
    MetadataOnly,
    /// Its fields and its text, which Google converts from its HTML when it has no plain text.
    PlainText,
    /// Its fields, its text and its HTML.
    FullContent,
}

impl Format {
    /// Its name in `messageFormat`.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::MetadataOnly => "METADATA_ONLY",
            Self::PlainText => "PLAIN_TEXT",
            Self::FullContent => "FULL_CONTENT",
        }
    }
}

/// What the source asks of Gmail's MCP server.
pub(super) trait GmailApi {
    /// Every thread `search_threads` finds for `query`, from every page, each with up to five of
    /// its messages in metadata alone (`THREAD_VIEW_METADATA_ONLY`).
    fn search(&self, query: &str) -> Result<Vec<Value>>;
    /// Every message of thread `id` in metadata alone (`get_thread`, `METADATA_ONLY`): each
    /// message's id, date and labels among it.
    fn thread_ids(&self, id: &str) -> Result<Vec<Value>>;
    /// Message `id` in `format`, or `None` when Gmail answers that the mailbox does not hold it.
    fn message(&self, id: &str, format: Format) -> Result<Option<Value>>;
    /// Every message of thread `id` with its text (`get_thread`, `PLAIN_TEXT`).
    fn thread(&self, id: &str) -> Result<Vec<Value>>;
}

/// [`GmailApi`] over Gmail's MCP server.
pub(super) struct McpGmailApi {
    mcp: Mcp,
}

impl McpGmailApi {
    /// A client of Gmail's MCP server with the `google` credential, counting its requests in
    /// `usage`.
    pub(super) fn load(usage: Usage) -> Result<Self> {
        Ok(Self {
            mcp: Mcp::load(Product::Gmail, usage)?,
        })
    }

    #[cfg(test)]
    pub(super) const fn new(mcp: Mcp) -> Self {
        Self { mcp }
    }

    /// The messages of thread `id` in `format`, each naming the thread: Google's message schema
    /// gives a message's `threadId`, and one it leaves out is the thread asked for.
    fn get_thread(&self, id: &str, format: Format) -> Result<Vec<Value>> {
        let mut thread = self.mcp.call(
            "get_thread",
            json!({"threadId": id, "messageFormat": format.name()}),
        )?;
        let Some(Value::Array(mut messages)) = thread.get_mut("messages").map(Value::take) else {
            return Ok(Vec::new());
        };
        for message in &mut messages {
            if let Some(fields) = message.as_object_mut() {
                fields.entry("threadId").or_insert_with(|| Value::from(id));
            }
        }
        Ok(messages)
    }
}

impl GmailApi for McpGmailApi {
    fn search(&self, query: &str) -> Result<Vec<Value>> {
        self.mcp.pages(
            "search_threads",
            json!({
                "query": query,
                "view": "THREAD_VIEW_METADATA_ONLY",
                "pageSize": SEARCH_PAGE_SIZE
            }),
            "threads",
        )
    }

    fn thread_ids(&self, id: &str) -> Result<Vec<Value>> {
        self.get_thread(id, Format::MetadataOnly)
    }

    fn message(&self, id: &str, format: Format) -> Result<Option<Value>> {
        let answer = self
            .mcp
            .call_unless_refused(
                "get_message",
                json!({"messageId": id, "messageFormat": format.name()}),
                not_found,
            )
            .with_context(|| format!("reading Gmail message {id}"))?;
        Ok(answer.ok())
    }

    fn thread(&self, id: &str) -> Result<Vec<Value>> {
        self.get_thread(id, Format::PlainText)
    }
}

/// Whether Google's error result says the message asked for does not exist: code `404` or status
/// `NOT_FOUND`. Any other error is about the call, and skipping the message for it would move
/// the cursor past mail still there.
fn not_found(error: &ToolError) -> bool {
    error.code() == Some(404) || error.status() == Some("NOT_FOUND")
}

pub(super) fn emit_fetch_hello(
    request: &FetchRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: super::OPS.to_vec(),
        verbatim: true,
        streams: vec![STREAM.to_owned()],
        unlisted: false,
    })
}

pub(super) fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: super::OPS.to_vec(),
        verbatim: true,
        streams: Vec::new(),
        unlisted: false,
    })
}

/// The messages of one fetch and the cursor that follows them.
struct Collected {
    messages: Vec<Value>,
    cursor: String,
    /// Messages dated later than any clock has reached, which this window stores at its end.
    skewed: BTreeSet<String>,
    /// Whether the listing stopped before the window end: its slice ends before the window does.
    stopped: bool,
}

pub(super) fn fetch_with_api<C: GmailApi + ?Sized>(
    request: &FetchRequest,
    config: &GmailConfig,
    withheld: &Withheld,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let mut warnings = Vec::new();
    let result = collect(api, config, withheld, request, &mut warnings).and_then(|collected| {
        let records = collected
            .messages
            .iter()
            .map(|message| {
                let mut record = record_from_message_with_scheme(message, &request.source.scheme)?;
                if collected
                    .skewed
                    .contains(required_string(message, "id", "Gmail message")?)
                {
                    record.ts = request.window_end;
                }
                Ok(record)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok((records, collected.cursor, collected.stopped))
    });
    for warning in warnings {
        sink(warning.into_message(Some(STREAM.to_owned())))?;
    }
    let stopped = result.as_ref().is_ok_and(|(_, _, stopped)| *stopped);
    let collected = result.map(|(records, cursor, _)| (Vec::<Warning>::new(), records, cursor));
    emit_stream_with_stop(STREAM, collected, stopped, sink)
}

/// The time a stored cursor says the mailbox is stored through, and the messages its last
/// listing saw in its overlap ([`SeenCursor::read`]).
///
/// A cursor an earlier build wrote names no seen message: a history ID with the time beside it
/// (`<historyId>@<rfc3339>`), a sliced listing's (`[<began>/]<rfc3339>#<historyId>`) and a bare
/// time each give their time, so the listing reads the overlap before it again and loses no mail
/// between; a message of that hour may be stored once more, as a new version of its pointer.
///
/// # Errors
///
/// Returns an error for a bare history ID, which an older build wrote: it names no time, and
/// Gmail's MCP tools keep no history to follow it from.
fn read_cursor(cursor: &str) -> Result<SeenCursor<'_>> {
    SeenCursor::read(cursor).with_context(|| {
        format!(
            "Gmail history {cursor} can no longer be followed, and the cursor names no time through which this mailbox is stored; give it a time to list from with an [[ingest.rewind]] entry in ctx.toml, no later than the end of the window that set its cursor (ctx cursor show)"
        )
    })
}

/// Collects the messages of one fetch: the mail the search finds after the cursor's time, or the
/// backfill window's start, less [`OVERLAP`], up to the window end, or, when that is more than
/// [`MAX_SLICE_DAYS`] away, up to the end of one slice, which the cursor then names.
///
/// A listed message is a candidate when it is dated at or after that start and the cursor does
/// not name it as seen. A candidate that carries an excluded label is dropped by its labels.
/// While a list is excluded and a candidate is left to read, one more search over the same span
/// names the threads that hold the lists' mail ([`Withheld::list_threads`]), and every candidate
/// of such a thread is withheld unread. Any other is read with `get_message` ([`read_message`])
/// and stored unless the deployment withholds it. One that arrived after the window end, or
/// after the slice's, is neither stored nor seen, so the next fetch, which lists from an hour
/// before this one's end, reads it; one dated later than any clock has reached is stored at the
/// window end ([`skewed_warning`]). The cursor names the end and every listed message, stored or
/// dropped, dated within the hour before it.
fn collect<C: GmailApi + ?Sized>(
    api: &C,
    config: &GmailConfig,
    withheld: &Withheld,
    request: &FetchRequest,
    warnings: &mut Vec<Warning>,
) -> Result<Collected> {
    let SeenCursor { through, seen } = match request.cursors.get(STREAM) {
        Some(cursor) => read_cursor(cursor)?,
        None => SeenCursor {
            through: window_start(None, request.window_end, request.backfill_hours)?,
            seen: BTreeSet::new(),
        },
    };
    let from = through - OVERLAP;
    let end = slice_end(through, request.window_end);
    let sliced = end < request.window_end;
    let before = sliced.then_some(end);
    let query = search_query(&config.query, from, before, &withheld.lists);
    let threads = api.search(&query)?;
    // Taken just after the listing is read, as the bound asks. A slice stores nothing after its
    // end, which comes before any clock.
    let believable = (!sliced).then(|| latest_believable(end));
    let excluded = Excluded {
        labels: excluded_labels(&config.query),
        withheld,
        scheme: &request.source.scheme,
    };
    let next_from = end - OVERLAP;
    let mut saw = BTreeSet::new();
    let mut see = |id: &str, date: Option<DateTime<Utc>>| {
        if date.is_none_or(|date| date >= next_from) {
            saw.insert(id.to_owned());
        }
    };
    let mut candidates = Vec::new();
    for listed in listed_messages(api, threads, from, &seen)? {
        let id = required_string(&listed, "id", "Gmail message")?;
        let date = listed_date(&listed);
        if date.is_some_and(|date| date < from) {
            continue;
        }
        if seen.contains(id) || has_label(&listed, &excluded.labels) {
            see(id, date);
            continue;
        }
        candidates.push(listed);
    }
    // Only a fetch with mail to read searches for the lists' threads, so one with nothing new
    // makes its one search alone.
    let list_threads = if candidates.is_empty() {
        BTreeSet::new()
    } else {
        withheld.list_threads(api, from, before)?
    };
    let mut messages = Vec::new();
    let mut skewed = BTreeSet::new();
    let mut gone = 0_usize;
    for listed in candidates {
        let id = required_string(&listed, "id", "Gmail message")?;
        let date = listed_date(&listed);
        if withheld_by_list(&listed, &list_threads, excluded.scheme)? {
            see(id, date);
            continue;
        }
        let Some(message) = read_message(api, id)? else {
            gone += 1;
            see(id, date);
            continue;
        };
        if excluded.message(&message)? {
            see(id, date);
            continue;
        }
        let arrived = message_timestamp(&message)?;
        if believable.is_some_and(|believable| arrived > believable) {
            warnings.push(skewed_warning(excluded.scheme, id, arrived, end));
            skewed.insert(id.to_owned());
        } else if arrived > end {
            continue;
        }
        see(id, date);
        messages.push(message);
    }
    if gone > 0 {
        warnings.push(Warning::new(format!(
            "{gone} message(s) the Gmail search named are gone from the mailbox; they were skipped"
        )));
    }
    if sliced {
        warnings.push(Warning::new(format!(
            "the mailbox is stored through {}, more than {MAX_SLICE_DAYS} days before the window end; this fetch lists it through {} and the next lists on from there",
            through.to_rfc3339_opts(SecondsFormat::Secs, true),
            end.to_rfc3339_opts(SecondsFormat::Secs, true)
        )));
    }
    Ok(Collected {
        messages,
        cursor: seen_cursor(end, saw.iter().map(String::as_str)),
        skewed,
        stopped: sliced,
    })
}

/// The search of a listing from `from`, and up to `before` when it is a slice: the configured
/// query, the time terms ([`time_terms`]), and a `-list:` term for each excluded list, since no
/// MCP tool gives a message's `List-Id`.
fn search_query(
    configured: &str,
    from: DateTime<Utc>,
    before: Option<DateTime<Utc>>,
    lists: &ExcludedLists,
) -> String {
    let mut query = configured.trim().to_owned();
    for term in std::iter::once(time_terms(SEARCH_IN_SECONDS, from, before)).chain(lists.terms()) {
        if !query.is_empty() {
            query.push(' ');
        }
        query.push_str(&term);
    }
    query
}

/// The search terms of a listing from `from`, and up to `before` when it is a slice: in seconds
/// since the epoch when `in_seconds`, or else by date, `after:` the day before `from`'s date in
/// UTC and `before:` two days after `before`'s, so that the midnights Gmail reads the dates as,
/// in any time zone, fall before `from` and after `before`.
pub(super) fn time_terms(
    in_seconds: bool,
    from: DateTime<Utc>,
    before: Option<DateTime<Utc>>,
) -> String {
    let term = |name: &str, time: DateTime<Utc>, days: i64| {
        if in_seconds {
            format!("{name}:{}", time.timestamp())
        } else {
            format!(
                "{name}:{}",
                (time + Duration::days(days)).format("%Y/%m/%d")
            )
        }
    };
    let mut terms = term("after", from, -1);
    if let Some(before) = before {
        terms.push(' ');
        terms.push_str(&term("before", before, 2));
    }
    terms
}

/// The messages the search listed, each once, in the order it listed them: those each thread
/// lists, or, for a thread that holds more messages than it lists ([`holds_more`]) and whose
/// listed messages are all candidates, every message of it, which `get_thread` names. A thread
/// whose listing holds a message dated before the listing's start, or one already seen, lists
/// the newest of its mail, so what it does not list was read before. Each names its thread
/// (`threadId`), which the search gives beside the messages rather than in them.
fn listed_messages<C: GmailApi + ?Sized>(
    api: &C,
    threads: Vec<Value>,
    from: DateTime<Utc>,
    seen: &BTreeSet<&str>,
) -> Result<Vec<Value>> {
    let mut ids = BTreeSet::new();
    let mut listed = Vec::new();
    for mut thread in threads {
        let shown = match thread.get_mut("messages").map(Value::take) {
            Some(Value::Array(shown)) => shown,
            _ => Vec::new(),
        };
        let thread_id = required_string(&thread, "id", "Gmail thread")?;
        let all_candidates = !shown.is_empty()
            && shown.iter().all(|message| {
                listed_date(message).is_none_or(|date| date >= from)
                    && message
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !seen.contains(id))
            });
        let messages = if all_candidates && holds_more(&thread, shown.len()) {
            api.thread_ids(thread_id)?
        } else {
            shown
        };
        for mut message in messages {
            if !ids.insert(required_string(&message, "id", "Gmail message")?.to_owned()) {
                continue;
            }
            if let Some(fields) = message.as_object_mut() {
                fields
                    .entry("threadId")
                    .or_insert_with(|| Value::from(thread_id));
            }
            listed.push(message);
        }
    }
    Ok(listed)
}

/// Whether a thread holds more messages than the search listed of it, `shown`: its
/// `messageCount` says so, or, where Google gives no count, the search listed as many as it
/// lists of any thread.
fn holds_more(thread: &Value, shown: usize) -> bool {
    thread
        .get("messageCount")
        .and_then(Value::as_u64)
        .map_or(shown >= THREAD_LISTS, |count| {
            usize::try_from(count).map_or(true, |count| count > shown)
        })
}

/// The date the search or `get_thread` gives a listed message, RFC 3339, when it gives one that
/// reads.
fn listed_date(message: &Value) -> Option<DateTime<Utc>> {
    message
        .get("date")
        .and_then(Value::as_str)
        .and_then(timestamp)
}

/// Message `id` as `get_message` gives it with its text (`PLAIN_TEXT`), or with its HTML too
/// when that answer has no text ([`with_html`]); `None` when Gmail answers that the mailbox no
/// longer holds it.
fn read_message<C: GmailApi + ?Sized>(api: &C, id: &str) -> Result<Option<Value>> {
    match api.message(id, Format::PlainText)? {
        Some(message) => with_html(api, message),
        None => Ok(None),
    }
}

/// `message`, as `get_message` or `get_thread` gave it with its text (`PLAIN_TEXT`), or, when
/// that answer holds no text, as `get_message` gives it with its HTML too (`FULL_CONTENT`), so
/// the record can take the HTML's; `None` when Gmail answers that the mailbox no longer holds it.
fn with_html<C: GmailApi + ?Sized>(api: &C, message: Value) -> Result<Option<Value>> {
    if plain_text(&message).is_some() {
        return Ok(Some(message));
    }
    api.message(
        required_string(&message, "id", "Gmail message")?,
        Format::FullContent,
    )
}

/// The warning for a message dated later than [`latest_believable`]. No clock has
/// reached that date, so the message did not arrive after the window: its date is wrong.
/// Holding the cursor for it would hold every later message until the clock passed the date, so
/// the window stores it at its end, and the record's raw data keeps the date Gmail gave. It
/// names the message, so a fetch that drops the message by a pattern drops it too.
fn skewed_warning(
    scheme: &str,
    id: &str,
    arrived: DateTime<Utc>,
    window_end: DateTime<Utc>,
) -> Warning {
    Warning::about(format!("{scheme}:{id}"), format!(
        "Gmail message {id} is dated {}, more than {} minutes after both the window end and the time this fetch read it; the date is taken for a wrong clock, so this window stores the message at its end ({}) and its raw data keeps the date Gmail gave",
        arrived.to_rfc3339_opts(SecondsFormat::Secs, true),
        CLOCK_SKEW_MARGIN.num_minutes(),
        window_end.to_rfc3339_opts(SecondsFormat::Secs, true)
    ))
}

/// Labels a fetch never stores, from the configured query's `-category:` terms.
pub(super) fn excluded_labels(query: &str) -> BTreeSet<String> {
    let mut labels = ALWAYS_EXCLUDED
        .iter()
        .map(|label| (*label).to_owned())
        .collect::<BTreeSet<_>>();
    for term in query.split_whitespace() {
        if let Some(category) = term.strip_prefix("-category:") {
            if !category.is_empty() {
                labels.insert(format!("CATEGORY_{}", category.to_uppercase()));
            }
        }
    }
    labels
}

/// The mail the deployment never stores, on every path that reads a message: a fetch's and a
/// resolve's.
#[derive(Default)]
pub(super) struct Withheld {
    /// Mail of one of these mailing lists, and every message of a thread that holds such mail
    /// in the span a fetch or a resolve reads: Google's tools give no `List-Id`, so a fetch's
    /// search leaves the lists' own mail out with `-list:` terms, and one more search names the
    /// threads that hold it ([`Withheld::list_threads`]).
    pub(super) lists: ExcludedLists,
    /// Mail whose text names one of these keys, or that one of these addresses takes part in.
    pub(super) net: ContentNet,
}

impl Withheld {
    /// Why `message`, as Gmail's MCP tools give it, is never stored, if it is not: an excluded
    /// address is its sender's or a recipient's, read as [`Withheld::names_an_address`] reads
    /// them, or it names an excluded key, term or repository in any string Google gives (its
    /// subject, text, HTML, snippet and its attachments' file names among them) or in the text
    /// its record would store. No attachment is read: Google's tools give none.
    fn hit(&self, message: &Value) -> Option<Hit> {
        if self.net.is_empty() {
            return None;
        }
        if self.names_an_address(message) {
            return Some(Hit::Address);
        }
        self.net
            .hit_in_value(message)
            .or_else(|| self.net.hit_in(&render_gmail(message)))
    }

    /// Whether an excluded address takes part in `message`: its sender or a recipient, each
    /// written as a header names its mailbox, with the name the message gives it
    /// ([`super::mailbox`]), and read as a mailbox list ([`mailboxes`]), as an address or in the
    /// name, or anywhere in what is written, so a name that carries an address
    /// (`'ada@example.com' via Synth`) still names it.
    fn names_an_address(&self, message: &Value) -> bool {
        super::ADDRESS_HEADERS
            .iter()
            .flat_map(|name| super::headers(message, name))
            .map(|address| super::mailbox(message, address))
            .any(|mailbox| {
                if self.net.names_address(&mailbox) {
                    return true;
                }
                let read = mailboxes(&mailbox);
                read.addresses
                    .iter()
                    .any(|address| self.net.is_excluded_address(address))
                    || self.net.names_address(&read.display)
            })
    }

    /// [`Withheld::hit`], logged by `scheme`'s pointer of the message when it withholds it
    /// ([`content_net::withheld`]).
    fn withholds(&self, message: &Value, scheme: &str) -> Result<bool> {
        let Some(hit) = self.hit(message) else {
            return Ok(false);
        };
        let pointer = format!(
            "{scheme}:{}",
            required_string(message, "id", "Gmail message")?
        );
        content_net::withheld(&hit, &pointer);
        Ok(true)
    }

    /// The threads that hold mail of an excluded list dated from `from`, and up to `before` when
    /// it is given, by their ids: those one more search finds, every page, for the lists' term
    /// ([`ExcludedLists::any_term`]) and the span's time terms ([`time_terms`]). A thread a
    /// fetch's search finds can hold such mail beside the message the search matched, which is
    /// not of the list, such as a person's direct reply to GitHub's notification mail, and a
    /// resolve reads any message; each message of such a thread is withheld
    /// ([`withheld_by_list`]). No search is made while no list is excluded.
    fn list_threads<C: GmailApi + ?Sized>(
        &self,
        api: &C,
        from: DateTime<Utc>,
        before: Option<DateTime<Utc>>,
    ) -> Result<BTreeSet<String>> {
        let Some(term) = self.lists.any_term() else {
            return Ok(BTreeSet::new());
        };
        let query = format!("{term} {}", time_terms(SEARCH_IN_SECONDS, from, before));
        api.search(&query)?
            .iter()
            .map(|thread| required_string(thread, "id", "Gmail thread").map(str::to_owned))
            .collect()
    }

    /// [`Withheld::list_threads`] over the span of `messages`, the messages a resolve read: from
    /// a second before the earliest `internalDate` of them to a second after the latest, so the
    /// search, which reads its times to the second, finds the lists' mail of the first second
    /// and of the last; of one message, the second it is dated. No search is made for no
    /// message.
    fn list_threads_around<C: GmailApi + ?Sized>(
        &self,
        api: &C,
        messages: &[Value],
    ) -> Result<BTreeSet<String>> {
        if self.lists.is_empty() {
            return Ok(BTreeSet::new());
        }
        let mut dates = messages.iter().map(message_timestamp);
        let Some(first) = dates.next().transpose()? else {
            return Ok(BTreeSet::new());
        };
        let (earliest, latest) = dates.try_fold((first, first), |(earliest, latest), date| {
            date.map(|date| (earliest.min(date), latest.max(date)))
        })?;
        let second = Duration::seconds(1);
        self.list_threads(api, earliest - second, Some(latest + second))
    }
}

/// Whether `message` is of one of `threads`, the threads that hold mail of an excluded list
/// ([`Withheld::list_threads`]), logged by `scheme`'s pointer of the message when it is
/// ([`content_net::withheld`]).
fn withheld_by_list(message: &Value, threads: &BTreeSet<String>, scheme: &str) -> Result<bool> {
    let listed = message
        .get("threadId")
        .and_then(Value::as_str)
        .is_some_and(|thread| threads.contains(thread));
    if listed {
        let pointer = format!(
            "{scheme}:{}",
            required_string(message, "id", "Gmail message")?
        );
        content_net::withheld(&Hit::ListId, &pointer);
    }
    Ok(listed)
}

/// The mail a fetch never stores.
pub(super) struct Excluded<'a> {
    /// A message carrying one of these labels ([`excluded_labels`]).
    pub(super) labels: BTreeSet<String>,
    /// Mail the deployment never stores.
    pub(super) withheld: &'a Withheld,
    /// The scheme of the source's pointers, which a drop is logged by.
    pub(super) scheme: &'a str,
}

impl Excluded<'_> {
    /// Whether `message` is mail a fetch never stores, read as Gmail gives it and before it is a
    /// record. A message the deployment withholds is logged by its pointer
    /// ([`content_net::withheld`]); a promotion is not.
    fn message(&self, message: &Value) -> Result<bool> {
        if has_label(message, &self.labels) {
            return Ok(true);
        }
        self.withheld.withholds(message, self.scheme)
    }
}

fn has_label(message: &Value, labels: &BTreeSet<String>) -> bool {
    message
        .get("labelIds")
        .and_then(Value::as_array)
        .is_some_and(|ids| {
            ids.iter()
                .filter_map(Value::as_str)
                .any(|label| labels.contains(label))
        })
}

/// Resolves each pointer to its message, or to every message of its thread. A message the
/// deployment withholds is no answer, as it is never fetched, so a live resolve, the server's
/// among them, stores and prints none of it: a message of a thread that holds an excluded
/// list's mail in the span of the messages the pointer names, which one more search finds
/// ([`Withheld::list_threads_around`]), and a message whose text or addresses the content net
/// names. A message whose `PLAIN_TEXT` answer holds no text, as `get_thread` gives a message
/// that is HTML alone, is read again with its HTML ([`with_html`]), as a fetch reads it.
pub(super) fn resolve_with_api<C: GmailApi + ?Sized>(
    request: &ResolveRequest,
    withheld: &Withheld,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let scheme = &request.source.scheme;
    let mut records = Vec::new();
    for pointer in &request.pointers {
        let Some(locator) = pointer
            .strip_prefix(scheme.as_str())
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            continue;
        };
        let messages = if let Some(id) = locator.strip_prefix("thread/") {
            if id.is_empty() {
                continue;
            }
            api.thread(id)?
        } else {
            if locator.is_empty() {
                continue;
            }
            api.message(locator, Format::PlainText)?
                .into_iter()
                .collect()
        };
        let list_threads = withheld.list_threads_around(api, &messages)?;
        for message in messages {
            if withheld_by_list(&message, &list_threads, scheme)? {
                continue;
            }
            let Some(message) = with_html(api, message)? else {
                continue;
            };
            if !withheld.withholds(&message, scheme)? {
                records.push(record_from_message_with_scheme(&message, scheme)?);
            }
        }
    }
    records.sort_by(|left, right| {
        left.ts
            .cmp(&right.ts)
            .then_with(|| left.pointer.cmp(&right.pointer))
    });
    for record in records {
        sink(Message::Record(Box::new(record)))?;
    }
    Ok(())
}
