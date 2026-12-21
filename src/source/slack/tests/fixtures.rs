//! Unit tests for the Slack source.

#[path = "../../../../tests/support/fake_http.rs"]
pub(super) mod http;

pub(super) use std::cell::{Cell, RefCell};
pub(super) use std::collections::{BTreeMap, BTreeSet};
pub(super) use std::io::{BufRead as _, BufReader, Write as _};
pub(super) use std::net::TcpListener;
pub(super) use std::path::Path;
pub(super) use std::sync::atomic::{AtomicUsize, Ordering};
pub(super) use std::sync::{Arc, Mutex};
pub(super) use std::thread::JoinHandle;

pub(super) use anyhow::{anyhow, bail, Context as _, Result};
pub(super) use chrono::{DateTime, Duration, SecondsFormat, Utc};
pub(super) use serde_json::{json, Value};

pub(super) use super::super::super::content_net::ContentNet;
pub(super) use super::super::super::{
    DiscoveredStream, FetchRequest, Op, ResolveRequest, SourceRef, StreamStatus, PROTOCOL_VERSION,
};
pub(super) use super::super::auth::Authenticator;
pub(super) use super::super::fetch::{
    discover_streams, fetch_pipeline, fetch_with_api, flag, is_conversation_id, read_thread_index,
    resolve_with_api, update_thread_activity, write_thread_index, HistoryPage, SlackApi,
    ThreadIndex, ARCHIVE_INDEX_FILE, THREAD_INDEX_FILE,
};
pub(super) use super::super::records::{
    message_timestamp, record_from_message, served_text, slack_timestamp,
};
pub(super) use super::super::{
    emit_resolve_hello, parse_config, run_fetch, Message, PrivateChannels, Request, SlackSource,
    Source,
};
pub(super) use crate::api::slack::{
    AppCredential, AppKind, ClaudeCodeCredential, SlackCredential, SlackFailure,
};
pub(super) use crate::record::Record;

pub(super) type RecordingApi = (String, Arc<Mutex<Vec<String>>>, JoinHandle<Result<()>>);

pub(super) static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

pub(super) fn fake_http_api(responses: Vec<String>) -> Result<RecordingApi> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let requests = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&requests);
    let server = std::thread::spawn(move || -> Result<()> {
        for body in responses {
            let (mut stream, _) = listener.accept()?;
            let mut request = BufReader::new(stream.try_clone()?);
            let mut first_line = String::new();
            request.read_line(&mut first_line)?;
            captured
                .lock()
                .map_err(|error| anyhow!("locking requests: {error}"))?
                .push(first_line);
            loop {
                let mut line = String::new();
                let bytes_read = request.read_line(&mut line)?;
                if bytes_read == 0 || line == "\r\n" {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes())?;
        }
        Ok(())
    });
    Ok((format!("http://{address}"), requests, server))
}

/// How many messages a page of the fake's history holds: Slack's largest, 999, unless a test
/// sets fewer.
#[derive(Clone, Copy, Debug)]
pub(super) struct PageSize(pub(super) usize);

impl Default for PageSize {
    fn default() -> Self {
        Self(999)
    }
}

