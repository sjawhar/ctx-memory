//! Fixtures the Gmail source's unit tests share.

pub(super) use std::cell::RefCell;
pub(super) use std::collections::{BTreeMap, BTreeSet};

pub(super) use anyhow::bail;
pub(super) use chrono::{DateTime, Utc};
pub(super) use serde_json::json;

pub(super) use super::super::super::content_net::ContentNet;
pub(super) use super::super::super::{
    FetchRequest, ResolveRequest, StreamStatus, PROTOCOL_VERSION,
};
pub(super) use super::super::fetch::{time_terms, Format, GmailApi, McpGmailApi, Withheld};
pub(super) use super::super::lists::ExcludedLists;
pub(super) use super::super::render::required_string;
pub(super) use super::super::*;

/// The thread the fixture messages belong to.
pub(super) const THREAD: &str = "cccccccccccccccc";

/// A fake Gmail MCP server: its search, its messages and its threads, and every call the source
/// made of it, as `search <query>`, `thread ids <id>`, `message <id> <format>` and `thread <id>`.
#[derive(Default)]
pub(super) struct FakeGmailApi {
    pub(super) calls: RefCell<Vec<String>>,
    /// The threads the search finds, unless it searches for the excluded lists' mail.
    pub(super) found: Vec<Value>,
    /// The threads that hold the excluded lists' mail, each listing that mail alone. A search for
    /// the lists' mail, one whose query starts with a `list:` term or with the `{` that joins
    /// several, finds each of them that lists a message that came in a span its time terms name
    /// ([`spans_of`]).
    pub(super) list_found: Vec<Value>,
    /// When each message it names came, which is what Gmail searches by; any other came at the
    /// date it gives.
    pub(super) arrived: BTreeMap<String, DateTime<Utc>>,
    /// Each message as `get_message` gives it in either format, unless `full` names it.
    pub(super) messages: BTreeMap<String, Value>,
    /// The messages `get_message` gives otherwise with `FULL_CONTENT`.
    pub(super) full: BTreeMap<String, Value>,
    /// Each thread's messages, as `get_thread` gives them.
    pub(super) threads: BTreeMap<String, Vec<Value>>,
    /// The raw MIME message of each message it names; any other message it holds is given the
    /// headers its fields write ([`raw_of`]).
    pub(super) raw: BTreeMap<String, String>,
    /// The messages whose raw MIME message Google refuses, as it refuses one that is more than
    /// its body.
    pub(super) raw_refused: BTreeSet<String>,
}

impl FakeGmailApi {
    /// A mailbox whose search lists each of `messages` as a thread of its own, and whose one
    /// thread, [`THREAD`], a resolve reads, holds them all.
    pub(super) fn listing(messages: &[Value]) -> Result<Self> {
        let threads = messages
            .iter()
            .map(|message| {
                let id = required_string(message, "id", "test message")?;
                Ok(thread(&format!("thread-{id}"), 1, &[message]))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            found: threads,
            messages: by_id(messages)?,
            threads: BTreeMap::from([(THREAD.to_owned(), messages.to_vec())]),
            ..Self::default()
        })
    }

    /// The calls the source made, oldest first.
    pub(super) fn calls(&self) -> Vec<String> {
        self.calls.borrow().clone()
    }

    /// Message `id`, as `messages` or one of `threads` holds it.
    fn held(&self, id: &str) -> Option<&Value> {
        self.messages.get(id).or_else(|| {
            self.threads
                .values()
                .flatten()
                .find(|message| message.get("id").and_then(Value::as_str) == Some(id))
        })
    }
}

impl GmailApi for FakeGmailApi {
    fn search(&self, query: &str) -> Result<Vec<Value>> {
        self.calls.borrow_mut().push(format!("search {query}"));
        if !(query.starts_with("list:") || query.starts_with("{list:")) {
            return Ok(self.found.clone());
        }
        let spans = spans_of(query);
        Ok(self
            .list_found
            .iter()
            .filter(|thread| lists_mail_in(thread, &self.arrived, &spans))
            .cloned()
            .collect())
    }

