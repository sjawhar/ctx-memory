//! The watch list: the issues and pull requests whose facts each run reads again.
//!
//! GitHub moves a pull request's `updatedAt` for a comment, a review or a push, but not for a
//! check result. A change that becomes ready for the person's review when its last required
//! check passes is therefore never listed by the issues feed again, and its facts would never be
//! read again. So each pull request with a review pending from the person stays on this list
//! while it is open, and every run under the eligibility rule reads its facts, whether or not
//! the feed lists it.
//!
//! The list is `watch.json` in the source's state directory:
//! `{"version":1,"items":{"github:<owner>/<repo>":[<number>,…]}}`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::atomic::write_replace;

/// The file that holds the list, in the source's state directory.
pub(super) const WATCH_FILE: &str = "watch.json";
const WATCH_VERSION: u32 = 1;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WatchFile {
    version: u32,
    items: BTreeMap<String, BTreeSet<u64>>,
}

/// The items each run reads again, by stream.
#[derive(Debug, Default)]
pub(super) struct Watch {
    items: BTreeMap<String, BTreeSet<u64>>,
}

impl Watch {
    /// The list `dir` holds: empty when there is none, and empty with the reason when it cannot
    /// be read, which costs the waiting items one run until the feed lists them again.
    pub(super) fn load(dir: &Path) -> (Self, Option<String>) {
        match read(dir) {
            Ok(items) => (Self { items }, None),
            Err(error) => (
                Self::default(),
                Some(format!(
                    "{} could not be read, so no waiting item is read again this run: {error:#}",
                    dir.join(WATCH_FILE).display()
                )),
            ),
        }
    }

    /// Writes the list to `dir`.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be written.
    pub(super) fn save(&self, dir: &Path) -> Result<()> {
        write(dir, &self.items)
    }

    /// The numbers watched in `stream`, lowest first.
    pub(super) fn items(&self, stream: &str) -> Vec<u64> {
        self.items
            .get(stream)
            .map_or_else(Vec::new, |numbers| numbers.iter().copied().collect())
    }

    pub(super) fn keep(&mut self, stream: &str, number: u64) {
        self.items
            .entry(stream.to_owned())
            .or_default()
            .insert(number);
    }

    pub(super) fn forget(&mut self, stream: &str, number: u64) {
        if let Some(numbers) = self.items.get_mut(stream) {
            numbers.remove(&number);
            if numbers.is_empty() {
                self.items.remove(stream);
            }
        }
    }

    /// Forgets every stream not in `streams`, such as a repository the app no longer reads.
    pub(super) fn retain_streams(&mut self, streams: &[String]) {
        let planned: BTreeSet<&str> = streams.iter().map(String::as_str).collect();
        self.items
            .retain(|stream, _| planned.contains(stream.as_str()));
    }
}

fn read(dir: &Path) -> Result<BTreeMap<String, BTreeSet<u64>>> {
    let path = dir.join(WATCH_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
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
    Ok(file.items)
}

fn write(dir: &Path, items: &BTreeMap<String, BTreeSet<u64>>) -> Result<()> {
    let bytes = serde_json::to_vec(&WatchFile {
        version: WATCH_VERSION,
        items: items.clone(),
    })
    .context("serializing the GitHub watch list")?;
    write_replace(&dir.join(WATCH_FILE), &bytes)
}

/// Adds `items` to the watch list in `state_dir`, the GitHub source's state directory, so the
/// next fetch reads their facts; returns how many were not on it yet.
///
/// # Errors
///
/// Returns an error when the list there cannot be read or written: a list this cannot read is
/// left as it is rather than replaced.
pub fn seed_watch(state_dir: &Path, items: &BTreeMap<String, BTreeSet<u64>>) -> Result<usize> {
    let mut held = read(state_dir)?;
    let mut added = 0;
    for (stream, numbers) in items {
        let watched = held.entry(stream.clone()).or_default();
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

/// The stream and number of the issue or pull request a GitHub pointer names, or `None` for a
/// commit or any other pointer: `github:o/r#58/comment/1` names `("github:o/r", 58)`.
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
