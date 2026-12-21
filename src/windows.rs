//! Completed fetch-window storage and lookup.

mod scan;

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU16, Ordering};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::record::Record;

static NEXT_WINDOW_SUFFIX: AtomicU16 = AtomicU16::new(0);

/// The size of each read a scan of a window's records file makes ([`Window::visit_selected`]).
pub(crate) const STREAM_RECORD_BUFFER_BYTES: usize = 8 * 1024;

/// The most bytes of a window's records file a scan holds in its one buffer, which grows to
/// hold a whole line up to this size. A line the buffer cannot hold with its newline is read
/// whole into a buffer of its own size, and the scan then holds that line alone
/// ([`Window::visit_selected`]).
pub(crate) const MAX_LINE_BYTES: usize = 8 << 20;

#[cfg(test)]
thread_local! {
    /// How many required-file checks a listing made on this thread.
    pub(crate) static COMPLETION_CHECKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// What tests read of every read of a window's records or manifest, on any thread: how many
/// reads of each file began in a share and in each window, and the most that were under way
/// at one time. A test can also make the reads of one window slow, as a read over a network
/// file system is. Each share is a directory of its own test, so tests that run at the same
/// time do not see each other's reads.
#[cfg(test)]
pub(crate) mod read_probe {
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, MutexGuard, PoisonError};
    use std::time::Duration;

    /// The file of a window that [`records`](super::Window::records) reads.
    pub(crate) const RECORDS: &str = "records.jsonl";
    /// The file of a window that [`manifest`](super::Window::manifest) reads.
    pub(crate) const MANIFEST: &str = "manifest.json";
    /// A whole-window record parse, distinct from reading raw records bytes.
    pub(crate) const FULL_RECORDS: &str = "records-parsed";

    /// The reads of one file of the windows in one windows directory.
    #[derive(Clone, Copy, Debug, Default)]
    pub(crate) struct Reads {
        /// Reads that began.
        pub(crate) begun: usize,
        /// Reads under way now.
        under_way: usize,
        /// The most reads that were under way at one time.
        pub(crate) most_at_once: usize,
    }

    /// By windows directory and file.
    static SHARES: Mutex<BTreeMap<(PathBuf, &str), Reads>> = Mutex::new(BTreeMap::new());
    /// Reads begun, by window directory and file.
    static WINDOWS: Mutex<BTreeMap<(PathBuf, &str), usize>> = Mutex::new(BTreeMap::new());
    static DELAYS: Mutex<BTreeMap<PathBuf, Duration>> = Mutex::new(BTreeMap::new());

    fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
        mutex.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes each read of the records or the manifest of the window at `dir` take `delay`
    /// longer.
    pub(crate) fn slow_down(dir: &Path, delay: Duration) {
        locked(&DELAYS).insert(dir.to_path_buf(), delay);
    }

    /// The reads of `file` made so far in the windows directory `windows`.
    pub(crate) fn reads(windows: &Path, file: &'static str) -> Reads {
        locked(&SHARES)
            .get(&(windows.to_path_buf(), file))
            .copied()
            .unwrap_or_default()
    }

    /// How many reads of `file` of the window at `dir` began so far.
    pub(crate) fn reads_of(dir: &Path, file: &'static str) -> usize {
        locked(&WINDOWS)
            .get(&(dir.to_path_buf(), file))
            .copied()
            .unwrap_or_default()
    }

    /// Counts one whole-window record parse without adding a delay to the physical read probe.
    pub(crate) fn full_records(dir: &Path) {
        *locked(&WINDOWS)
            .entry((dir.to_path_buf(), FULL_RECORDS))
            .or_default() += 1;
    }

    /// The lines of a window's records that a scan parsed, each from one slice of the whole
    /// line, and their bytes, and how many of them it read into a buffer of their own because
    /// its buffer could not hold them.
    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    pub(crate) struct Slices {
        pub(crate) lines: usize,
        pub(crate) bytes: usize,
        pub(crate) alone: usize,
    }

    /// By window directory.
    static SLICES: Mutex<BTreeMap<PathBuf, Slices>> = Mutex::new(BTreeMap::new());

    /// Counts one line of the window at `dir` parsed from one slice of `bytes` bytes.
    pub(crate) fn slice(dir: &Path, bytes: usize) {
        let mut slices = locked(&SLICES);
        let slices = slices.entry(dir.to_path_buf()).or_default();
        slices.lines += 1;
        slices.bytes += bytes;
    }

    /// Counts one line of the window at `dir` read into a buffer of its own.
    pub(crate) fn alone(dir: &Path) {
        locked(&SLICES).entry(dir.to_path_buf()).or_default().alone += 1;
    }

    /// The lines of the window at `dir` that scans parsed from one slice each so far.
    pub(crate) fn slices(dir: &Path) -> Slices {
        locked(&SLICES).get(dir).copied().unwrap_or_default()
    }

    /// One read of a window's file, under way until it is dropped.
    pub(crate) struct Reading(PathBuf, &'static str);

    impl Reading {
        pub(crate) fn begin(dir: &Path, file: &'static str) -> Self {
            let windows = dir.parent().map(Path::to_path_buf).unwrap_or_default();
            {
                let mut shares = locked(&SHARES);
                let share = shares.entry((windows.clone(), file)).or_default();
                share.begun += 1;
                share.under_way += 1;
                share.most_at_once = share.most_at_once.max(share.under_way);
            }
            *locked(&WINDOWS)
                .entry((dir.to_path_buf(), file))
                .or_default() += 1;
            let delay = locked(&DELAYS).get(dir).copied();
            if let Some(delay) = delay {
                std::thread::sleep(delay);
            }
            Self(windows, file)
        }
    }

    impl Drop for Reading {
        fn drop(&mut self) {
            if let Some(share) = locked(&SHARES).get_mut(&(self.0.clone(), self.1)) {
                share.under_way = share.under_way.saturating_sub(1);
            }
        }
    }
}

/// A collision-resistant identifier for one bounded fetch window.
#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct WindowId(String);

impl WindowId {
    fn generate(window_end: DateTime<Utc>) -> Self {
        let suffix = NEXT_WINDOW_SUFFIX.fetch_add(1, Ordering::Relaxed);
        Self(format!(
            "{}-{suffix:04x}",
            window_end.format("%Y%m%dT%H%M%SZ")
        ))
    }

    /// Parses a completed window identifier.
    ///
    /// # Errors
    ///
    /// Returns an error when the value is not a timestamp followed by four hexadecimal digits.
    pub fn parse(value: &str) -> Result<Self> {
        let (timestamp, suffix) = value
            .rsplit_once('-')
            .ok_or_else(|| anyhow!("window id {value:?} is missing its suffix"))?;
        if suffix.len() != 4 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("window id {value:?} must end in four hexadecimal digits");
        }
        let parsed = NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ")
            .with_context(|| format!("parsing window id {value:?}"))?;
        if parsed.format("%Y%m%dT%H%M%SZ").to_string() != timestamp {
            bail!("window id {value:?} has a non-canonical timestamp");
        }
        Ok(Self(value.to_owned()))
    }

    /// Returns the identifier text used for the completed window directory.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The window end this identifier was made from, to the second.
    ///
    /// # Errors
    ///
    /// Returns an error when the identifier's timestamp does not parse, which [`Self::parse`]
    /// never lets through.
    pub fn time(&self) -> Result<DateTime<Utc>> {
        let timestamp = self
            .0
            .rsplit_once('-')
            .map_or(self.0.as_str(), |(time, _)| time);
        NaiveDateTime::parse_from_str(timestamp, "%Y%m%dT%H%M%SZ")
            .map(|time| time.and_utc())
            .with_context(|| format!("reading the time of window id {:?}", self.0))
    }
}