    fn thread_ids(&self, id: &str) -> Result<Vec<Value>> {
        self.calls.borrow_mut().push(format!("thread ids {id}"));
        Ok(self
            .threads
            .get(id)
            .map(|messages| messages.iter().map(stub).collect())
            .unwrap_or_default())
    }

    fn message(&self, id: &str, format: Format) -> Result<Option<Value>> {
        self.calls
            .borrow_mut()
            .push(format!("message {id} {}", format.name()));
        let full = match format {
            Format::FullContent => self.full.get(id),
            Format::PlainText | Format::MetadataOnly => None,
        };
        // A message the mailbox does not hold is what Google answers `NOT_FOUND` for.
        Ok(full.or_else(|| self.messages.get(id)).cloned())
    }

    fn raw(&self, id: &str) -> Result<Option<String>> {
        self.calls.borrow_mut().push(format!("raw {id}"));
        if self.raw_refused.contains(id) {
            return Ok(None);
        }
        Ok(self
            .raw
            .get(id)
            .cloned()
            .or_else(|| self.held(id).map(raw_of)))
    }

    fn thread(&self, id: &str) -> Result<Vec<Value>> {
        self.calls.borrow_mut().push(format!("thread {id}"));
        Ok(self.threads.get(id).cloned().unwrap_or_default())
    }
}

/// The spans the time terms of a search name, in seconds since the epoch: each `after:` opens
/// one, which the `before:` after it closes, and one no `before:` closes runs on.
pub(super) fn spans_of(query: &str) -> Vec<(i64, Option<i64>)> {
    let mut spans: Vec<(i64, Option<i64>)> = Vec::new();
    for term in query.split(|c: char| c.is_whitespace() || "(){}".contains(c)) {
        if let Some(after) = term
            .strip_prefix("after:")
            .and_then(|seconds| seconds.parse::<i64>().ok())
        {
            spans.push((after, None));
        } else if let Some(before) = term
            .strip_prefix("before:")
            .and_then(|seconds| seconds.parse().ok())
        {
            if let Some(last) = spans.last_mut() {
                last.1 = Some(before);
            }
        }
    }
    spans
}

/// Whether `thread` lists a message that came in one of `spans` ([`spans_of`]), at the time
/// `arrived` gives it or else at its date, or `spans` names none.
fn lists_mail_in(
    thread: &Value,
    arrived: &BTreeMap<String, DateTime<Utc>>,
    spans: &[(i64, Option<i64>)],
) -> bool {
    spans.is_empty()
        || thread
            .get("messages")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|message| {
                let id = message.get("id").and_then(Value::as_str)?;
                arrived.get(id).map(DateTime::timestamp).or_else(|| {
                    let date = message.get("date").and_then(Value::as_str)?;
                    Some(DateTime::parse_from_rfc3339(date).ok()?.timestamp())
                })
            })
            .any(|at| {
                spans
                    .iter()
                    .any(|(after, before)| at >= *after && before.is_none_or(|before| at < before))
            })
}

/// The raw MIME message of `message`: the headers its fields write, `From`, `To`, `Cc`, `Bcc`,
/// `Subject` and `Date`, then its text.
pub(super) fn raw_of(message: &Value) -> String {
    raw_with(message, &[])
}