#[derive(Clone, Default)]
pub(super) struct FakeSlackApi {
    pub(super) channels: BTreeMap<String, Value>,
    /// Each channel's messages. `history` answers with those inside its inclusive
    /// `oldest..=latest` range, as `conversations.history` does with `inclusive=true`: newest
    /// first, in pages of `history_page` unless `planned_pages` is set.
    pub(super) histories: BTreeMap<String, Vec<Value>>,
    pub(super) history_page: PageSize,
    /// When set, the page sizes of each `history` call by its exact `latest`, first page first,
    /// the last size repeated; a call with any other `latest` fails, so a test notices a request
    /// it did not plan. Slack can fill one request's pages short, or answer a page with no
    /// messages and a next cursor.
    pub(super) planned_pages: Option<BTreeMap<DateTime<Utc>, Vec<PageSize>>>,
    /// The `latest` and length of each page delivered under `planned_pages`, in order.
    pub(super) delivered_pages: RefCell<Vec<(DateTime<Utc>, usize)>>,
    pub(super) replies_by_thread: BTreeMap<(String, String), Vec<Value>>,
    pub(super) users: BTreeMap<String, Option<Value>>,
    /// Users whose `users.info` call fails, with the Slack error it fails with.
    pub(super) user_errors: BTreeMap<String, String>,
    /// Every user the fetch or resolve asked `users.info` about, in order.
    pub(super) user_calls: RefCell<Vec<String>>,
    /// Channels whose `conversations.info` call fails, with the Slack error it fails with.
    pub(super) channel_errors: BTreeMap<String, String>,
    pub(super) history_errors: BTreeMap<String, String>,
    /// Every channel the fetch or resolve asked `conversations.info` about, in order.
    pub(super) channel_calls: RefCell<Vec<String>>,
    pub(super) reply_calls: RefCell<Vec<(String, String)>>,
    pub(super) conversations: Vec<Value>,
    /// The `types` each `conversations.list` call asked for, in order.
    pub(super) list_types: RefCell<Vec<String>>,
    /// When set, `conversations.list` fails with this Slack error.
    pub(super) list_error: Option<String>,
    /// When set, `history` overwrites this file with text that is not JSON, as a damaged
    /// file or another writer would leave it for the thread index's merge read.
    pub(super) corrupt_index: Option<std::path::PathBuf>,
    /// Every history call the fetch made.
    pub(super) history_calls: RefCell<Vec<HistoryCall>>,
    /// How many history pages the fetch read, over every call.
    pub(super) history_pages: Cell<usize>,
}

/// One `history` call: the channel, and its `oldest` and `latest` bounds.
pub(super) type HistoryCall = (String, DateTime<Utc>, DateTime<Utc>);

impl SlackApi for FakeSlackApi {
    fn history(
        &self,
        channel: &str,
        oldest: DateTime<Utc>,
        latest: DateTime<Utc>,
        page: &mut HistoryPage<'_>,
    ) -> Result<()> {
        self.history_calls
            .borrow_mut()
            .push((channel.to_owned(), oldest, latest));
        if let Some(error) = self.history_errors.get(channel) {
            return Err(SlackFailure::new("conversations.history", error).into());
        }
        if let Some(path) = &self.corrupt_index {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(path, "not json")?;
        }
        let mut found = Vec::new();
        for message in self.histories.get(channel).into_iter().flatten() {
            let sent = slack_timestamp(message_timestamp(message)?)?;
            if sent >= oldest && sent <= latest {
                found.push((sent, message.clone()));
            }
        }
        found.sort_by(|(left, _), (right, _)| right.cmp(left));
        let schedule: &[PageSize] = match &self.planned_pages {
            Some(planned) => planned
                .get(&latest)
                .with_context(|| format!("an unplanned history request ending at {latest}"))?,
            None => &[],
        };
        let mut rest = found.as_slice();
        let mut index = 0;
        // Slack answers a range with no messages with one empty page.
        loop {
            let PageSize(size) = schedule
                .get(index)
                .or(schedule.last())
                .copied()
                .unwrap_or(self.history_page);
            if size == 0 && index + 1 >= schedule.len() {
                bail!("the page size Slack repeats holds at least one message");
            }
            let (chunk, later) = rest.split_at(size.min(rest.len()));
            if self.planned_pages.is_some() {
                self.delivered_pages
                    .borrow_mut()
                    .push((latest, chunk.len()));
            }
            self.history_pages.set(self.history_pages.get() + 1);
            let messages = chunk.iter().map(|(_, message)| message.clone()).collect();
            if page(messages)?.is_break() || later.is_empty() {
                break;
            }
            rest = later;
            index += 1;
        }
        Ok(())
    }