impl std::fmt::Display for WindowId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(formatter)
    }
}

/// Records grouped by the id of the source that emitted them, each source's in window order.
pub type RecordsBySource = BTreeMap<String, Vec<Record>>;

/// A completed or staged fetch window.
#[derive(Clone, Debug)]
pub struct Window {
    pub id: WindowId,
    pub dir: PathBuf,
}

impl Window {
    /// Loads this window's manifest.
    ///
    /// # Errors
    ///
    /// Returns an error when the manifest cannot be read, decoded, or uses another format version.
    pub fn manifest(&self) -> Result<Manifest> {
        #[cfg(test)]
        let _reading = read_probe::Reading::begin(&self.dir, read_probe::MANIFEST);
        let path = self.dir.join("manifest.json");
        let bytes = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let manifest: Manifest = serde_json::from_slice(&bytes)
            .with_context(|| format!("decoding {}", path.display()))?;
        if manifest.version != 1 {
            bail!(
                "{} has unsupported manifest version {}",
                path.display(),
                manifest.version
            );
        }
        Ok(manifest)
    }

    /// Loads the normalized records captured in this window.
    ///
    /// # Errors
    ///
    /// Returns an error when the JSONL file cannot be read or one line is invalid.
    pub fn records(&self) -> Result<Vec<SourcedRecord>> {
        #[cfg(test)]
        read_probe::full_records(&self.dir);
        #[cfg(test)]
        let _reading = read_probe::Reading::begin(&self.dir, read_probe::RECORDS);
        let path = self.dir.join("records.jsonl");
        let file = fs::File::open(&path).with_context(|| format!("opening {}", path.display()))?;
        parse_records(BufReader::new(file), &path)
    }

