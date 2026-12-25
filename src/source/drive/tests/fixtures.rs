//! A Drive MCP server in memory, files as its `search_files` gives them, and a fetch runner.

pub(super) use std::cell::RefCell;
pub(super) use std::collections::{BTreeMap, BTreeSet};

pub(super) use anyhow::{anyhow, bail, Context as _, Result};
pub(super) use chrono::{DateTime, SecondsFormat, Utc};
pub(super) use serde_json::{json, Value};

pub(super) use crate::api::google::Refusal;
pub(super) use crate::record::Record;

pub(super) use super::super::super::content_net::ContentNet;
pub(super) use super::super::super::{FetchRequest, SourceRef, StreamStatus, PROTOCOL_VERSION};
pub(super) use super::super::api::{Answer, DriveApi};
pub(super) use super::super::fetch::{STREAM_DRIVE, STREAM_MEET};
pub(super) use super::super::{emit_fetch_hello, fetch_with_api, parse_config, Message};

use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;

/// The Drive MCP server's tools, answering from what a test gives them and recording each call:
/// `search <query>`, `read <id>`, `download <id>` or `permissions <id>`.
#[derive(Default)]
pub(super) struct FakeDriveApi {
    pub(super) calls: RefCell<Vec<String>>,
    /// A fragment of a query and the files a listing whose query holds it answers with: the first
    /// that matches answers, and a query none matches lists nothing.
    pub(super) listings: Vec<(String, Vec<Value>)>,
    /// The text `read_file_content` makes of each file, by id.
    pub(super) texts: BTreeMap<String, String>,
    /// Files `read_file_content` makes no text of (`textFormattingNotSupported`).
    pub(super) unformatted: BTreeSet<String>,
    /// The bytes `download_file_content` gives of each file, by id.
    pub(super) contents: BTreeMap<String, Vec<u8>>,
    /// Files Drive refuses to read or download for a reason that is the file itself, with the
    /// code it answers.
    pub(super) refused: BTreeMap<String, u16>,
    /// Files whose read or download fails for any other reason, with the error.
    pub(super) failed: BTreeMap<String, String>,
    /// The addresses holding a permission on each file or shared drive, by id.
    pub(super) permission_lists: BTreeMap<String, Vec<String>>,
    /// Files or shared drives whose permissions Drive refuses to list.
    pub(super) permission_refusals: BTreeSet<String>,
    /// Files or shared drives whose permissions listing fails, with the error. An id in none of
    /// the three fails too.
    pub(super) permission_failures: BTreeMap<String, String>,
}

impl FakeDriveApi {
    /// The answer of a call about the file `id`: its failure, its refusal, or `answer`.
    fn about(&self, id: &str, answer: Option<Value>) -> Result<Answer> {
        if let Some(error) = self.failed.get(id) {
            bail!("{error}");
        }
        if let Some(status) = self.refused.get(id) {
            return Ok(Err(Refusal {
                status: *status,
                message: format!("refused by the fake: {id}"),
            }));
        }
        answer
            .map(Ok)
            .ok_or_else(|| anyhow!("the fake Drive has no answer for {id}"))
    }

    /// The queries of every listing the fetch asked for, in order.
    pub(super) fn searches(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .filter_map(|call| call.strip_prefix("search "))
            .map(str::to_owned)
            .collect()
    }

    /// Whether the fetch called `tool` (`read`, `download`, `permissions`) about `id`.
    pub(super) fn asked(&self, tool: &str, id: &str) -> bool {
        self.calls
            .borrow()
            .iter()
            .any(|call| *call == format!("{tool} {id}"))
    }
}

impl DriveApi for FakeDriveApi {
    fn search(&self, query: &str) -> Result<Vec<Value>> {
        self.calls.borrow_mut().push(format!("search {query}"));
        Ok(self
            .listings
            .iter()
            .find(|(fragment, _)| query.contains(fragment.as_str()))
            .map_or_else(Vec::new, |(_, files)| files.clone()))
    }

    fn read(&self, id: &str) -> Result<Answer> {
        self.calls.borrow_mut().push(format!("read {id}"));
        let answer = if self.unformatted.contains(id) {
            Some(json!({"fileContent": "", "textFormattingNotSupported": true}))
        } else {
            self.texts
                .get(id)
                .map(|text| json!({"fileContent": text, "viewUrl": view_url(id)}))
        };
        self.about(id, answer)
    }

    fn download(&self, id: &str) -> Result<Answer> {
        self.calls.borrow_mut().push(format!("download {id}"));
        let answer = self
            .contents
            .get(id)
            .map(|bytes| json!({"id": id, "content": STANDARD.encode(bytes)}));
        self.about(id, answer)
    }

    fn permissions(&self, id: &str) -> Result<Answer> {
        self.calls.borrow_mut().push(format!("permissions {id}"));
        if self.permission_refusals.contains(id) {
            return Ok(Err(Refusal {
                status: 403,
                message: format!("The user does not have sufficient permissions for file {id}."),
            }));
        }
        if let Some(addresses) = self.permission_lists.get(id) {
            let permissions: Vec<Value> = addresses
                .iter()
                .map(|address| json!({"type": "user", "role": "reader", "emailAddress": address}))
                .collect();
            return Ok(Ok(json!({ "permissions": permissions })));
        }
        Err(anyhow!(
            "{}",
            self.permission_failures
                .get(id)
                .map_or("the fake Drive has no permissions", String::as_str)
        ))
    }
}

fn view_url(id: &str) -> String {
    format!("https://docs.google.com/document/d/{id}/edit")
}