    fn thread_messages(&self, channel: &str, thread_ts: &str) -> Result<Vec<Value>> {
        self.reply_calls
            .borrow_mut()
            .push((channel.to_owned(), thread_ts.to_owned()));
        Ok(self
            .replies_by_thread
            .get(&(channel.to_owned(), thread_ts.to_owned()))
            .cloned()
            .unwrap_or_default())
    }

    fn channel_info(&self, channel: &str) -> Result<Value> {
        self.channel_calls.borrow_mut().push(channel.to_owned());
        if let Some(error) = self.channel_errors.get(channel) {
            return Err(SlackFailure::new("conversations.info", error).into());
        }
        Ok(self
            .channels
            .get(channel)
            .cloned()
            .unwrap_or_else(|| json!({"name": "general"})))
    }

    fn user_info(&self, user: &str) -> Result<Option<Value>> {
        self.user_calls.borrow_mut().push(user.to_owned());
        if let Some(error) = self.user_errors.get(user) {
            return Err(SlackFailure::new("users.info", error).into());
        }
        Ok(self.users.get(user).cloned().flatten())
    }

    fn list_conversations(&self, types: &str) -> Result<Vec<Value>> {
        self.list_types.borrow_mut().push(types.to_owned());
        if let Some(error) = &self.list_error {
            return Err(SlackFailure::new("conversations.list", error).into());
        }
        let wanted: Vec<&str> = types.split(',').collect();
        Ok(self
            .conversations
            .iter()
            .filter(|conversation| wanted.contains(&conversation_type(conversation)))
            .cloned()
            .collect())
    }
}

/// A thread as `conversations.replies` answers it: the parent, then each reply in order.
pub(super) fn thread<S: AsRef<str>>(parent: &str, replies: &[S]) -> Vec<Value> {
    let mut messages = Vec::with_capacity(replies.len() + 1);
    messages.push(json!({"ts": parent, "text": "parent"}));
    for reply in replies {
        messages.push(json!({"ts": reply.as_ref(), "thread_ts": parent, "text": "reply"}));
    }
    messages
}

/// Which `conversations.list` type a conversation is, as Slack's `types` filter names them:
/// Slack answers with a conversation only when the call asks for its type.
fn conversation_type(conversation: &Value) -> &'static str {
    if flag(conversation, "is_im") {
        "im"
    } else if flag(conversation, "is_mpim") {
        "mpim"
    } else if flag(conversation, "is_private") {
        "private_channel"
    } else {
        "public_channel"
    }
}

#[test]
fn scratch_is_removed_on_return_error_and_unwind() -> Result<()> {
    let root = scratch("cleanup-return")?;
    let path = root.to_path_buf();
    std::fs::write(root.join("file"), "fixture")?;
    assert!(path.join("file").exists());
    drop(root);
    assert!(!path.exists());

    let root = scratch("cleanup-error")?;
    let path = root.to_path_buf();
    assert!(path.is_dir());
    let result: Result<()> = (|| {
        let _root = root;
        bail!("fixture error")
    })();
    assert!(result.is_err());
    assert!(!path.exists());

    let root = scratch("cleanup-unwind")?;
    let path = root.to_path_buf();
    assert!(path.is_dir());
    let result = std::panic::catch_unwind(|| {
        let _root = root;
        std::panic::resume_unwind(Box::new("fixture panic"));
    });
    assert!(result.is_err());
    assert!(!path.exists());
    Ok(())
}

pub(super) struct Scratch(std::path::PathBuf);

impl std::ops::Deref for Scratch {
    type Target = std::path::PathBuf;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("failed to remove {}: {error}", self.0.display());
            }
        }
    }
}

pub(super) fn scratch(label: &str) -> Result<Scratch> {
    let sequence = NEXT_DIR.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "ctx-memory-slack-{label}-{}-{sequence}",
        std::process::id()
    ));
    std::fs::create_dir(&path).with_context(|| format!("creating {}", path.display()))?;
    Ok(Scratch(path))
}