    /// Reads this window's records file whole, without parsing it: what a rebuild holds of a
    /// window it reads ahead, at the file's own size. [`Window::records_grouped_from`] parses
    /// it.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be read.
    pub(crate) fn records_file(&self) -> Result<Vec<u8>> {
        #[cfg(test)]
        let _reading = read_probe::Reading::begin(&self.dir, read_probe::RECORDS);
        let path = self.dir.join("records.jsonl");
        fs::read(&path).with_context(|| format!("reading {}", path.display()))
    }

    /// Loads this window's records grouped by the source that emitted them, each source's in
    /// the order the window holds them, beside the time the fetch generated the window, which
    /// is when every one of them was fetched. This is what replaying the window into the store
    /// reads.
    ///
    /// # Errors
    ///
    /// Returns an error when the manifest or the records cannot be read.
    pub fn records_by_source(&self) -> Result<(DateTime<Utc>, RecordsBySource)> {
        let fetched_at = self.manifest()?.generated_at;
        Ok((fetched_at, by_source(self.records()?)))
    }

    /// Parses `bytes`, this window's records file as [`Window::records_file`] read it, into
    /// its records grouped by source, as [`Window::records_by_source`] groups them.
    ///
    /// # Errors
    ///
    /// Returns an error when one line is invalid, naming the file and the line.
    pub(crate) fn records_grouped_from(&self, bytes: &[u8]) -> Result<RecordsBySource> {
        let path = self.dir.join("records.jsonl");
        Ok(by_source(parse_records(bytes, &path)?))
    }

    /// The size in bytes of this window's records file.
    ///
    /// # Errors
    ///
    /// Returns an error when the file cannot be inspected.
    pub(crate) fn records_bytes(&self) -> Result<u64> {
        let path = self.dir.join("records.jsonl");
        Ok(fs::metadata(&path)
            .with_context(|| format!("inspecting {}", path.display()))?
            .len())
    }

    /// Loads the optional open-item snapshot written by the delta engine.
    ///
    /// # Errors
    ///
    /// Returns an error when the snapshot exists but cannot be read or decoded.
    pub fn snapshot(&self) -> Result<Option<serde_json::Value>> {
        let path = self.dir.join("open-snapshot.json");
        match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("decoding {}", path.display()))
                .map(Some),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Opens a completed window directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the path is not a completed window directory.
    pub fn open(dir: PathBuf) -> Result<Self> {
        if !dir.is_dir() {
            bail!("window {} does not exist", dir.display());
        }
        let name = dir
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .ok_or_else(|| anyhow!("window {} has no valid name", dir.display()))?;
        let id = WindowId::parse(name)?;
        for required in ["manifest.json", "records.jsonl", "rendered.md"] {
            if !dir.join(required).is_file() {
                bail!("window {} is incomplete", dir.display());
            }
        }
        Ok(Self { id, dir })
    }
}

