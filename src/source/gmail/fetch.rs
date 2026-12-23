//! Finding a mailbox's new mail and resolving its messages through Gmail's MCP server.

use std::collections::BTreeSet;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::{json, Value};

use crate::api::google::{Mcp, Product, ToolError, Usage};
use crate::source::{
    cursor_time, emit_stream_with_stop, latest_believable, seen_cursor, slice_end, window_start,
    FetchRequest, Message, ResolveRequest, SeenCursor, Warning, CLOCK_SKEW_MARGIN, MAX_SLICE_DAYS,
    PROTOCOL_VERSION,
};

use super::super::content_net::{self, ContentNet, Hit};
use super::addresses::mailboxes;
use super::lists::ExcludedLists;
use super::render::{
    has_text, message_timestamp, record_from_message_with_scheme, render_gmail, required_string,
};
use super::{GmailConfig, STREAM};

/// Labels never stored. Gmail's search leaves out mail in spam and the trash, but a thread it
/// lists can hold such a message beside the ones it matched.
const ALWAYS_EXCLUDED: [&str; 2] = ["SPAM", "TRASH"];
/// How long before the time its cursor names a listing asks from. Google's search can name a
/// message some minutes after its own date, so a listing from that time alone could step over
/// it; the cursor names the messages the listing saw in this overlap, so none is read twice.
pub(super) const OVERLAP: Duration = Duration::hours(1);
/// Threads a search page asks for: the most `search_threads` gives.
const SEARCH_PAGE_SIZE: u32 = 50;
/// The most messages `search_threads` lists of one thread.
const THREAD_LISTS: usize = 5;
/// Whether the search names the times it lists between in seconds since the epoch
/// (`after:<seconds>`), exact to the second, or else by date (`after:YYYY/MM/DD`), which Gmail
/// reads as a midnight ([`time_terms`]). Either way the listing keeps only the messages dated in
/// its span ([`collect`]), so the date form stays exact.
const SEARCH_IN_SECONDS: bool = true;

/// How much of a message `get_message` gives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Format {
    /// Its fields and its text, which Google converts from its HTML when it has no plain text.
    PlainText,
    /// Its fields, its text and its HTML.
    FullContent,
}

impl Format {
    /// Its name in `get_message`'s `messageFormat`.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::PlainText => "PLAIN_TEXT",
            Self::FullContent => "FULL_CONTENT",
        }
    }
}

/// What the source asks of Gmail's MCP server.
pub(super) trait GmailApi {
    /// One page of the threads `search_threads` finds for `query`, each with up to five of its
    /// messages in metadata alone (`THREAD_VIEW_METADATA_ONLY`), from `page_token` when it is not
    /// the first page.
    fn search_page(&self, query: &str, page_token: Option<&str>) -> Result<Value>;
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

