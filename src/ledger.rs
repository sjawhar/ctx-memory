//! The thread ledger: one entry per thread, saying which versions of its messages and of the
//! extraction rules its last extraction saw, the newest window that extraction covered, what
//! came of it, and who sent it.
//!
//! Only the server writes an entry, when it answers a change to `/v1/records/change` that
//! carries the thread's stamp ([`crate::protocol::ThreadStamp`]): after the commit for a change
//! that committed, and at once for one with no puts. A refused change writes none. The entry
//! lives in the data directory beside the marker, one file a thread, replaced whole.

use std::path::PathBuf;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::atomic::write_replace;
use crate::config::DataDir;
use crate::protocol::sha256_hex;

/// The version of an entry's shape, which a reader checks as it reads the marker's.
pub const ENTRY_VERSION: u32 = 1;

/// What came of one thread's extraction.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The extraction's change committed.
    Written,
    /// The extraction changed nothing: its change had no puts, or every put already held what
    /// it wrote.
    Unchanged,
    /// A filter rule dropped every new message of the thread, so no model saw it.
    Filtered,
    /// An operator passed a thread whose extraction was held.
    Released,
}

impl Outcome {
    /// The outcome as the entry spells it.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Written => "written",
            Self::Unchanged => "unchanged",
            Self::Filtered => "filtered",
            Self::Released => "released",
        }
    }

    /// Whether an entry of this outcome names why it was written: a filter rule's name, or the
    /// operator's reason for a release.
    #[must_use]
    pub const fn needs_reason(self) -> bool {
        matches!(self, Self::Filtered | Self::Released)
    }
}

/// One thread's entry.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// [`ENTRY_VERSION`].
    pub version: u32,
    pub thread_key: String,
    /// The thread's version when its unit was read ([`crate::unit`]).
    pub thread_version: String,
    /// The version of everything that shapes the extraction's answer.
    pub extractor_version: String,
    /// The newest window among the thread's messages that its unit held, or, for a release,
    /// the newest window of the thread's stored messages at the release. A message of the
    /// thread in a window at or before it is covered.
    pub covered_through: String,
    pub outcome: Outcome,
    /// The commit a `written` entry's change published.
    pub commit: Option<String>,
    pub reason: Option<String>,
    /// Who sent the change: the signed-in caller and the session it named, as the marker names
    /// who moved it.
    pub by: String,
    /// When the server wrote the entry.
    pub at: DateTime<Utc>,
}

/// The file that holds `key`'s entry: named by the SHA-256 of the key, since a key holds `/`,
/// `#` and `:`.
#[must_use]
pub fn path(data: &DataDir, key: &str) -> PathBuf {
    data.thread_ledger()
        .join(format!("{}.json", sha256_hex(key.as_bytes())))
}

/// `key`'s entry, or `None` when the thread has none.
///
/// # Errors
///
/// Returns an error when the entry exists but cannot be read or decoded.
pub fn read(data: &DataDir, key: &str) -> Result<Option<Entry>> {
    let path = path(data, key);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let entry: Entry = serde_json::from_slice(&bytes)
        .with_context(|| format!("decoding the ledger entry {}", path.display()))?;
    if entry.version != ENTRY_VERSION {
        bail!(
            "{} has unsupported ledger entry version {}",
            path.display(),
            entry.version
        );
    }
    Ok(Some(entry))
}

/// Replaces the entry of `entry.thread_key` with `entry`, whole and durably.
///
/// # Errors
///
/// Returns an error when the entry cannot be serialized or written.
pub fn write(data: &DataDir, entry: &Entry) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(entry).context("serializing the ledger entry")?;
    write_replace(&path(data, &entry.thread_key), &bytes)
}