/// The status of an entire source or one source stream in a manifest.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Ok,
    Error,
}

impl Status {
    /// The word a person reads for this status.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
        }
    }
}

/// One source record with the source configuration that emitted it.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourcedRecord {
    pub source: String,
    pub record: Record,
}

/// Whether `later`, a record a window holds after `earlier`, a record of the same message,
/// stands for that message instead of it ([`standing`]).
///
/// A window's records are in the order the fetch received them, so a later record of a message
/// is its newer version: a store that reads the window adds the versions it lacks in that order
/// ([`crate::store::Store::versions`]), and the fetch index notes the last own record of a
/// message as the version the window delivered. A message's own record stands over any context
/// record of it, whatever their order, and a context record stands only for a message the
/// window holds no own record of.
#[must_use]
pub fn supersedes(later: &Record, earlier: &Record) -> bool {
    !later.context || earlier.context
}

/// The record that stands for each message of `records`, a window's records in its order, by
/// pointer: the newest of its own records, or the newest of its context records when it has
/// none ([`supersedes`]). The delta lists that record, and the eligibility rule and
/// `ctx eligible` judge it.
#[must_use]
pub fn standing(records: &[SourcedRecord]) -> BTreeMap<&str, &SourcedRecord> {
    let mut standing = BTreeMap::new();
    for sourced in records {
        match standing.entry(sourced.record.pointer.as_str()) {
            Entry::Vacant(slot) => {
                slot.insert(sourced);
            }
            Entry::Occupied(mut slot) => {
                if supersedes(&sourced.record, &slot.get().record) {
                    slot.insert(sourced);
                }
            }
        }
    }
    standing
}

/// Persisted details of one completed fetch window.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub version: u32,
    pub window: String,
    pub generated_at: DateTime<Utc>,
    pub window_end: DateTime<Utc>,
    pub sources: BTreeMap<String, SourceManifest>,
    pub warnings: Vec<String>,
    pub exit_status: Status,
    /// The window a `ctx fetch --replay` window delivers again ([`crate::replay`]); a fetch's
    /// own window has none, and its manifest carries no such field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_of: Option<String>,
    /// The SHA-256 of the cohort file a `ctx fetch --replay` window replays, so a later run of
    /// that cohort counts the window's origin as replayed; absent from a fetch's own window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replay_cohort: Option<String>,
}

/// Persisted status of one configured source in a fetch window.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SourceManifest {
    pub kind: String,
    pub status: Status,
    pub error: Option<String>,
    pub streams: BTreeMap<String, StreamManifest>,
}

/// Persisted status of one source stream in a fetch window.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StreamManifest {
    pub status: Status,
    pub error: Option<String>,
    pub cursor_used: Option<String>,
    pub cursor_next: Option<String>,
    pub records: usize,
    pub label: Option<String>,
    pub owner: Option<String>,
}

/// Returns the newest completed window under `windows`.
///
/// # Errors
///
/// Returns an error when no completed window exists or a directory cannot be inspected.
pub fn newest(windows: &Path) -> Result<Window> {
    completed(windows, |_| true)?
        .into_iter()
        .max_by(|left, right| left.id.cmp(&right.id))
        .ok_or_else(|| anyhow!("no completed fetch windows"))
}

/// Returns the completed window immediately before `before`, if one exists.
///
/// # Errors
///
/// Returns an error when the window directory cannot be inspected.
pub fn previous(windows: &Path, before: &WindowId) -> Result<Option<Window>> {
    if !windows.is_dir() {
        return Err(anyhow!("no completed fetch windows"));
    }
    for id in window_ids(windows)?
        .into_iter()
        .rev()
        .filter(|id| id < before)
    {
        let dir = windows.join(id.as_str());
        if is_complete(&dir) {
            return Ok(Some(Window { id, dir }));
        }
    }
    Ok(None)
}

