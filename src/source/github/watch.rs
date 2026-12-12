//! Waiting review requests, and the next item a bounded fact run must read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_replace;
use crate::pointer::github_item_in_stream;
use crate::record::Record;

use super::events::{Unread, UnreadReason};

pub(super) const WATCH_FILE: &str = "watch.json";
const WATCH_VERSION: u32 = 1;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WatchFile {
    version: u32,
    items: BTreeMap<String, BTreeSet<u64>>,
    #[serde(default)]
    resume: Option<(String, u64)>,
}

#[derive(Debug, Default)]
pub(super) struct Watch {
    file: WatchFile,
}

impl Watch {
    /// The watch list `dir` holds, empty when there is none.
    pub(super) fn load(dir: &Path) -> Result<Self> {
        Ok(Self { file: read(dir)? })
    }

    pub(super) fn save(&self, dir: &Path) -> Result<()> {
        write(dir, &self.file)
    }

    pub(super) fn items(&self, stream: &str) -> impl Iterator<Item = u64> + '_ {
        self.file.items.get(stream).into_iter().flatten().copied()
    }

    pub(super) fn resume(&self) -> Option<(&str, u64)> {
        self.file
            .resume
            .as_ref()
            .map(|(stream, number)| (stream.as_str(), *number))
    }

    pub(super) fn set_resume(&mut self, resume: Option<(String, u64)>) {
        self.file.resume = resume;
    }

    pub(super) fn keep(&mut self, stream: &str, number: u64) {
        self.file
            .items
            .entry(stream.to_owned())
            .or_default()
            .insert(number);
    }

    pub(super) fn forget(&mut self, stream: &str, number: u64) {
        if let Some(numbers) = self.file.items.get_mut(stream) {
            numbers.remove(&number);
            if numbers.is_empty() {
                self.file.items.remove(stream);
            }
        }
    }

    pub(super) fn retain_streams(&mut self, streams: &[String]) {
        let planned: BTreeSet<&str> = streams.iter().map(String::as_str).collect();
        self.file
            .items
            .retain(|stream, _| planned.contains(stream.as_str()));
        if self
            .file
            .resume
            .as_ref()
            .is_some_and(|(stream, _)| !planned.contains(stream.as_str()))
        {
            self.file.resume = None;
        }
    }
}

fn read(dir: &Path) -> Result<WatchFile> {
    let path = dir.join(WATCH_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(WatchFile::default()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let file: WatchFile =
        serde_json::from_slice(&bytes).with_context(|| format!("decoding {}", path.display()))?;
    if file.version != WATCH_VERSION {
        bail!(
            "{} has version {}, not {WATCH_VERSION}",
            path.display(),
            file.version
        );
    }
    Ok(file)
}

fn write(dir: &Path, file: &WatchFile) -> Result<()> {
    #[derive(Serialize)]
    struct Saved<'a> {
        version: u32,
        items: &'a BTreeMap<String, BTreeSet<u64>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        resume: &'a Option<(String, u64)>,
    }
    let bytes = serde_json::to_vec(&Saved {
        version: WATCH_VERSION,
        items: &file.items,
        resume: &file.resume,
    })
    .context("serializing the GitHub watch list")?;
    write_replace(&dir.join(WATCH_FILE), &bytes)
}

/// Adds items without replacing a watch list that cannot be read.
///
/// # Errors
///
/// Returns an error when the existing list cannot be read, with the facts left unread as its
/// context ([`Unread`]), or when the merged list cannot be written.
pub fn seed_watch(state_dir: &Path, items: &BTreeMap<String, BTreeSet<u64>>) -> Result<usize> {
    let mut held = read(state_dir)
        .context("the watch list is preserved")
        .context(Unread::new(None, UnreadReason::UnreadWatchList, None))?;
    let mut added = 0;
    for (stream, numbers) in items {
        let watched = held.items.entry(stream.clone()).or_default();
        for number in numbers {
            if watched.insert(*number) {
                added += 1;
            }
        }
    }
    fs::create_dir_all(state_dir).with_context(|| format!("creating {}", state_dir.display()))?;
    write(state_dir, &held)?;
    Ok(added)
}

/// The stream and item number a GitHub pointer names; commits name no item.
#[must_use]
pub fn github_item(pointer: &str) -> Option<(String, u64)> {
    let locator = pointer.strip_prefix("github:")?;
    let (repository, rest) = locator.split_once('#')?;
    if repository.contains('@') || !repository.contains('/') {
        return None;
    }
    let digits = rest.split('/').next()?;
    let number = digits.parse().ok()?;
    Some((format!("github:{repository}"), number))
}

/// The canonical GitHub stream and item a record names. Literal `github:` pointers
/// retain their legacy interpretation; other schemes need matching stream metadata.
pub(crate) fn record_item(record: &Record) -> Option<(String, u64)> {
    if record.pointer.starts_with("github:") {
        return github_item(&record.pointer);
    }
    let item = github_item_in_stream(&record.pointer, &record.stream)?;
    let number = item.number.parse().ok()?;
    Some((record.stream.clone(), number))
}