/// [`raw_of`] with the header lines `extra`, each `Name: value` as written, after those the
/// message's fields write.
pub(super) fn raw_with(message: &Value, extra: &[&str]) -> String {
    let text = |name: &str| {
        message
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let list = |name: &str| {
        message
            .get(name)
            .and_then(Value::as_array)
            .map_or_else(String::new, |values| {
                values
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
    };
    let mut raw = String::new();
    for (name, value) in [
        ("From", text("sender")),
        ("To", list("toRecipients")),
        ("Cc", list("ccRecipients")),
        ("Bcc", list("bccRecipients")),
        ("Subject", text("subject")),
        ("Date", text("date")),
    ] {
        if !value.is_empty() {
            raw.push_str(name);
            raw.push_str(": ");
            raw.push_str(&value);
            raw.push_str("\r\n");
        }
    }
    for line in extra {
        raw.push_str(line);
        raw.push_str("\r\n");
    }
    raw.push_str("\r\n");
    raw.push_str(&text("plaintextBody"));
    raw
}

/// `time`, RFC 3339, as a time.
pub(super) fn time(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
}

/// `time`, RFC 3339, in seconds since the epoch, as a search term names it.
pub(super) fn seconds(time: &str) -> Result<i64> {
    Ok(self::time(time)?.timestamp())
}

/// A message as Gmail's MCP tools give it with `PLAIN_TEXT`: received at `time`, from
/// `ada@example.org`, its subject its id and its text `body`.
pub(super) fn message(id: &str, time: &str, body: &str) -> Result<Value> {
    Ok(json!({
        "id": id,
        "threadId": THREAD,
        "internalDate": self::time(time)?.timestamp_millis().to_string(),
        "date": time,
        "subject": id,
        "sender": "ada@example.org",
        "toRecipients": ["grace@example.org"],
        "labelIds": ["INBOX"],
        "plaintextBody": body
    }))
}

/// `message` with `field` set to `value`.
pub(super) fn with(mut message: Value, field: &str, value: Value) -> Value {
    if let Some(fields) = message.as_object_mut() {
        fields.insert(field.to_owned(), value);
    }
    message
}

/// `message` without `field`.
pub(super) fn without(mut message: Value, field: &str) -> Value {
    if let Some(fields) = message.as_object_mut() {
        fields.remove(field);
    }
    message
}

/// What the search and `get_thread`'s `METADATA_ONLY` list of `message`: its id, date, labels
/// and addresses.
pub(super) fn stub(message: &Value) -> Value {
    let mut stub = json!({});
    for field in [
        "id",
        "date",
        "labelIds",
        "sender",
        "toRecipients",
        "ccRecipients",
        "bccRecipients",
        "addressDisplayNames",
    ] {
        if let (Some(value), Some(fields)) = (message.get(field), stub.as_object_mut()) {
            fields.insert(field.to_owned(), value.clone());
        }
    }
    stub
}

/// A thread the search lists: `id`, holding `count` messages, of which it lists `messages`.
pub(super) fn thread(id: &str, count: usize, messages: &[&Value]) -> Value {
    json!({
        "id": id,
        "messageCount": count,
        "messages": messages.iter().map(|message| stub(message)).collect::<Vec<_>>()
    })
}

/// `messages` by their ids.
pub(super) fn by_id(messages: &[Value]) -> Result<BTreeMap<String, Value>> {
    messages
        .iter()
        .map(|message| {
            Ok((
                required_string(message, "id", "test message")?.to_owned(),
                message.clone(),
            ))
        })
        .collect()
}

pub(super) fn fetch_request(cursor: Option<&str>) -> Result<FetchRequest> {
    let mut cursors = BTreeMap::new();
    if let Some(cursor) = cursor {
        cursors.insert(STREAM.to_owned(), cursor.to_owned());
    }
    Ok(FetchRequest {
        protocol: PROTOCOL_VERSION,
        source: crate::source::SourceRef {
            id: "gmail".to_owned(),
            kind: "gmail".to_owned(),
            scheme: "gmail".to_owned(),
        },
        config: json!({}),
        window_end: time("2026-10-25T18:00:00Z")?,
        backfill_hours: 24,
        cursors,
        discovered: Vec::new(),
        state_dir: std::env::temp_dir(),
        exclude: Vec::new(),
    })
}

pub(super) fn resolve_request(config: &Value, pointers: &[&str]) -> ResolveRequest {
    ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: crate::source::SourceRef {
            id: "gmail".to_owned(),
            kind: "gmail".to_owned(),
            scheme: "gmail".to_owned(),
        },
        config: config.clone(),
        pointers: pointers
            .iter()
            .map(|pointer| (*pointer).to_owned())
            .collect(),
        state_dir: std::env::temp_dir(),
    }
}

/// The mail the source withholds under `config`, read with no environment.
pub(super) fn withheld_by(config: &Value) -> Result<Withheld> {
    let config = parse_config(config)?;
    Ok(Withheld {
        lists: ExcludedLists::from_parts(&config.exclude_list_ids, None)?,
        net: ContentNet::build(&config.net_lists(), &|_| Ok(None))?,
    })
}

/// Runs a fetch with the request's configuration, `exclude_list_ids` and `exclude_keys` among
/// it, and no environment.
pub(super) fn run_fetch(api: &dyn GmailApi, request: &FetchRequest) -> Result<Vec<Message>> {
    let config = parse_config(&request.config)?;
    let withheld = withheld_by(&request.config)?;
    let mut messages = Vec::new();
    fetch_with_api(request, &config, &withheld, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

/// Runs a resolve of `pointers` under `config`, with no environment.
pub(super) fn run_resolve(
    api: &dyn GmailApi,
    config: &Value,
    pointers: &[&str],
) -> Result<Vec<Message>> {
    let mut output = Vec::new();
    resolve_with_api(
        &resolve_request(config, pointers),
        &withheld_by(config)?,
        api,
        &mut |message| {
            output.push(message);
            Ok(())
        },
    )?;
    Ok(output)
}

pub(super) fn pointers(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) => Some(record.pointer.clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn records(messages: &[Message]) -> Vec<crate::record::Record> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn stream_end(messages: &[Message]) -> Option<(StreamStatus, Option<String>)> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { status, cursor, .. } => Some((*status, cursor.clone())),
        _ => None,
    })
}

/// The error the stream ended with, if it ended with one.
pub(super) fn stream_error(messages: &[Message]) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { error, .. } => error.clone(),
        _ => None,
    })
}

