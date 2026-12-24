//! Waiting review requests, and the next item a bounded fact run must read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_private;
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
    /// The head commit and base branch each watched item had when it was last read. A file
    /// written before this field, or an item only seeded, has no entry for the item.
    #[serde(default)]
    pulls: BTreeMap<String, BTreeMap<u64, Pull>>,
}

/// A watched item's head commit and base branch when it was last read; an issue has neither.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Pull {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base: Option<String>,
}

/// What a repository's deliveries say about watched items they do not name.
#[derive(Debug, Default)]
pub(super) struct Signals {
    /// A branch protection rule or ruleset that may govern the repository changed.
    pub(super) rules: bool,
    /// Commits whose checks or statuses changed.
    pub(super) heads: BTreeSet<String>,
    /// Branches whose code owners may have changed.
    pub(super) bases: BTreeSet<String>,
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

    /// The watched items of `stream` that `signals` may concern, each once. An item with no
    /// stored head or base may have any, so a check or a base push follows it.
    pub(super) fn follows(&self, stream: &str, signals: &Signals) -> Vec<u64> {
        let pulls = self.file.pulls.get(stream);
        self.items(stream)
            .filter(|number| {
                let pull = pulls.and_then(|pulls| pulls.get(number));
                signals.rules
                    || signals
                        .heads
                        .iter()
                        .any(|head| pull.is_none_or(|pull| pull.head.as_ref() == Some(head)))
                    || signals
                        .bases
                        .iter()
                        .any(|base| pull.is_none_or(|pull| pull.base.as_ref() == Some(base)))
            })
            .collect()
    }

    /// Each watched item of `stream`, with its stored head and base when it has them.
    pub(super) fn entries(&self, stream: &str) -> Vec<(u64, Option<Pull>)> {
        let pulls = self.file.pulls.get(stream);
        self.items(stream)
            .map(|number| (number, pulls.and_then(|pulls| pulls.get(&number)).cloned()))
            .collect()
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

    /// Keeps an item, and whatever head and base it already had.
    pub(super) fn keep(&mut self, stream: &str, number: u64) {
        self.file
            .items
            .entry(stream.to_owned())
            .or_default()
            .insert(number);
    }

    /// Keeps an item just read, with its head commit and base branch.
    pub(super) fn keep_read(
        &mut self,
        stream: &str,
        number: u64,
        head: Option<&str>,
        base: Option<&str>,
    ) {
        self.keep(stream, number);
        self.file
            .pulls
            .entry(stream.to_owned())
            .or_default()
            .insert(
                number,
                Pull {
                    head: head.map(str::to_owned),
                    base: base.map(str::to_owned),
                },
            );
    }

    /// Keeps an item, with the head and base `pull` stored for it before unless a later read
    /// stored others.
    pub(super) fn restore(&mut self, stream: &str, number: u64, pull: Option<Pull>) {
        self.keep(stream, number);
        if let Some(pull) = pull {
            self.file
                .pulls
                .entry(stream.to_owned())
                .or_default()
                .entry(number)
                .or_insert(pull);
        }
    }

    pub(super) fn forget(&mut self, stream: &str, number: u64) {
        if let Some(numbers) = self.file.items.get_mut(stream) {
            numbers.remove(&number);
            if numbers.is_empty() {
                self.file.items.remove(stream);
            }
        }
        if let Some(pulls) = self.file.pulls.get_mut(stream) {
            pulls.remove(&number);
            if pulls.is_empty() {
                self.file.pulls.remove(stream);
            }
        }
    }

    pub(super) fn forget_stream(&mut self, stream: &str) {
        self.file.items.remove(stream);
        self.file.pulls.remove(stream);
    }

    pub(super) fn retain_streams(&mut self, streams: &[String]) {
        let planned: BTreeSet<&str> = streams.iter().map(String::as_str).collect();
        self.file
            .items
            .retain(|stream, _| planned.contains(stream.as_str()));
        self.file
            .pulls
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
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        pulls: &'a BTreeMap<String, BTreeMap<u64, Pull>>,
    }
    let bytes = serde_json::to_vec(&Saved {
        version: WATCH_VERSION,
        items: &file.items,
        resume: &file.resume,
        pulls: &file.pulls,
    })
    .context("serializing the GitHub watch list")?;
    write_private(&dir.join(WATCH_FILE), &bytes)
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

/// The canonical GitHub stream and item a record names.
pub(crate) fn record_item(record: &Record) -> Option<(String, u64)> {
    if record.pointer.starts_with("github:") {
        return github_item(&record.pointer);
    }
    let item = github_item_in_stream(&record.pointer, &record.stream)?;
    let number = item.number.parse().ok()?;
    Some((record.stream.clone(), number))
}
