//! Finding a mailbox's new mail and resolving its messages through Gmail's MCP server.

use std::collections::{BTreeMap, BTreeSet};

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
use super::headers;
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
/// The most spans of time one search names. Gmail's search finds nothing, and says no error, for
/// a query of too many terms: on 2026-12-28 one of 64 time terms found its mail, as did one of 40
/// beside 30 `list:` terms, and one of 80 found none. This many spans, 30 terms, stay well under
/// that beside a group of lists ([`ExcludedLists::any_terms`]).
const SEARCH_SPANS: usize = 15;
/// How far from its date mail is looked for where a search must find what is dated in a span.
/// Gmail searches by the time a message came: most came within two minutes of their dates
/// (measured on 2026-12-28), one a moderator or a mail server held came hours after, and one a
/// wrong clock or time zone dated came before. One further off than this is not found.
const MAIL_DELAY: Duration = Duration::days(1);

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
    /// message's id, date and labels among it; none when the mailbox does not hold the thread.
    fn thread_ids(&self, id: &str) -> Result<Vec<Value>>;
    /// Message `id` in `format`, or `None` when Gmail answers that the mailbox does not hold it.
    fn message(&self, id: &str, format: Format) -> Result<Option<Value>>;
    /// The raw MIME text of message `id` (`get_message`, `RAW`), the one answer of Google's tools
    /// that holds every header; `None` when Gmail refuses it: it does of a message that is more
    /// than its body, such as one with an attachment, an inline image or an invitation, of a
    /// large one, and of one the mailbox does not hold. An answer without the text is an empty
    /// one, which reads as no message.
    fn raw(&self, id: &str) -> Result<Option<String>>;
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

    /// The arguments of `get_thread` for thread `id` in `format`.
    fn thread_arguments(id: &str, format: Format) -> Value {
        json!({"threadId": id, "messageFormat": format.name()})
    }

    /// The messages of `thread`, `get_thread`'s answer for thread `id`, each naming the thread:
    /// Google's message schema gives a message's `threadId`, and one it leaves out is the thread
    /// asked for.
    fn thread_messages(id: &str, mut thread: Value) -> Vec<Value> {
        let Some(Value::Array(mut messages)) = thread.get_mut("messages").map(Value::take) else {
            return Vec::new();
        };
        for message in &mut messages {
            if let Some(fields) = message.as_object_mut() {
                fields.entry("threadId").or_insert_with(|| Value::from(id));
            }
        }
        messages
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
        let answer = self
            .mcp
            .call_unless_refused(
                "get_thread",
                Self::thread_arguments(id, Format::MetadataOnly),
                not_found,
            )
            .with_context(|| format!("reading the messages of Gmail thread {id}"))?;
        Ok(answer
            .ok()
            .map_or_else(Vec::new, |thread| Self::thread_messages(id, thread)))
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

    fn raw(&self, id: &str) -> Result<Option<String>> {
        let answer = self
            .mcp
            .call_unless_refused(
                "get_message",
                json!({"messageId": id, "messageFormat": "RAW"}),
                |error| not_found(error) || error.status() == Some("INVALID_ARGUMENT"),
            )
            .with_context(|| format!("reading the headers of Gmail message {id}"))?;
        Ok(answer.ok().map(
            |mut message| match message.get_mut("raw").map(Value::take) {
                Some(Value::String(raw)) => raw,
                _ => String::new(),
            },
        ))
    }

    fn thread(&self, id: &str) -> Result<Vec<Value>> {
        let thread = self
            .mcp
            .call("get_thread", Self::thread_arguments(id, Format::PlainText))?;
        Ok(Self::thread_messages(id, thread))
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
/// A listed message is a candidate when it is dated at or after that start, the cursor does not
/// name it as seen and its labels do not drop it. One dated after a slice's end is not, and nor
/// is one dated after the window end at a time a clock has reached: such a message is neither
/// withheld, stored nor seen, so the next fetch, which lists from an hour before this one's end,
/// judges it. One dated after the window end and later than any clock has reached
/// ([`latest_believable`]) is a candidate, its date taken for a wrong clock's. While a list is
/// excluded and a candidate is left to read, the threads that hold the lists' mail are searched
/// for ([`Withheld::list_threads`]), and every candidate of such a thread, a wrong clock's
/// included, is withheld unread. Any other is read with `get_message` ([`read_message`]) and
/// stored unless the deployment withholds it. One that arrived after the
/// window end, or after the slice's, is neither stored nor seen, so the next fetch reads it; one
/// dated later than any clock has reached is stored at the window end ([`skewed_warning`]). The
/// cursor names the end and every listed message, stored or dropped, dated within the hour
/// before it.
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
    // Mail dated in the slice can come after its end; what is dated after it is left below.
    let before = sliced.then(|| end + MAIL_DELAY);
    let query = search_query(&config.query, from, before, &withheld.lists);
    let threads = api.search(&query)?;
    // Taken just after the listing is read, as the bound asks. A slice stores nothing after its
    // end, which comes before any clock.
    let believable = (!sliced).then(|| latest_believable(end));
    let labels = excluded_labels(&config.query);
    let scheme = &request.source.scheme;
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
        if seen.contains(id) || has_label(&listed, &labels) {
            see(id, date);
            continue;
        }
        // Mail dated after a slice's end, or after the window end at a time a clock has reached,
        // is the next fetch's to judge, by that fetch's own search for the lists' threads;
        // withheld here, it would be seen. A slice has no clock bound (`believable` is `None`).
        if date.is_some_and(|date| date > end && believable.is_none_or(|latest| date <= latest)) {
            continue;
        }
        candidates.push(listed);
    }
    // Only a fetch with mail to read searches for the lists' threads, so one with nothing new
    // makes its one search alone.
    let list_threads = if candidates.is_empty() {
        BTreeMap::new()
    } else {
        withheld.list_threads(api, from, before, &candidates)?
    };
    let mut messages = Vec::new();
    let mut skewed = BTreeSet::new();
    let mut gone = 0_usize;
    let mut unread = Vec::new();
    for listed in candidates {
        let id = required_string(&listed, "id", "Gmail message")?;
        let date = listed_date(&listed);
        if let Some(hit) = withheld_by_list(&listed, &list_threads, scheme)? {
            unread.push((id.to_owned(), hit));
            see(id, date);
            continue;
        }
        let Some(message) = read_message(api, id)? else {
            gone += 1;
            see(id, date);
            continue;
        };
        if has_label(&message, &labels) {
            see(id, date);
            continue;
        }
        if let Some(hit) = withheld.withholds(api, &message, scheme)? {
            unread.push((id.to_owned(), hit));
            see(id, date);
            continue;
        }
        let arrived = message_timestamp(&message)?;
        if believable.is_some_and(|believable| arrived > believable) {
            warnings.push(skewed_warning(scheme, id, arrived, end));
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
    warnings.extend(unread_warnings(scheme, &unread));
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
/// query, the time terms ([`time_terms`]), and the `-list:` terms of the excluded lists
/// ([`ExcludedLists::terms`]).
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
        // An answer that names none, such as for a thread deleted since the search, leaves those
        // the search listed.
        let messages = Some(shown.len())
            .filter(|shown| all_candidates && holds_more(&thread, *shown))
            .map(|_| api.thread_ids(thread_id))
            .transpose()?
            .filter(|whole| !whole.is_empty())
            .unwrap_or(shown);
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

/// The warnings for those of `withheld`, messages by their ids and why each was withheld, that no
/// exclusion names but could not be checked for one: one that names each, since no later fetch
/// searches for it, and a last one that counts them.
fn unread_warnings(scheme: &str, withheld: &[(String, Hit)]) -> Vec<Warning> {
    let mut warnings = Vec::new();
    let [mut threads, mut headers, mut refused] = [0_usize; 3];
    for (id, hit) in withheld {
        let why = match hit {
            Hit::HeadersUnread { refused: true } => {
                headers += 1;
                refused += 1;
                "RAW refused; headers beyond From/To/Cc/Bcc unread"
            }
            Hit::HeadersUnread { refused: false } => {
                headers += 1;
                "RAW answer is no message; headers beyond From/To/Cc/Bcc unread"
            }
            Hit::ThreadUnread => {
                threads += 1;
                "its thread's messages or their dates unread, so not checked for a list's mail"
            }
            _ => continue,
        };
        warnings.push(Warning::about(
            format!("{scheme}:{id}"),
            format!("Gmail message {id} was withheld: exclusions set; {why}"),
        ));
    }
    if !warnings.is_empty() {
        warnings.push(Warning::new(format!(
            "{} message(s) were withheld because an exclusion could not be checked: {threads} for their threads and {headers} for their headers, whose raw text Google refused for {refused}; a warning names each, for a resolve to take once it can be checked",
            warnings.len()
        )));
    }
    warnings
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
    /// Mail of a thread that holds mail of one of these mailing lists. Google's tools give a
    /// message's `List-Id` only among its raw text's headers, and refuse that of many, so its
    /// search tells the lists' mail: a fetch's leaves it out with `-list:` terms, and the threads
    /// that hold it are searched for ([`Withheld::list_threads`], [`Withheld::threads_of_lists`]).
    pub(super) lists: ExcludedLists,
    /// Mail whose text names one of these keys, or that one of these addresses takes part in.
    pub(super) net: ContentNet,
}

impl Withheld {
    /// Why `message`, as Gmail's MCP tools give it, is never stored, if it is not: an excluded
    /// address is its sender's or a recipient's, read as [`Withheld::names_an_address`] reads
    /// them; it names an excluded key, term or repository in any string Google gives (its
    /// subject, text, HTML, snippet and its attachments' file names among them) or in the text
    /// its record would store; or, while an address is excluded, its full headers name one, or
    /// one of the lists ([`Withheld::hit_in_headers`]), or cannot be read
    /// ([`Hit::HeadersUnread`]). No attachment is read: Google's tools give none.
    fn hit<C: GmailApi + ?Sized>(&self, api: &C, message: &Value) -> Result<Option<Hit>> {
        if self.net.is_empty() {
            return Ok(None);
        }
        if self.names_an_address(message) {
            return Ok(Some(Hit::Address));
        }
        let hit = self
            .net
            .hit_in_value(message)
            .or_else(|| self.net.hit_in(&render_gmail(message)));
        if hit.is_some() || !self.net.has_addresses() {
            return Ok(hit);
        }
        let Some(raw) = api.raw(required_string(message, "id", "Gmail message")?)? else {
            return Ok(Some(Hit::HeadersUnread { refused: true }));
        };
        Ok(
            headers::read(&raw).map_or(Some(Hit::HeadersUnread { refused: false }), |headers| {
                self.hit_in_headers(&headers)
            }),
        )
    }

    /// Why a message with these headers, each its name and value, is never stored: an excluded
    /// address is in one that names who takes part in it ([`headers::names_people`]) or in its
    /// `List-Id`, or that `List-Id` is an excluded list's or the list of an excluded address.
    fn hit_in_headers(&self, headers: &[(String, String)]) -> Option<Hit> {
        headers.iter().find_map(|(name, value)| {
            let of_a_list = name.eq_ignore_ascii_case("List-Id");
            if of_a_list {
                let id = headers::list_id(value);
                if self.lists.contains(&id) {
                    return Some(Hit::ListId);
                }
                if self.net.names_list(&id) {
                    return Some(Hit::Address);
                }
            }
            ((of_a_list || headers::names_people(name)) && self.is_named_in(value))
                .then_some(Hit::Address)
        })
    }

    /// Whether an excluded address takes part in `message`: its sender or a recipient, each
    /// written as a header names its mailbox, with the name the message gives it
    /// ([`super::mailbox`]), and read as [`Withheld::is_named_in`] reads a header, so a name that
    /// carries an address (`'ada@example.com' via Synth`) still names it.
    fn names_an_address(&self, message: &Value) -> bool {
        super::ADDRESS_HEADERS
            .iter()
            .flat_map(|name| super::headers(message, name))
            .any(|address| self.is_named_in(&super::mailbox(message, address)))
    }

    /// Whether `value`, the value of an address header, names an excluded address: as a
    /// mailbox's address or in a display name or comment, the value read as a mailbox list
    /// ([`mailboxes`]), or anywhere in what is written, so a value too malformed to parse still
    /// names it.
    fn is_named_in(&self, value: &str) -> bool {
        if self.net.names_address(value) {
            return true;
        }
        let read = mailboxes(value);
        read.addresses
            .iter()
            .any(|address| self.net.is_excluded_address(address))
            || self.net.names_address(&read.display)
    }

    /// [`Withheld::hit`], logged by `scheme`'s pointer of the message when it withholds it
    /// ([`content_net::withheld`]).
    fn withholds<C: GmailApi + ?Sized>(
        &self,
        api: &C,
        message: &Value,
        scheme: &str,
    ) -> Result<Option<Hit>> {
        let hit = self.hit(api, message)?;
        if let Some(hit) = &hit {
            let pointer = format!(
                "{scheme}:{}",
                required_string(message, "id", "Gmail message")?
            );
            content_net::withheld(hit, &pointer);
        }
        Ok(hit)
    }

    /// Why each thread of a fetch's `candidates` is withheld, if it is, by its id: those that one
    /// search finds with an excluded list's mail that came in the fetch's own span, `from` and up
    /// to `before` when it is given, and those of the others that [`Withheld::threads_of_lists`]
    /// names.
    ///
    /// A thread a fetch's search finds can hold such mail beside the message the search matched,
    /// which is not of the list, such as a person's direct reply to GitHub's notification mail,
    /// however long ago the notification came. A fetch withholds each candidate of a thread this
    /// names ([`withheld_by_list`]). No call is made while no list is excluded.
    fn list_threads<C: GmailApi + ?Sized>(
        &self,
        api: &C,
        from: DateTime<Utc>,
        before: Option<DateTime<Utc>>,
        candidates: &[Value],
    ) -> Result<BTreeMap<String, Hit>> {
        if self.lists.is_empty() {
            return Ok(BTreeMap::new());
        }
        let found = self.search_lists(api, &time_terms(SEARCH_IN_SECONDS, from, before))?;
        let others = thread_ids_of(candidates)?
            .difference(&found)
            .cloned()
            .collect::<BTreeSet<_>>();
        let mut held = self.threads_of_lists(api, &others)?;
        held.extend(found.into_iter().map(|thread| (thread, Hit::ListId)));
        Ok(held)
    }

    /// Why each of `threads` is withheld, if it is, by its id: `get_thread` names each thread's
    /// messages with their dates, and a search for the lists' mail that came around those dates
    /// ([`spans_around`]) names those that hold it ([`Hit::ListId`]). A thread with a message
    /// Gmail gives no date of, or that it names no message of, is withheld too, since nothing
    /// says it holds none ([`Hit::ThreadUnread`]). No call is made while no list is excluded.
    fn threads_of_lists<C: GmailApi + ?Sized>(
        &self,
        api: &C,
        threads: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Hit>> {
        let mut held = BTreeMap::new();
        if self.lists.is_empty() {
            return Ok(held);
        }
        let mut dates = Vec::new();
        for thread in threads {
            let given = api
                .thread_ids(thread)?
                .iter()
                .map(listed_date)
                .collect::<Option<Vec<_>>>()
                .filter(|given| !given.is_empty());
            match given {
                Some(given) => dates.extend(given),
                None => {
                    held.insert(thread.clone(), Hit::ThreadUnread);
                }
            }
        }
        for spans in spans_around(dates).chunks(SEARCH_SPANS) {
            let terms = spans
                .iter()
                .map(|(from, before)| {
                    format!("({})", time_terms(SEARCH_IN_SECONDS, *from, Some(*before)))
                })
                .collect::<Vec<_>>()
                .join(" ");
            let found = self.search_lists(api, &format!("{{{terms}}}"))?;
            held.extend(
                found
                    .intersection(threads)
                    .map(|thread| (thread.clone(), Hit::ListId)),
            );
        }
        Ok(held)
    }

    /// The threads that hold mail of an excluded list of the times `times` names, by their ids:
    /// every page of a search for each group of the lists ([`ExcludedLists::any_terms`]) with
    /// `in:anywhere`. Gmail's search leaves out the trash and spam unless that asks for them,
    /// and a list's mail there, such as a notification deleted once read, still marks its thread.
    fn search_lists<C: GmailApi + ?Sized>(&self, api: &C, times: &str) -> Result<BTreeSet<String>> {
        let mut found = BTreeSet::new();
        for term in self.lists.any_terms() {
            for thread in api.search(&format!("{term} in:anywhere {times}"))? {
                found.insert(required_string(&thread, "id", "Gmail thread")?.to_owned());
            }
        }
        Ok(found)
    }
}

/// The threads of `messages`, by their ids.
fn thread_ids_of(messages: &[Value]) -> Result<BTreeSet<String>> {
    messages
        .iter()
        .map(|message| required_string(message, "threadId", "Gmail message").map(str::to_owned))
        .collect()
}

/// The spans in which mail of `dates` is looked for by the time it came, [`MAIL_DELAY`] either
/// side of each date, those that meet joined.
fn spans_around(mut dates: Vec<DateTime<Utc>>) -> Vec<(DateTime<Utc>, DateTime<Utc>)> {
    dates.sort_unstable();
    let mut spans: Vec<(DateTime<Utc>, DateTime<Utc>)> = Vec::new();
    for date in dates {
        let (from, before) = (date - MAIL_DELAY, date + MAIL_DELAY);
        match spans.last_mut() {
            Some(last) if from <= last.1 => last.1 = before,
            _ => spans.push((from, before)),
        }
    }
    spans
}

/// Why `message` is withheld for its thread, if it is, as `threads` says of each thread
/// ([`Withheld::list_threads`], [`Withheld::threads_of_lists`]), logged by `scheme`'s pointer of
/// the message when it is ([`content_net::withheld`]).
fn withheld_by_list(
    message: &Value,
    threads: &BTreeMap<String, Hit>,
    scheme: &str,
) -> Result<Option<Hit>> {
    let hit = message
        .get("threadId")
        .and_then(Value::as_str)
        .and_then(|thread| threads.get(thread));
    if let Some(hit) = hit {
        let pointer = format!(
            "{scheme}:{}",
            required_string(message, "id", "Gmail message")?
        );
        content_net::withheld(hit, &pointer);
    }
    Ok(hit.cloned())
}

/// Whether `message` carries one of `labels` ([`excluded_labels`]).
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
/// among them, stores and prints none of it: a message whose text or addresses the content net
/// names, or whose headers could not be read for an address, and every message of a thread that
/// holds an excluded list's mail ([`Withheld::threads_of_lists`]). A message whose `PLAIN_TEXT`
/// answer holds no text, as `get_thread` gives a message that is HTML alone, is read again with
/// its HTML ([`with_html`]), as a fetch reads it.
pub(super) fn resolve_with_api<C: GmailApi + ?Sized>(
    request: &ResolveRequest,
    withheld: &Withheld,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let scheme = &request.source.scheme;
    let mut messages = Vec::new();
    for pointer in &request.pointers {
        let Some(locator) = pointer
            .strip_prefix(scheme.as_str())
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            continue;
        };
        if let Some(id) = locator.strip_prefix("thread/") {
            if !id.is_empty() {
                messages.extend(api.thread(id)?);
            }
        } else if !locator.is_empty() {
            messages.extend(api.message(locator, Format::PlainText)?);
        }
    }
    let list_threads = if withheld.lists.is_empty() {
        BTreeMap::new()
    } else {
        withheld.threads_of_lists(api, &thread_ids_of(&messages)?)?
    };
    let mut records = Vec::new();
    for message in messages {
        if withheld_by_list(&message, &list_threads, scheme)?.is_some() {
            continue;
        }
        let Some(message) = with_html(api, message)? else {
            continue;
        };
        if withheld.withholds(api, &message, scheme)?.is_none() {
            records.push(record_from_message_with_scheme(&message, scheme)?);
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
