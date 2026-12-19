//! Unit tests for the Drive source.

pub(super) use std::cell::RefCell;
pub(super) use std::collections::{BTreeMap, BTreeSet};

pub(super) use anyhow::{anyhow, bail, Context as _, Result};
pub(super) use chrono::{DateTime, SecondsFormat, Utc};
pub(super) use serde_json::{json, Value};

pub(super) use crate::api::google::Text;
pub(super) use crate::record::Record;

pub(super) use super::super::super::content_net::ContentNet;
pub(super) use super::super::super::{FetchRequest, SourceRef, StreamStatus, PROTOCOL_VERSION};
pub(super) use super::super::api::{Changes, Corpus, DriveApi, Permissions};
pub(super) use super::super::fetch::{MAX_CHANGED_FILES, STREAM_CHANGES, STREAM_MEET};
pub(super) use super::super::{emit_fetch_hello, fetch_with_api, parse_config, Message};

#[derive(Default)]
pub(super) struct FakeDriveApi {
    pub(super) calls: RefCell<Vec<String>>,
    pub(super) start_page_token: String,
    pub(super) changes: Changes,
    /// The page of the changes feed each token opens, where a test names one; any other
    /// token opens `changes`.
    pub(super) pages: BTreeMap<String, Changes>,
    /// Changes tokens Drive refuses.
    pub(super) refused_tokens: BTreeSet<String>,
    /// Query substring to the files it answers with, for the user's own corpus.
    pub(super) files: Vec<(String, Vec<Value>)>,
    /// Shared drive id and query substring to the files that drive's corpus answers with.
    pub(super) drive_files: Vec<(String, String, Vec<Value>)>,
    pub(super) exports: BTreeMap<String, (String, bool)>,
    /// The bytes a download of each uploaded file answers with, and whether the file was longer
    /// than the limit asked.
    pub(super) downloads: BTreeMap<String, (String, bool)>,
    /// Files Drive will not export or download, with the status it answers.
    pub(super) refused: BTreeMap<String, u16>,
    /// Files whose export or download fails, with the error the client returns: a refusal that is
    /// not about the file, which `google::text_reply` turns into an error.
    pub(super) failed: BTreeMap<String, String>,
    pub(super) export_limits: RefCell<Vec<usize>>,
    pub(super) download_limits: RefCell<Vec<usize>>,
    /// The addresses holding a permission on each file or shared drive, by id.
    pub(super) permission_lists: BTreeMap<String, Vec<String>>,
    /// Files or shared drives whose permissions Drive refuses to list.
    pub(super) permission_refusals: BTreeSet<String>,
    /// Files or shared drives whose permissions listing fails, with the error the client returns.
    /// An id in none of the three fails too.
    pub(super) permission_failures: BTreeMap<String, String>,
}

impl DriveApi for FakeDriveApi {
    fn start_page_token(&self, corpus: Corpus<'_>) -> Result<String> {
        self.calls.borrow_mut().push(match corpus {
            Corpus::User => "start_page_token".to_owned(),
            Corpus::Drive(drive) => format!("start_page_token drive={drive}"),
        });
        Ok(self.start_page_token.clone())
    }

    fn changes(&self, corpus: Corpus<'_>, page_token: &str) -> Result<Option<Changes>> {
        let key = match corpus {
            Corpus::User => page_token.to_owned(),
            Corpus::Drive(drive) => format!("drive={drive} {page_token}"),
        };
        self.calls.borrow_mut().push(format!("changes {key}"));
        if self.refused_tokens.contains(&key) {
            return Ok(None);
        }
        Ok(Some(self.pages.get(&key).unwrap_or(&self.changes).clone()))
    }

