//! Built-in Google Drive source.
//!
//! The `drive` stream follows the Drive changes feed, so its cursor is a changes page token with
//! the time Drive is stored through beside it, `<token>@<rfc3339>`, read at most
//! `MAX_CHANGED_FILES` files a run. A token Drive refuses is dropped: the stream lists again from
//! that time under a new token. A first fetch takes a start page token, then lists the backfill
//! window by time, a slice of at most `MAX_SLICE_DAYS` a run; until a slice reaches the window
//! end the cursor names the time listed through and carries that token, and the run whose slice
//! reaches the window end names the token. That run lists with no upper bound; when it sees a
//! file changed after the window end it names the window end, still carrying the token, so the
//! next run lists that file in its own window. A file dated later than any clock has reached
//! ([`crate::source::latest_believable`]) is stored at the window end with a warning, so a wrong date
//! cannot hold the cursor. The `meet` stream follows the Meet artifacts folder, whose cursor is
//! a timestamp. Each shared drive in `shared_drives` is a stream of its own, `shared-drive:<id>`,
//! followed through that drive's changes feed with the `drive` stream's cursor forms. The Meet
//! folder is read first, then each shared drive, then the `drive` stream: a shared drive's feed
//! leaves to the `meet` stream a file it stored for the window, and the `drive` stream leaves
//! such a file to whichever of them stored it.
//!
//! A Doc, Sheet or Slides file is stored as its exported text, capped at `max_export_bytes`. A
//! text file (`text/plain`, `text/markdown` or `text/x-markdown`, or `application/octet-stream`
//! named `*.txt` or `*.md`) is stored as its downloaded text when both the file and its decoded
//! text are at most `max_export_bytes`, and as metadata with a warning when either is longer,
//! when its content is not text, or when the listing says the caller may not download it
//! (`capabilities.canDownload` false). Any other file is stored as metadata with a warning, so
//! one large recording cannot stall a fetch. So is a file Drive will not export or download for
//! a reason that is the file itself — download restricted (`cannotExportFile`,
//! `cannotDownloadFile`), too large to export, of a kind Drive does not export, flagged as
//! malware or spam, not readable by the user, or gone — so one such file cannot stop the stream
//! on every run. Any other refusal, such as a spent daily limit, ends the stream with an error,
//! so its cursor stays before the file. The changes feed reads at most `MAX_CHANGED_FILES` files
//! a run; a listing reads every file of its slice.
//!
//! A file whose metadata or text names a key of the content net ([`super::content_net`]) is
//! never stored, on every stream: the changes feed, the listing by time and the Meet folder.

mod api;
mod fetch;
mod records;

use std::collections::BTreeSet;