/// A Google document as `search_files` gives it, modified within the window.
pub(super) fn document(id: &str, title: &str) -> Value {
    document_at(id, title, "2026-10-25T17:00:00Z")
}

/// A Google document modified at `modified`.
pub(super) fn document_at(id: &str, title: &str, modified: &str) -> Value {
    file_of(id, title, "application/vnd.google-apps.document", modified)
}

/// A file of `mime` modified at `modified`, with what `includeRichMetadata` adds.
pub(super) fn file_of(id: &str, title: &str, mime: &str, modified: &str) -> Value {
    json!({
        "id": id,
        "title": title,
        "mimeType": mime,
        "modifiedTime": modified,
        "viewUrl": view_url(id),
        "lastModifyingUserName": "Ada Lovelace"
    })
}

/// A file uploaded to Drive, not a Google document: of `mime`, and `size` bytes when Drive names
/// its size.
pub(super) fn uploaded(id: &str, title: &str, mime: &str, size: Option<usize>) -> Value {
    let mut file = file_of(id, title, mime, "2026-10-25T17:00:00Z");
    if let (Some(size), Some(fields)) = (size, file.as_object_mut()) {
        // Drive gives a file's size as a decimal string.
        fields.insert("fileSize".to_owned(), json!(size.to_string()));
    }
    file
}

/// A folder titled `title`.
pub(super) fn folder(id: &str, title: &str) -> Value {
    file_of(
        id,
        title,
        "application/vnd.google-apps.folder",
        "2026-10-25T17:30:00Z",
    )
}

/// `file` with the fields of `extra` added.
pub(super) fn with(mut file: Value, extra: Value) -> Value {
    if let (Some(fields), Value::Object(extra)) = (file.as_object_mut(), extra) {
        fields.extend(extra);
    }
    file
}

/// The texts `read_file_content` makes, by id.
pub(super) fn texts(texts: &[(&str, &str)]) -> BTreeMap<String, String> {
    texts
        .iter()
        .map(|(id, text)| ((*id).to_owned(), (*text).to_owned()))
        .collect()
}

/// The id of the Meet folder these tests find, and the listings that answer its lookup with it
/// and list `files` under it.
pub(super) const MEET_FOLDER: &str = "1GoogleMeetFolderExample0000";

pub(super) fn meet_listings(files: Vec<Value>) -> Vec<(String, Vec<Value>)> {
    vec![
        (
            "title = 'Google Meet'".to_owned(),
            vec![folder(MEET_FOLDER, "Google Meet")],
        ),
        (format!("'{MEET_FOLDER}' in ancestors"), files),
    ]
}

/// How the query of every listing by time ends: it leaves out folders and shortcuts.
pub(super) const NO_REFERENCES: &str = " and mimeType != 'application/vnd.google-apps.folder' and mimeType != 'application/vnd.google-apps.shortcut'";

/// A fetch at the window end 2026-10-25T18:00:00Z with 24 hours of backfill, reading `stream`
/// from `cursor` when given.
pub(super) fn request(config: Value, cursor: Option<(&str, &str)>) -> Result<FetchRequest> {
    let mut cursors = BTreeMap::new();
    if let Some((stream, cursor)) = cursor {
        cursors.insert(stream.to_owned(), cursor.to_owned());
    }
    Ok(FetchRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "drive".to_owned(),
            kind: "drive".to_owned(),
            scheme: "drive".to_owned(),
        },
        config,
        window_end: at("2026-10-25T18:00:00Z")?,
        backfill_hours: 24,
        cursors,
        discovered: Vec::new(),
        state_dir: std::env::temp_dir(),
        exclude: Vec::new(),
    })
}

pub(super) fn at(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
}

/// Runs a fetch with the request's configuration, the content net's lists among it, and no
/// environment.
pub(super) fn run_fetch(api: &FakeDriveApi, request: &FetchRequest) -> Result<Vec<Message>> {
    let mut config = parse_config(&request.config)?;
    config.net = ContentNet::build(&config.net_lists(), &|_| Ok(None))?;
    let mut messages = Vec::new();
    emit_fetch_hello(request, &config, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    fetch_with_api(request, &config, api, &mut |message| {
        messages.push(message);
        Ok(())
    })?;
    Ok(messages)
}

pub(super) fn records(messages: &[Message]) -> Vec<Record> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) => Some((**record).clone()),
            _ => None,
        })
        .collect()
}

/// The pointers of the records, sorted.
pub(super) fn pointers(messages: &[Message]) -> Vec<String> {
    let mut stored = records(messages)
        .into_iter()
        .map(|record| record.pointer)
        .collect::<Vec<_>>();
    stored.sort();
    stored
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

pub(super) fn stream_cursor(messages: &[Message], wanted: &str) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd { stream, cursor, .. } if stream == wanted => cursor.clone(),
        _ => None,
    })
}

/// Whether stream `wanted`'s end says it stopped before it read to the window end.
pub(super) fn stream_stopped(messages: &[Message], wanted: &str) -> Option<bool> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream, stopped, ..
        } if stream == wanted => Some(*stopped),
        _ => None,
    })
}

/// The error stream `wanted` ended with, when it ended with one and proposed no cursor.
pub(super) fn stream_error(messages: &[Message], wanted: &str) -> Option<String> {
    messages.iter().find_map(|message| match message {
        Message::StreamEnd {
            stream,
            status: StreamStatus::Error,
            cursor: None,
            error,
            ..
        } if stream == wanted => error.clone(),
        _ => None,
    })
}
