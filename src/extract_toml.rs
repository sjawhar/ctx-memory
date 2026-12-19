//! `extract.toml`, the tree's file of settings only the thread ingest reads. It is a file of its
//! own rather than a table of `ctx.toml`, because a ctx older than the thread ingest refuses a
//! key it does not know in `ctx.toml`.
//!
//! The server hands the whole file, parsed, to the thread ingest in its rules answer (`ctx
//! rules`, as `extract`), and its thread units read `[meetings] transcript_streams`: the streams
//! whose messages are meeting transcripts, which join a meeting's records by their time.

use std::io::ErrorKind;
use std::path::Path;

use anyhow::{anyhow, Context as _, Result};

/// The file's name at the tree root.
pub const EXTRACT_FILE: &str = "extract.toml";

/// The tree's `extract.toml`, parsed, or `None` when the tree has none.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or is not TOML.
pub fn load(tree_root: &Path) -> Result<Option<toml::Table>> {
    let path = tree_root.join(EXTRACT_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    toml::from_str(&text)
        .map(Some)
        .with_context(|| format!("parsing {}", path.display()))
}

/// The file as JSON, for the rules answer: `null` when the tree has none.
///
/// # Errors
///
/// Returns an error when the file exists but cannot be read or is not TOML.
pub fn as_json(tree_root: &Path) -> Result<serde_json::Value> {
    load(tree_root)?.map_or(Ok(serde_json::Value::Null), |table| {
        serde_json::to_value(table).context("writing extract.toml as JSON")
    })
}

/// The file as the rules answer gives it: parsed, `null` when the tree has none, and, when it
/// cannot be read, `null` with why. The rules answer stands either way: every reader of it but
/// the thread ingest ignores this file, and the thread ingest fails on it in `thread --unit`.
#[must_use]
pub fn for_rules(tree_root: &Path) -> (serde_json::Value, Option<String>) {
    match as_json(tree_root) {
        Ok(value) => (value, None),
        Err(error) => (serde_json::Value::Null, Some(format!("{error:#}"))),
    }
}

/// `[meetings] transcript_streams`: the streams whose every message is a meeting transcript.
///
/// # Errors
///
/// Returns an error when the file cannot be read, or the setting is not a list of strings.
pub fn transcript_streams(tree_root: &Path) -> Result<Vec<String>> {
    let Some(table) = load(tree_root)? else {
        return Ok(Vec::new());
    };
    let Some(streams) = table
        .get("meetings")
        .and_then(|meetings| meetings.get("transcript_streams"))
    else {
        return Ok(Vec::new());
    };
    let wrong = || anyhow!("{EXTRACT_FILE}: meetings.transcript_streams is not a list of strings");
    streams
        .as_array()
        .ok_or_else(wrong)?
        .iter()
        .map(|stream| stream.as_str().map(str::to_owned).ok_or_else(wrong))
        .collect()
}

/// `[meetings] zone`: the IANA time zone a meeting that cites no Calendar event reads a
/// transcript's day in, or `None` when the file sets none, which is UTC.
///
/// # Errors
///
/// Returns an error when the file cannot be read, or the setting is not a string naming an IANA
/// time zone.
pub fn meetings_zone(tree_root: &Path) -> Result<Option<chrono_tz::Tz>> {
    let Some(table) = load(tree_root)? else {
        return Ok(None);
    };
    let Some(zone) = table
        .get("meetings")
        .and_then(|meetings| meetings.get("zone"))
    else {
        return Ok(None);
    };
    let name = zone
        .as_str()
        .ok_or_else(|| anyhow!("{EXTRACT_FILE}: meetings.zone is not a string"))?;
    name.parse::<chrono_tz::Tz>()
        .map(Some)
        .map_err(|_| anyhow!("{EXTRACT_FILE}: meetings.zone {name:?} is no IANA time zone name"))
}