use anyhow::{bail, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use super::content_net::{ContentNet, NetLists};
use super::{Message, Op, Request, Source};
use api::GoogleDriveApi;
use fetch::{emit_fetch_hello, emit_resolve_hello, fetch_with_api};

/// The operations this source's hello declares, for a fetch and a resolve alike: it fetches,
/// and resolves nothing live.
pub(super) const OPS: &[Op] = &[Op::Fetch];

/// Where Meet files a folder per meeting, holding that meeting's notes and transcript.
const DEFAULT_MEET_FOLDER: &str = "Google Meet";
/// An export stops at this many bytes of text, and a longer text file is stored as metadata.
const DEFAULT_EXPORT_BYTES: usize = 5 * 1024 * 1024;

/// Built-in source for Google Drive files.
pub struct DriveSource;

impl DriveSource {
    /// Creates a Drive source that calls the Drive API.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for DriveSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for DriveSource {
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()> {
        match request {
            Request::Fetch(request) => {
                let mut config = parse_config(&request.config)?;
                config.net = ContentNet::configured(&config.net_lists())?;
                emit_fetch_hello(request, &config, sink)?;
                let api = GoogleDriveApi::load()?;
                fetch_with_api(request, &config, &api, sink)
            }
            Request::Resolve(request) => {
                let _config = parse_config(&request.config)?;
                emit_resolve_hello(request, sink)
            }
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DriveConfig {
    /// Follow every change the credential can see.
    #[serde(default = "enabled")]
    changes: bool,
    /// Follow Meet transcripts and notes.
    #[serde(default = "enabled")]
    meet: bool,
    #[serde(default)]
    shared_drives: BTreeSet<String>,
    #[serde(default = "default_meet_folder")]
    meet_folder: String,
    #[serde(default = "default_export_bytes")]
    max_export_bytes: usize,
    /// Keys of the content net: a file whose metadata or text names one is never stored.
    #[serde(default)]
    exclude_keys: Vec<String>,
    /// Terms of the content net: a file whose metadata or text names one whole is never stored.
    #[serde(default)]
    exclude_terms: Vec<String>,
    /// Repositories of the content net, `owner/name`: a file whose metadata or text names one is
    /// never stored.
    #[serde(default)]
    exclude_repositories: Vec<String>,
    /// Addresses of the content net: a file one owns, last modified, shared or holds a permission
    /// on is never stored.
    #[serde(default)]
    exclude_emails: Vec<String>,
    /// The net these lists and their variables make, built by the process that runs the fetch,
    /// after the configuration is read.
    #[serde(skip)]
    net: ContentNet,
}

impl DriveConfig {
    fn net_lists(&self) -> NetLists<'_> {
        NetLists {
            keys: &self.exclude_keys,
            terms: &self.exclude_terms,
            repositories: &self.exclude_repositories,
            addresses: &self.exclude_emails,
        }
    }
}

const fn enabled() -> bool {
    true
}

fn default_meet_folder() -> String {
    DEFAULT_MEET_FOLDER.to_owned()
}

const fn default_export_bytes() -> usize {
    DEFAULT_EXPORT_BYTES
}

fn parse_config(value: &Value) -> Result<DriveConfig> {
    let config = DriveConfig::deserialize(value).context("parsing Drive source configuration")?;
    if config.meet_folder.trim().is_empty() {
        bail!("Drive source meet_folder must not be empty");
    }
    if config.max_export_bytes == 0 {
        bail!("Drive source max_export_bytes must be greater than zero");
    }
    for drive in &config.shared_drives {
        if !is_drive_id(drive) {
            bail!(
                "Drive source shared_drives holds {drive:?}, which is not a shared drive's id: an id is letters, digits, underscores and dashes, such as 0AExampleSharedDrive"
            );
        }
    }
    Ok(config)
}

pub(super) fn validate_config(value: &Value) -> Result<()> {
    ContentNet::validate_settings(&parse_config(value)?.net_lists())
}

/// Whether `drive` has the shape of a shared drive's id: letters, digits, underscores and dashes.
fn is_drive_id(drive: &str) -> bool {
    !drive.is_empty()
        && drive
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

/// Checks that `stream` is a Drive stream: the changes feed, the Meet folder or a shared drive.
/// Each reads a bare RFC 3339 time as its cursor, and the changes feed and each shared drive a
/// sliced cursor that carries a token (`collect_changes` in `fetch.rs`); the Meet folder reads
/// its time.
pub(super) fn check_rewind_stream(stream: &str) -> Result<()> {
    let well_formed = stream == fetch::STREAM_CHANGES
        || stream == fetch::STREAM_MEET
        || stream
            .strip_prefix("shared-drive:")
            .is_some_and(is_drive_id);
    if well_formed {
        return Ok(());
    }
    bail!("a drive source's streams are drive, meet and shared-drive:<id>, not {stream}")
}

/// Checks that a Drive source with this configuration reads `stream`.
pub(super) fn check_rewind_stream_read(config: &Value, stream: &str) -> Result<()> {
    let streams = fetch::fetch_streams(&parse_config(config)?);
    if streams.iter().any(|read| read == stream) {
        return Ok(());
    }
    bail!(
        "a drive source with this configuration reads the streams {}, not {stream}",
        streams.join(", ")
    )
}

#[cfg(test)]
mod tests;