/// Whether the stream's end says it stopped before it read to the window end.
pub(super) fn stopped(messages: &[Message]) -> Option<bool> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { stopped, .. } => Some(*stopped),
        _ => None,
    })
}

pub(super) fn warnings(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect()
}

/// What each path that reads a message stores of `messages` under `config`: a fetch's listing,
/// a resolve of each message, and a resolve of their thread.
pub(super) fn stored_on_each_path(
    config: &Value,
    messages: &[Value],
) -> Result<Vec<(&'static str, Vec<String>)>> {
    stored_on_each_path_of(config, &FakeGmailApi::listing(messages)?, messages)
}

/// [`stored_on_each_path`] of the mailbox `api`, whose listing lists `messages`.
pub(super) fn stored_on_each_path_of(
    config: &Value,
    api: &FakeGmailApi,
    messages: &[Value],
) -> Result<Vec<(&'static str, Vec<String>)>> {
    let mut request = fetch_request(None)?;
    request.config = config.clone();
    let fetched = run_fetch(api, &request)?;
    assert!(
        matches!(stream_end(&fetched), Some((StreamStatus::Ok, Some(_)))),
        "listing: {:?}",
        stream_end(&fetched)
    );
    let ids = messages
        .iter()
        .map(|message| {
            required_string(message, "id", "test message").map(|id| format!("gmail:{id}"))
        })
        .collect::<Result<Vec<_>>>()?;
    let ids = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let thread = format!("gmail:thread/{THREAD}");
    Ok(vec![
        ("listing", pointers(&fetched)),
        ("resolve", pointers(&run_resolve(api, config, &ids)?)),
        (
            "thread resolve",
            pointers(&run_resolve(api, config, &[&thread])?),
        ),
    ])
}

/// Asserts that every path stores exactly `want` of the messages.
pub(super) fn assert_each_path_stores(stored: &[(&str, Vec<String>)], want: &[&str], case: &str) {
    let mut want = want
        .iter()
        .map(|id| format!("gmail:{id}"))
        .collect::<Vec<_>>();
    want.sort();
    for (path, pointers) in stored {
        let mut got = pointers.clone();
        got.sort();
        got.dedup();
        assert_eq!(got, want, "{case}: {path}");
    }
}