    /// The messages of thread `id` in the `messageFormat` `format`, each naming the thread:
    /// Google's message schema gives a message's `threadId`, and one it leaves out is the thread
    /// asked for.
    fn get_thread(&self, id: &str, format: &str) -> Result<Vec<Value>> {
        let mut thread = self.mcp.call(
            "get_thread",
            json!({"threadId": id, "messageFormat": format}),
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
    fn search_page(&self, query: &str, page_token: Option<&str>) -> Result<Value> {
        let mut arguments = json!({
            "query": query,
            "view": "THREAD_VIEW_METADATA_ONLY",
            "pageSize": SEARCH_PAGE_SIZE
        });
        if let (Some(token), Some(fields)) = (page_token, arguments.as_object_mut()) {
            fields.insert("pageToken".to_owned(), Value::from(token));
        }
        self.mcp.call("search_threads", arguments)
    }

    fn thread_ids(&self, id: &str) -> Result<Vec<Value>> {
        self.get_thread(id, "METADATA_ONLY")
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
        self.get_thread(id, Format::PlainText.name())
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
/// listing saw in its overlap.
///
/// A cursor an earlier build wrote names no seen message: a history ID with the time beside it
/// (`<historyId>@<rfc3339>`), a sliced listing's (`[<began>/]<rfc3339>#<historyId>`) and a bare
/// time each give their time ([`cursor_time`]), so the listing reads the overlap before it again
/// and loses no mail between; a message of that hour may be stored once more, as a new version of
/// its pointer.
///
/// # Errors
///
/// Returns an error for a bare history ID, which an older build wrote: it names no time, and
/// Gmail's MCP tools keep no history to follow it from.
fn read_cursor(cursor: &str) -> Result<(DateTime<Utc>, BTreeSet<&str>)> {
    if let Some(seen) = SeenCursor::parse(cursor) {
        return Ok((seen.through, seen.seen));
    }
    let Some(through) = cursor_time(cursor) else {
        bail!(
            "Gmail history {cursor} can no longer be followed, and the cursor names no time through which this mailbox is stored; give it a time to list from with an [[ingest.rewind]] entry in ctx.toml, no later than the end of the window that set its cursor (ctx cursor show)"
        );
    };
    Ok((through, BTreeSet::new()))
}

/// Collects the messages of one fetch: the mail the search finds after the cursor's time, or the
/// backfill window's start, less [`OVERLAP`], up to the window end, or, when that is more than
/// [`MAX_SLICE_DAYS`] away, up to the end of one slice, which the cursor then names.
///
/// A listed message is a candidate when it is dated at or after that start and the cursor does
/// not name it as seen. A candidate that carries an excluded label is dropped by its labels; any
/// other is read with `get_message` ([`read_message`]) and stored unless the deployment withholds
/// it. One that arrived after the window end, or after the slice's, is neither stored nor seen,
/// so the next fetch, which lists from an hour before this one's end, reads it; one dated later
/// than any clock has reached is stored at the window end ([`skewed_warning`]). The cursor names
/// the end and every listed message, stored or dropped, dated within the hour before it.
fn collect<C: GmailApi + ?Sized>(
    api: &C,
    config: &GmailConfig,
    withheld: &Withheld,
    request: &FetchRequest,
    warnings: &mut Vec<Warning>,
) -> Result<Collected> {
    let (through, seen) = match request.cursors.get(STREAM) {
        Some(cursor) => read_cursor(cursor)?,
        None => (
            window_start(None, request.window_end, request.backfill_hours)?,
            BTreeSet::new(),
        ),
    };
    let from = through - OVERLAP;
    let end = slice_end(through, request.window_end);
    let sliced = end < request.window_end;
    let query = search_query(&config.query, from, sliced.then_some(end), &withheld.lists);
    let threads = search(api, &query)?;
    // Taken just after the listing is read, as the bound asks. A slice stores nothing after its
    // end, which comes before any clock.
    let believable = (!sliced).then(|| latest_believable(end));
    let excluded = Excluded {
        labels: excluded_labels(&config.query),
        withheld,
        scheme: &request.source.scheme,
    };
    let next_from = end - OVERLAP;
    let mut messages = Vec::new();
    let mut skewed = BTreeSet::new();
    let mut saw = BTreeSet::new();
    let mut gone = 0_usize;
    for listed in listed_messages(api, threads, from, &seen)? {
        let id = required_string(&listed, "id", "Gmail message")?;
        let date = listed_date(&listed);
        if date.is_some_and(|date| date < from) {
            continue;
        }
        let mut see = || {
            if date.is_none_or(|date| date >= next_from) {
                saw.insert(id.to_owned());
            }
        };
        if seen.contains(id) || has_label(&listed, &excluded.labels) {
            see();
            continue;
        }
        let Some(message) = read_message(api, id)? else {
            gone += 1;
            see();
            continue;
        };
        if excluded.message(&message)? {
            see();
            continue;
        }
        let arrived = message_timestamp(&message)?;
        if believable.is_some_and(|believable| arrived > believable) {
            warnings.push(skewed_warning(excluded.scheme, id, arrived, end));
            skewed.insert(id.to_owned());
        } else if arrived > end {
            continue;
        }
        see();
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

/// Every thread `search_threads` finds for `query`, from every page.
///
/// # Errors
///
/// Returns an error when a page fails, or when Google repeats a page token.
fn search<C: GmailApi + ?Sized>(api: &C, query: &str) -> Result<Vec<Value>> {
    let mut threads = Vec::new();
    let mut tokens: Vec<String> = Vec::new();
    loop {
        let mut page = api.search_page(query, tokens.last().map(String::as_str))?;
        if let Some(Value::Array(listed)) = page.get_mut("threads").map(Value::take) {
            threads.extend(listed);
        }
        let Some(next) = page
            .get("nextPageToken")
            .and_then(Value::as_str)
            .filter(|next| !next.is_empty())
        else {
            return Ok(threads);
        };
        if tokens.iter().any(|token| token == next) {
            bail!("Google's search_threads repeated page token {next:?}");
        }
        tokens.push(next.to_owned());
    }
}

/// The messages the search listed, each once, in the order it listed them: those each thread
/// lists, or, for a thread that holds more messages than it lists ([`holds_more`]) and whose
/// listed messages are all candidates, every message of it, which `get_thread` names. A thread
/// whose listing holds a message dated before the listing's start, or one already seen, lists
/// the newest of its mail, so what it does not list was read before.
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
        let all_candidates = !shown.is_empty()
            && shown.iter().all(|message| {
                listed_date(message).is_none_or(|date| date >= from)
                    && message
                        .get("id")
                        .and_then(Value::as_str)
                        .is_some_and(|id| !seen.contains(id))
            });
        let messages = if all_candidates && holds_more(&thread, shown.len()) {
            api.thread_ids(required_string(&thread, "id", "Gmail thread")?)?
        } else {
            shown
        };
        for message in messages {
            if ids.insert(required_string(&message, "id", "Gmail message")?.to_owned()) {
                listed.push(message);
            }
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
        .and_then(|date| DateTime::parse_from_rfc3339(date).ok())
        .map(|date| date.with_timezone(&Utc))
}

/// Message `id` as `get_message` gives it with its text (`PLAIN_TEXT`), or with its HTML too
/// (`FULL_CONTENT`) when that answer has no text, so the record can take the HTML's; `None` when
/// Gmail answers that the mailbox no longer holds it.
fn read_message<C: GmailApi + ?Sized>(api: &C, id: &str) -> Result<Option<Value>> {
    match api.message(id, Format::PlainText)? {
        Some(message) if has_text(&message) => Ok(Some(message)),
        Some(_) => api.message(id, Format::FullContent),
        None => Ok(None),
    }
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
    /// Mail from one of these mailing lists, which a fetch's search leaves out. A resolve cannot
    /// tell a message's list: Google's tools give no `List-Id`.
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
/// deployment withholds by its text or its addresses is no answer, as it is never fetched, so a
/// live resolve, the server's among them, stores and prints none of it. A resolve cannot tell a
/// message's list, which only a fetch's search leaves out.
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
            read_message(api, locator)?.into_iter().collect()
        };
        for message in &messages {
            if !withheld.withholds(message, scheme)? {
                records.push(record_from_message_with_scheme(message, scheme)?);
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