/// Parses the lines of a records file at `path`, one record each, naming the file and the line
/// in each error.
fn parse_records(reader: impl std::io::BufRead, path: &Path) -> Result<Vec<SourcedRecord>> {
    let mut records = Vec::new();
    for (number, line) in reader.lines().enumerate() {
        let line =
            line.with_context(|| format!("reading {} line {}", path.display(), number + 1))?;
        let record = serde_json::from_str(&line)
            .with_context(|| format!("decoding {} line {}", path.display(), number + 1))?;
        records.push(record);
    }
    Ok(records)
}

/// Groups `records` by the source that emitted them, each source's in the order given.
fn by_source(records: Vec<SourcedRecord>) -> RecordsBySource {
    let mut grouped = RecordsBySource::new();
    for sourced in records {
        grouped
            .entry(sourced.source)
            .or_default()
            .push(sourced.record);
    }
    grouped
}

/// Returns the completed windows after `marker`, oldest first.
///
/// A tree with no window directory yet has nothing pending, which is not an error.
///
/// # Errors
///
/// Returns an error when the window directory cannot be inspected.
pub fn after(windows: &Path, marker: Option<&WindowId>) -> Result<Vec<Window>> {
    if !windows.is_dir() {
        return Ok(Vec::new());
    }
    let mut found = completed(windows, |id| marker.is_none_or(|marker| id > marker))?;
    found.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(found)
}

/// Lists completed windows not yet read by an index, oldest first. Already-read identifiers
/// are dropped before checking their files, so a hot reader does not stat the whole share.
pub(crate) fn unindexed(windows: &Path, indexed: &BTreeSet<String>) -> Result<Vec<Window>> {
    if !windows.is_dir() {
        return Ok(Vec::new());
    }
    let mut found = completed(windows, |id| !indexed.contains(id.as_str()))?;
    found.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(found)
}

/// Resolves `newest` or a completed window identifier into its directory.
///
/// # Errors
///
/// Returns an error when the value does not name a completed window.
pub fn resolve_arg(value: &str, windows: &Path) -> Result<PathBuf> {
    if value == "newest" {
        return newest(windows).map(|window| window.dir);
    }
    let id = WindowId::parse(value)?;
    // The caller named the window by its id, which is all the answer repeats: the directory
    // is this machine's, and a remote caller has no use for where the server keeps it.
    let dir = windows.join(id.as_str());
    if !dir.is_dir() {
        bail!("window {id} does not exist");
    }
    Window::open(dir).map(|window| window.dir)
}

pub(crate) fn stage(windows: &Path, window_end: DateTime<Utc>) -> Result<Window> {
    fs::create_dir_all(windows).with_context(|| format!("creating {}", windows.display()))?;
    for _ in 0..=u16::MAX {
        let id = WindowId::generate(window_end);
        let completed = windows.join(id.as_str());
        if completed.exists() {
            continue;
        }
        let dir = windows.join(format!(".tmp-{id}"));
        match fs::create_dir(&dir) {
            Ok(()) => return Ok(Window { id, dir }),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("creating {}", dir.display())),
        }
    }
    bail!(
        "could not allocate a unique fetch window in {}",
        windows.display()
    )
}

pub(crate) fn complete(staged: Window, windows: &Path) -> Result<Window> {
    let completed = windows.join(staged.id.as_str());
    if completed.exists() {
        bail!("window {} already exists", completed.display());
    }
    fs::File::open(&staged.dir)
        .with_context(|| format!("opening {} for sync", staged.dir.display()))?
        .sync_all()
        .with_context(|| format!("syncing {}", staged.dir.display()))?;
    fs::rename(&staged.dir, &completed).with_context(|| {
        format!(
            "moving staged window {} to {}",
            staged.dir.display(),
            completed.display()
        )
    })?;
    fs::File::open(windows)
        .with_context(|| format!("opening {} for sync", windows.display()))?
        .sync_all()
        .with_context(|| format!("syncing {}", windows.display()))?;
    Ok(Window {
        id: staged.id,
        dir: completed,
    })
}