pub(super) fn at(value: &str) -> Result<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(value)
        .map(|timestamp| timestamp.with_timezone(&Utc))
        .with_context(|| format!("parsing test timestamp {value}"))
}

/// `timestamp` as Slack writes a message's `ts`: seconds, and the microseconds after them.
pub(super) fn slack_ts(timestamp: DateTime<Utc>) -> String {
    format!(
        "{}.{:06}",
        timestamp.timestamp(),
        timestamp.timestamp_subsec_micros()
    )
}

pub(super) fn fetch_request(
    root: &Path,
    window_end: DateTime<Utc>,
    channels: Vec<String>,
    discovered: Vec<DiscoveredStream>,
) -> FetchRequest {
    let channels = Value::Array(channels.into_iter().map(Value::String).collect());
    FetchRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: json!({
            "workspace": "acme",
            "channels": channels,
            "thread_poll_days": 30,
        }),
        window_end,
        backfill_hours: 24,
        cursors: BTreeMap::new(),
        discovered,
        state_dir: root.join("state"),
        exclude: Vec::new(),
    }
}

/// Runs the fetch logic over explicit streams, the way the discovery step would hand them
/// in. Discovery itself is covered by `discovers_public_channels_and_listed_private_only`.
pub(super) fn fetch_messages<C: SlackApi + ?Sized>(
    request: &FetchRequest,
    api: &C,
) -> Result<Vec<Message>> {
    let config = parse_config(&request.config)?;
    let streams = config.channels.clone();
    let mut messages = vec![Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch, Op::Resolve],
        verbatim: true,
        streams: streams.clone(),
        unlisted: false,
    }];
    fetch_with_api(
        request,
        &config,
        &streams,
        &BTreeSet::new(),
        api,
        &mut |message| {
            messages.push(message);
            Ok(())
        },
    )?;
    Ok(messages)
}

/// Runs a whole fetch: discovery, then the fetch of what it found.
pub(super) fn fetch_discovered<C: SlackApi + ?Sized>(
    request: &FetchRequest,
    api: &C,
) -> Result<Vec<Message>> {
    let config = parse_config(&request.config)?;
    let mut messages = Vec::new();
    fetch_pipeline(request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

/// The streams a fetch's hello named.
pub(super) fn hello_streams(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .find_map(|message| match message {
            Message::Hello { streams, .. } => Some(streams.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

pub(super) fn records(messages: &[Message]) -> Vec<&Record> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) => Some(record.as_ref()),
            _ => None,
        })
        .collect()
}

pub(super) fn warnings(messages: &[Message]) -> Vec<&str> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn stream_cursor(messages: &[Message], channel: &str) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { stream, cursor, .. } if stream == channel => cursor.clone(),
        _ => None,
    })
}

/// Whether `channel`'s end says it stopped before it read to the window end.
pub(super) fn stream_stopped(messages: &[Message], channel: &str) -> Option<bool> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream, stopped, ..
        } if stream == channel => Some(*stopped),
        _ => None,
    })
}

pub(super) fn write_index(root: &Path, index: &ThreadIndex) -> Result<()> {
    let state = root.join("state");
    std::fs::create_dir_all(&state)?;
    std::fs::write(state.join(THREAD_INDEX_FILE), serde_json::to_string(index)?)?;
    Ok(())
}