    fn files(&self, corpus: Corpus<'_>, query: &str) -> Result<Vec<Value>> {
        match corpus {
            Corpus::User => {
                self.calls.borrow_mut().push(format!("files {query}"));
                Ok(self
                    .files
                    .iter()
                    .find(|(pattern, _)| query.contains(pattern.as_str()))
                    .map_or_default(|(_, files)| files.clone()))
            }
            Corpus::Drive(drive) => {
                self.calls
                    .borrow_mut()
                    .push(format!("files drive={drive} {query}"));
                Ok(self
                    .drive_files
                    .iter()
                    .find(|(id, pattern, _)| id == drive && query.contains(pattern.as_str()))
                    .map_or_default(|(_, _, files)| files.clone()))
            }
        }
    }

    fn export(&self, id: &str, mime: &str, limit: usize) -> Result<Text> {
        self.calls.borrow_mut().push(format!("export {id} {mime}"));
        self.export_limits.borrow_mut().push(limit);
        if let Some(error) = self.failed.get(id) {
            return Err(anyhow!("{error}"));
        }
        if let Some(status) = self.refused.get(id) {
            return Ok(Text::Refused {
                status: *status,
                message: "refused by the fake".to_owned(),
            });
        }
        self.exports
            .get(id)
            .cloned()
            .map(|(text, truncated)| Text::Body { text, truncated })
            .ok_or_else(|| anyhow!("missing fake Drive export {id}"))
    }

    fn download(&self, id: &str, limit: usize) -> Result<Text> {
        self.calls.borrow_mut().push(format!("download {id}"));
        self.download_limits.borrow_mut().push(limit);
        if let Some(error) = self.failed.get(id) {
            return Err(anyhow!("{error}"));
        }
        if let Some(status) = self.refused.get(id) {
            return Ok(Text::Refused {
                status: *status,
                message: "refused by the fake".to_owned(),
            });
        }
        self.downloads
            .get(id)
            .cloned()
            .map(|(text, truncated)| Text::Body { text, truncated })
            .ok_or_else(|| anyhow!("missing fake Drive download {id}"))
    }

    fn permissions(&self, id: &str) -> Result<Permissions> {
        self.calls.borrow_mut().push(format!("permissions {id}"));
        if self.permission_refusals.contains(id) {
            return Ok(Permissions::Refused);
        }
        if let Some(addresses) = self.permission_lists.get(id) {
            return Ok(Permissions::Listed(
                addresses
                    .iter()
                    .map(|address| json!({"emailAddress": address}))
                    .collect(),
            ));
        }
        Err(anyhow!(
            "{}",
            self.permission_failures
                .get(id)
                .map_or("missing fake Drive permissions", String::as_str)
        ))
    }
}

pub(super) fn document(id: &str, name: &str) -> Value {
    document_at(id, name, "2026-10-25T17:00:00Z")
}

pub(super) fn document_at(id: &str, name: &str, modified: &str) -> Value {
    json!({
        "id": id,
        "name": name,
        "mimeType": "application/vnd.google-apps.document",
        "modifiedTime": modified,
        "webViewLink": format!("https://docs.google.com/document/d/{id}"),
        "lastModifyingUser": {"displayName": "Ada Lovelace"}
    })
}

/// A file uploaded to Drive, not a Google document: of `mime`, and `size` bytes when Drive names
/// its size.
pub(super) fn uploaded(id: &str, name: &str, mime: &str, size: Option<usize>) -> Value {
    let mut file = json!({
        "id": id,
        "name": name,
        "mimeType": mime,
        "modifiedTime": "2026-10-25T17:00:00Z",
        "webViewLink": format!("https://drive.google.com/file/d/{id}/view"),
        "lastModifyingUser": {"displayName": "Ada Lovelace"}
    });
    if let (Some(size), Some(fields)) = (size, file.as_object_mut()) {
        // Drive gives a file's size as a decimal string.
        fields.insert("size".to_owned(), json!(size.to_string()));
    }
    file
}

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
        window_end: DateTime::parse_from_rfc3339("2026-10-25T18:00:00Z")?.with_timezone(&Utc),
        backfill_hours: 24,
        cursors,
        discovered: Vec::new(),
        state_dir: std::env::temp_dir(),
        exclude: Vec::new(),
    })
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