/// The window ids the directory names, sorted; names only, with no file checked.
pub(crate) fn window_ids(windows: &Path) -> Result<Vec<WindowId>> {
    if !windows.is_dir() {
        return Ok(Vec::new());
    }
    let mut ids = Vec::new();
    for entry in fs::read_dir(windows).with_context(|| format!("reading {}", windows.display()))? {
        let entry = entry.with_context(|| format!("reading {}", windows.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(id) = WindowId::parse(name) else {
            continue;
        };
        if entry
            .file_type()
            .with_context(|| format!("inspecting {}", entry.path().display()))?
            .is_dir()
        {
            ids.push(id);
        }
    }
    ids.sort();
    Ok(ids)
}

/// Every window the directory names, sorted, complete or not; names only, with no file checked,
/// so a caller can check each window's files on threads of its own.
pub(crate) fn listed(windows: &Path) -> Result<Vec<Window>> {
    Ok(window_ids(windows)?
        .into_iter()
        .map(|id| Window {
            dir: windows.join(id.as_str()),
            id,
        })
        .collect())
}

/// The files a window holds once it is complete.
pub(crate) const COMPLETE_FILES: [&str; 3] = ["manifest.json", "records.jsonl", "rendered.md"];

/// Whether a window holds the three files that mark it complete.
pub(crate) fn is_complete(dir: &Path) -> bool {
    COMPLETE_FILES.iter().all(|required| {
        #[cfg(test)]
        COMPLETION_CHECKS.with(|checked| checked.set(checked.get() + 1));
        dir.join(required).is_file()
    })
}

fn completed(windows: &Path, include: impl Fn(&WindowId) -> bool) -> Result<Vec<Window>> {
    if !windows.is_dir() {
        return Err(anyhow!("no completed fetch windows"));
    }
    let mut found = Vec::new();
    for entry in fs::read_dir(windows).with_context(|| format!("reading {}", windows.display()))? {
        let entry = entry.with_context(|| format!("reading {}", windows.display()))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Ok(id) = WindowId::parse(name) else {
            continue;
        };
        if !include(&id) {
            continue;
        }
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspecting {}", entry.path().display()))?;
        if !file_type.is_dir() {
            continue;
        }
        let dir = entry.path();
        if is_complete(&dir) {
            found.push(Window { id, dir });
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use anyhow::{Context as _, Result};
    use chrono::{DateTime, TimeZone as _, Utc};

    use super::{Manifest, SourcedRecord, Status, Window, WindowId};
    use crate::record::Record;

    pub(super) fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
            .single()
            .unwrap_or(DateTime::UNIX_EPOCH)
    }

    pub(super) fn sourced(source: &str, pointer: &str) -> SourcedRecord {
        SourcedRecord {
            source: source.to_owned(),
            record: Record {
                pointer: pointer.to_owned(),
                stream: "C0EXAMPLE01".to_owned(),
                ts: at(11),
                label: None,
                author: None,
                author_id: None,
                thread: None,
                title: None,
                url: None,
                text: format!("the text of {pointer}"),
                aliases: Vec::new(),
                context: false,
                raw: serde_json::Value::Null,
            },
        }
    }

    /// Writes a window holding `records` in this order, generated at `generated_at`.
    pub(super) fn write_window(
        dir: &std::path::Path,
        generated_at: DateTime<Utc>,
        records: &[SourcedRecord],
    ) -> Result<()> {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = Manifest {
            version: 1,
            window: "20261025T120000Z-0000".to_owned(),
            generated_at,
            window_end: at(12),
            sources: BTreeMap::new(),
            warnings: Vec::new(),
            exit_status: Status::Ok,
            replay_of: None,
            replay_cohort: None,
        };
        std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest)?)?;
        let mut jsonl = Vec::new();
        for record in records {
            serde_json::to_writer(&mut jsonl, record)?;
            jsonl.push(b'\n');
        }
        std::fs::write(dir.join("records.jsonl"), jsonl)?;
        Ok(())
    }

    fn previous_fixture(label: &str, count: u16) -> Result<std::path::PathBuf> {
        let root =
            std::env::temp_dir().join(format!("ctx-previous-{label}-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        for number in 0..count {
            let dir = root.join(format!("20261025T120000Z-{number:04x}"));
            std::fs::create_dir(&dir)?;
            for name in ["manifest.json", "records.jsonl", "rendered.md"] {
                std::fs::write(dir.join(name), b"")?;
            }
        }
        Ok(root)
    }

    #[test]
    fn previous_checks_only_the_window_it_returns() -> Result<()> {
        let root = previous_fixture("many", 200)?;
        let before = WindowId::parse("20261025T120000Z-ffff")?;
        super::COMPLETION_CHECKS.with(|n| n.set(0));
        let found = super::previous(&root, &before)?;
        let checks = super::COMPLETION_CHECKS.with(std::cell::Cell::get);
        std::fs::remove_dir_all(&root)?;
        assert_eq!(
            found.map(|window| window.id.to_string()).as_deref(),
            Some("20261025T120000Z-00c7")
        );
        assert_eq!(checks, 3);
        Ok(())
    }

    #[test]
    fn previous_skips_an_incomplete_window() -> Result<()> {
        let root = previous_fixture("incomplete", 2)?;
        std::fs::remove_file(root.join("20261025T120000Z-0001/rendered.md"))?;
        std::fs::create_dir(root.join(".tmp-20261025T120000Z-0002"))?;
        let before = WindowId::parse("20261025T120000Z-0003")?;
        super::COMPLETION_CHECKS.with(|n| n.set(0));
        let found = super::previous(&root, &before)?;
        let checks = super::COMPLETION_CHECKS.with(std::cell::Cell::get);
        std::fs::remove_dir_all(&root)?;
        assert_eq!(
            found.map(|window| window.id.to_string()).as_deref(),
            Some("20261025T120000Z-0000")
        );
        assert_eq!(checks, 6);
        Ok(())
    }

    #[test]
    fn previous_returns_none_before_the_first_window() -> Result<()> {
        let root = previous_fixture("first", 2)?;
        let before = WindowId::parse("20261025T120000Z-0000")?;
        let found = super::previous(&root, &before)?;
        std::fs::remove_dir_all(&root)?;
        assert!(found.is_none());
        Ok(())
    }

    #[test]
    fn records_by_source_groups_a_window_in_order_at_its_fetch_time() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "ctx-memory-windows-by-source-test-{}",
            std::process::id()
        ));
        write_window(
            &dir,
            at(13),
            &[
                sourced("slack", "slack:C0EXAMPLE01/1"),
                sourced("github", "github:other-org/memory/issues/1"),
                sourced("slack", "slack:C0EXAMPLE01/2"),
            ],
        )?;
        let window = Window {
            id: WindowId::parse("20261025T120000Z-0000")?,
            dir: dir.clone(),
        };

        let replay = window.records_by_source();
        std::fs::remove_dir_all(&dir)?;
        let (fetched_at, by_source) = replay?;

        assert_eq!(
            fetched_at,
            at(13),
            "a window's records were fetched when it was generated"
        );
        let pointers = by_source
            .iter()
            .map(|(source, records)| {
                let pointers = records
                    .iter()
                    .map(|record| record.pointer.as_str())
                    .collect::<Vec<_>>();
                (source.as_str(), pointers)
            })
            .collect::<BTreeMap<_, _>>();
        assert_eq!(
            pointers,
            BTreeMap::from([
                ("github", vec!["github:other-org/memory/issues/1"]),
                ("slack", vec!["slack:C0EXAMPLE01/1", "slack:C0EXAMPLE01/2"]),
            ]),
            "each source keeps its records in the order the window holds them"
        );
        Ok(())
    }

    #[test]
    fn a_status_reads_as_its_word() {
        assert_eq!(Status::Ok.label(), "ok");
        assert_eq!(Status::Error.label(), "error");
    }
}