/// A Slack whose direct message, group direct message and private channel each carry `text`,
/// sent at `sent`.
pub(super) fn api_saying(text: &str, sent: &str) -> FakeSlackApi {
    let said = |channel: &str| {
        (
            channel.to_owned(),
            vec![json!({"ts": sent, "user": "U0ADA00001", "text": text})],
        )
    };
    FakeSlackApi {
        conversations: vec![
            json!({"id": "C0PUBLIC01", "is_private": false, "is_member": true}),
            json!({"id": "G0PRIVATE1", "is_private": true, "is_member": true}),
            json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
            json!({"id": "G0GROUPDM1", "is_private": true, "is_mpim": true, "is_member": true}),
        ],
        channels: BTreeMap::from([
            (
                "C0PUBLIC01".to_owned(),
                json!({"id": "C0PUBLIC01", "name": "general"}),
            ),
            (
                "G0PRIVATE1".to_owned(),
                json!({"id": "G0PRIVATE1", "name": "plans", "is_private": true}),
            ),
            (
                "D0DIRECT01".to_owned(),
                json!({"id": "D0DIRECT01", "is_im": true, "user": "U0ADA00001"}),
            ),
            (
                "G0GROUPDM1".to_owned(),
                json!({"id": "G0GROUPDM1", "name": "mpdm-ada--grace", "is_private": true, "is_mpim": true}),
            ),
        ]),
        histories: BTreeMap::from([
            said("C0PUBLIC01"),
            said("G0PRIVATE1"),
            said("D0DIRECT01"),
            said("G0GROUPDM1"),
        ]),
        users: BTreeMap::from([(
            "U0ADA00001".to_owned(),
            Some(json!({"profile": {"display_name": "Ada Lovelace"}})),
        )]),
        ..Default::default()
    }
}

/// A fetch of every conversation the person is in, with the net's lists `excluding` names.
pub(super) fn fetch_request_excluding(
    root: &Path,
    end: DateTime<Utc>,
    excluding: &Value,
) -> Result<FetchRequest> {
    let mut request = fetch_request(root, end, Vec::new(), Vec::new());
    let config = request
        .config
        .as_object_mut()
        .context("the fetch request's configuration is an object")?;
    config.insert("direct_messages".to_owned(), json!(true));
    config.insert("private_channels".to_owned(), json!("member"));
    for (name, value) in excluding
        .as_object()
        .context("the exclusion lists are an object")?
    {
        config.insert(name.clone(), value.clone());
    }
    Ok(request)
}

/// Fetches every conversation the configuration reads, with the content net its lists make and
/// nothing from the environment, as the fetch process builds it.
pub(super) fn fetch_net(request: &FetchRequest, api: &FakeSlackApi) -> Result<Vec<Message>> {
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.exclusions.net_lists(), &|_| Ok(None))?;
    let (streams, _warnings) = discover_streams(api, &config, &mut |_| false)?;
    let mut messages = Vec::new();
    fetch_with_api(
        request,
        &config,
        &streams,
        &BTreeSet::new(),
        api,
        &mut |message| {
            messages.push(message);
            Ok(())
        },
    )?;
    Ok(messages)
}

pub(super) fn resolve_net(
    config: &Value,
    pointer: &str,
    api: &FakeSlackApi,
) -> Result<Vec<Message>> {
    let request = ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: config.clone(),
        pointers: vec![pointer.to_owned()],
        state_dir: std::env::temp_dir(),
    };
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.exclusions.net_lists(), &|_| Ok(None))?;
    let mut messages = Vec::new();
    resolve_with_api(&request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

pub(super) fn pointers(messages: &[Message]) -> Vec<String> {
    let mut stored = records(messages)
        .iter()
        .map(|record| record.pointer.clone())
        .collect::<Vec<_>>();
    stored.sort();
    stored
}

pub(super) fn assert_successful_window(messages: &[Message], stream: &str) -> Result<()> {
    let ends = messages
        .iter()
        .filter(|message| {
            matches!(
                message, Message::StreamEnd { stream: ended, .. } if ended == stream
            )
        })
        .collect::<Vec<_>>();
    let [Message::StreamEnd {
        status,
        cursor,
        error,
        stopped,
        ..
    }] = ends.as_slice()
    else {
        bail!("expected one stream end for {stream}: {messages:?}");
    };
    assert_eq!(*status, StreamStatus::Ok, "{messages:?}");
    assert_eq!(cursor.as_deref(), Some("2026-10-25T18:00:00Z"));
    assert!(error.is_none(), "{messages:?}");
    // The window was read to its end.
    assert!(!stopped, "{messages:?}");
    Ok(())
}
