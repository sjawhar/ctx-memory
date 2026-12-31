//! Local SQLite index of normalized source records, rebuilt from the fetch windows.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use fs2::FileExt as _;
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::atomic::write_replace;
use crate::config::{DataDir, StateDir};
use crate::eligibility::Eligibility;
use crate::pointer::Pointer;
use crate::record::Record;
use crate::windows::{self, Window};

mod cited;
mod dropped;
mod keep;
mod write;

#[cfg(test)]
pub(crate) use dropped::note_probe;
use dropped::RuleName;
pub use dropped::{ThreadHeld, ThreadMessages, ThreadRead};
pub use keep::Keep;
use write::left_unread;

/// The schema this build reads. A store written by another one is rebuilt from the files.
/// Schema 6 is schema 5 with each record's thread key (`thread_key` and its index).
/// Schema 7 keeps schema 6's tables and recomputes every thread key, so a configured GitHub
/// scheme's records group under their item.
/// Schema 9 combines schema 8's delivery windows with notes of records not held whole.
const SCHEMA_VERSION: u32 = 11;

/// Select the newest version of each pointer in `record`.
macro_rules! newest_version {
    () => {
        "rowid = (
             SELECT rowid FROM record
             WHERE pointer = newest.pointer
             ORDER BY last_seen DESC, rowid DESC
             LIMIT 1)"
    };
}

/// The window a read gives the message of `newest`, a row of `record`: the newest window that
/// delivered any of its versions as new. A version a window held only as context has no window,
/// so it neither hides the message's delivery nor stands for one, whatever order the windows
/// were read in. A message is held whole with every version or noted with every version, so
/// its versions are all rows of `record` here.
macro_rules! delivering_window {
    () => {
        "(SELECT MAX(window) FROM record WHERE pointer = newest.pointer)"
    };
}

/// Numbers the staging files of rebuilds that run at the same time in one process.
static NEXT_REBUILD: AtomicUsize = AtomicUsize::new(0);

/// Numbers the files live resolutions keep, so two of one source that end in the same
/// microsecond in one process, as resolves a server runs at once can, keep a file each. Padded,
/// so the files of one microsecond still sort in the order they were written.
static NEXT_RESOLVED: AtomicUsize = AtomicUsize::new(0);

/// Lets one rebuild at a time run in this process. A copy that builds its index while it
/// answers reads would otherwise replay every window once per caller, each replay reading the
/// whole share; and a replay publishes a whole database, so the last one to be published is
/// the one that stands, whatever another had added to the store meanwhile.
static REBUILDING: Mutex<()> = Mutex::new(());

/// How long a rebuild keeps trying to copy its replay into a store other connections keep
/// locked. One batch holds the store for well under a second.
const PUBLISH_PATIENCE: Duration = Duration::from_secs(60);

/// How many threads read windows for a rebuild at one time. Over a network file system each
/// read waits on the server: on one deployment's share, one reader read windows at about
/// 37 MB/s, a third of that share's 100 MiB/s limit, so four readers can reach the limit, and
/// on one CPU the reads cost the replay little besides the wait they hide.
const REPLAY_READERS: usize = 4;

/// How many windows a rebuild holds read at one time, the one it stores included. The readers
/// hold each window as its `records.jsonl`'s bytes, and the replay parses one at a time, as it
/// stores it, so this bounds what the replay holds however many windows the share has.
const REPLAY_AHEAD: usize = 8;

/// How long a writer waits for another connection's write lock before it fails: a busy timeout
/// of 5,000 ms of planned sleeps between tries, which `Store::open` sets on the store's
/// connection; the store's other connections (`usable`, `publish`) get the same 5,000 ms from
/// rusqlite's default on open (SQLite's own is no wait). SQLite counts the sleeps
/// it plans, not the time that passes, so on a starved machine, where each sleep overruns, the
/// wait can take longer in wall time. It ends when the other writer lets go or when the sleeps
/// run out, whichever comes first, so it does not wait out a writer that holds the lock longer.
/// It is short on purpose. In `ctx serve` a command that loads the index holds the server's tree
/// lock while it waits, and every other request waits behind that lock; failing after the busy
/// timeout gives the tree lock back, where a longer wait would hold up every request for as long
/// as another writer kept the index locked.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// How many bytes of `records.jsonl` a rebuild holds read at one time, the one it stores
/// included: 64 MiB, whichever of this and [`REPLAY_AHEAD`] comes first. A window larger
/// than this is read alone. The replay also holds one parsed window.
///
/// A replay that holds whole a message it had noted reads that message's line out of an older
/// window, and holds that line ([`windows::MAX_LINE_BYTES`]). [`replay_ahead_bytes`] keeps room
/// for it inside this limit rather than charging it to each window, so the windows read ahead
/// still overlap.
const REPLAY_AHEAD_BYTES: u64 = 64 << 20;

#[cfg(test)]
thread_local! {
    /// A byte limit for the rebuilds a test runs on its own thread, in place of
    /// [`REPLAY_AHEAD_BYTES`], so windows over the limit need not be 64 MiB each.
    static REPLAY_AHEAD_BYTES_IN_TEST: std::cell::Cell<Option<u64>> =
        const { std::cell::Cell::new(None) };
}

/// The byte limit of a rebuild's read-ahead for the windows it reads: the limit
/// ([`REPLAY_AHEAD_BYTES`], or a test's own) less the room [`windows::MAX_LINE_BYTES`] needs for
/// the one older line a promotion reads, so the windows and that line together stay inside the
/// limit. A limit too small to hold both leaves the windows half of it. A line longer than
/// [`windows::MAX_LINE_BYTES`] is read alone, into a buffer of its own size, and takes the
/// replay over the limit by the length it adds, as a window larger than the limit already does.
fn replay_ahead_bytes() -> u64 {
    #[cfg(test)]
    if let Some(bytes) = REPLAY_AHEAD_BYTES_IN_TEST.with(std::cell::Cell::get) {
        return bytes.saturating_sub(promotion_line_bytes(bytes));
    }
    REPLAY_AHEAD_BYTES.saturating_sub(promotion_line_bytes(REPLAY_AHEAD_BYTES))
}

/// The room a `limit` keeps for the one older line a promotion reads whole: the longest line the
/// scan buffers, or half the limit when the limit is smaller than twice that.
fn promotion_line_bytes(limit: u64) -> u64 {
    let line = u64::try_from(windows::MAX_LINE_BYTES).unwrap_or(u64::MAX);
    line.min(limit / 2)
}

/// A complete window of the share, with what a rebuild's first pass reads of it.
struct Fetched {
    /// When the fetch that wrote the window ran, from its manifest.
    at: DateTime<Utc>,
    window: Window,
    /// The size of the window's `records.jsonl`, which the read-ahead's byte limit counts.
    bytes: u64,
}

/// The share's complete windows in the order a rebuild stores them: by fetch time, then by
/// identifier. It reads each window's manifest and records size on [`REPLAY_READERS`] threads,
/// and keeps one fetch time, one window and one size for each, which no number of records makes
/// larger.
///
/// `put_all` writes the record table, where `INSERT OR IGNORE` fixes a version's fetch time at
/// its first write. `versions` and `get` read by that time and then by rowid, so the replay
/// stores the windows in fetch order. A backfill separates that order from window order: a
/// window identifier comes from the window end, and a fetch time from the manifest, so
/// `ctx fetch --window-end <past>` writes a window with an older identifier and a newer fetch
/// time.
fn fetch_order(data: &DataDir) -> Result<Vec<Fetched>> {
    let listed = windows::listed(&data.windows())?;
    let mut read = Vec::with_capacity(listed.len());
    crate::read_ahead::in_order(
        &listed,
        REPLAY_READERS,
        REPLAY_AHEAD,
        |window| {
            if !windows::is_complete(&window.dir) {
                return Ok(None);
            }
            let at = window.manifest()?.generated_at;
            Ok(Some((at, window.records_bytes()?)))
        },
        |_, fetched| {
            read.push(fetched);
            Ok(())
        },
    )?;
    let mut order = listed
        .into_iter()
        .zip(read)
        .filter_map(|(window, read)| read.map(|(at, bytes)| Fetched { at, window, bytes }))
        .collect::<Vec<_>>();
    order.sort_by(|left, right| {
        left.at
            .cmp(&right.at)
            .then_with(|| left.window.id.cmp(&right.window.id))
    });
    Ok(order)
}

/// The page cache of a rebuild's replay connection, in KiB: 64 MiB, where SQLite's default is
/// 2 MiB. Runs on a 7 GB index, alternating with 256 MiB on the same share, measured no time
/// saved by the larger cache, which took about 220 MB more of the instance's memory.
const REPLAY_CACHE_KIB: i64 = 65_536;

/// The journal mode, synchronous level and page cache setting of each rebuild's replay
/// connection, by the store it rebuilt and the point it reached: `"replaying"` as it began
/// storing windows and `"publishing"` just before the replay becomes or is copied into the
/// store, so a test can read what its replay wrote with and what it published.
#[cfg(test)]
static REPLAY_SETTINGS: Mutex<BTreeMap<(PathBuf, &str), ReplaySettings>> =
    Mutex::new(BTreeMap::new());

/// A connection's journal mode, synchronous level and page cache setting.
#[cfg(test)]
type ReplaySettings = (String, i64, i64);

/// The inode of each file [`sync_file`] wrote to the disk, so a test can tell that the file a
/// rebuild links into place was synced first.
#[cfg(all(test, unix))]
static SYNCED: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// The staging database of one rebuild, which that rebuild removes on every way out.
///
/// The file belongs to the call that made it: its name is claimed with `create_new`
/// ([`claim_staging`]), so no other run holds it, and no other run may remove it while that
/// rebuild holds the rebuild lock ([`hold_rebuild_lock`]) — it may still be writing it. A
/// successful rebuild has by then either copied the file into the store, and it is removed the
/// same way, or made it the store's own file under the store's name and removed the staging
/// name itself. A process killed during its replay removes nothing, and its lock goes with it,
/// so the next rebuild that finds no rebuild running removes the file.
struct Staging {
    path: PathBuf,
    /// The name is no longer this rebuild's: the link removed it, and another rebuild may have
    /// claimed it since, so dropping the guard removes nothing.
    released: bool,
}

impl Staging {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            released: false,
        }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// Gives up the name once the link removed it ([`move_into_place`], the one caller). A
    /// rebuild in another PID namespace with the same pid can claim the freed name while this
    /// rebuild opens the store, and the guard's removal would then delete that rebuild's replay.
    fn release(&mut self) {
        self.released = true;
    }
}

/// Claims a staging name beside the store at `path` that no other rebuild holds: its file is
/// created with `create_new`, which fails when the name exists. A pid is not unique across PID
/// namespaces, so two containers whose `ctx` runs as pid 1 draw the same names, and removing a
/// name before creating it could unlink another rebuild's live replay. SQLite opens the empty
/// file as a new database.
fn claim_staging(path: &Path, next: &AtomicUsize) -> Result<Staging> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    let pid = std::process::id();
    for _ in 0..=u16::MAX {
        let candidate = path.with_extension(format!(
            "rebuilding-{pid}-{}",
            next.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
        {
            Ok(_) => {
                let staging = Staging::new(candidate);
                // A log left beside a file of this name that is gone.
                remove_companions(staging.path())?;
                return Ok(staging);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", candidate.display()));
            }
        }
    }
    bail!("no free staging name beside {}", path.display())
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        // Nowhere to report a failure here, and the rebuild's own error is the one that
        // matters; a file left by a failed removal is collected by the next rebuild that
        // finds no rebuild running.
        let _ = remove_database(&self.path);
    }
}

/// Takes the lock every rebuild of the store at `path` holds shared, from before it creates its
/// staging file until it returns, and returns it held shared. An `flock` is freed by the kernel
/// when its process dies, however it dies. So when this call can take the lock exclusive, no
/// rebuild runs, and every staging file beside the store is one a killed rebuild left, as large
/// as the index: it removes them first. When it cannot, a rebuild runs, and a later rebuild
/// removes them.
///
/// The guarantee holds on a local file system. On NFS, Linux emulates `flock` with POSIX locks,
/// which belong to the process, so two rebuilds in one process do not exclude each other there.
///
/// A lock that cannot be opened or taken must not stop the rebuild, which would leave no index
/// at all: this call then skips the sweep and returns no lock. That is left only for a file
/// system that refuses locks, which also refuses the exclusive lock every sweep needs, or a
/// directory this process cannot write, where it cannot create its staging file either. A lock
/// file another user made is opened to read, since an `flock` needs no write access.
fn hold_rebuild_lock(path: &Path) -> Option<fs::File> {
    // Not `rebuilding-…`, so the sweep below never lists it.
    let lock_path = path.with_extension("rebuild-lock");
    let lock = path
        .parent()
        .map_or(Ok(()), fs::create_dir_all)
        .and_then(|()| {
            fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&lock_path)
        })
        // An flock needs no write access: a lock file another user made is opened to read.
        .or_else(|_| fs::File::open(&lock_path))
        .ok()?;
    // Contended or refused, the sweep is skipped either way.
    if lock.try_lock_exclusive().is_ok() {
        remove_staging_files(path);
    }
    // Linux does not turn an exclusive lock into a shared one at once, and nothing needs it: a
    // rebuild creates its staging file only after it holds the lock shared.
    lock.lock_shared().ok()?;
    Some(lock)
}

/// Removes every staging database beside the store at `path`, and the files beside each. A file
/// that cannot be removed now is tried again by the next rebuild; it must not stop this one,
/// which would leave no index at all.
fn remove_staging_files(path: &Path) {
    let (Some(dir), Some(stem)) = (
        path.parent(),
        path.file_stem().and_then(|stem| stem.to_str()),
    ) else {
        return;
    };
    let prefix = format!("{stem}.rebuilding-");
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(&prefix))
        {
            let _ = remove_file(&entry.path());
        }
    }
}

/// SQLite-backed local record index.
pub struct Store {
    conn: Connection,
    sources: PathBuf,
    resolved: PathBuf,
    /// The data directory's windows, which hold the bodies of the messages the index notes
    /// without one.
    windows: PathBuf,
    rebuilt: Option<Rebuilt>,
    /// The name of the reader's eligibility rule: a thread's notes another rule made are read
    /// back for this one to judge ([`Store::thread_messages`]).
    rule: RuleName,
    /// The messages this load has already said stay noted, so each is said once however many
    /// steps of the load meet it ([`Store::say_kept_noted`]).
    said: Mutex<BTreeSet<String>>,
}

/// What a rebuild did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// Whether the replay's own file became the store ([`move_into_place`]), rather than being
    /// copied into the store's file ([`publish`]).
    pub linked: bool,
}

/// Each source's verbatim declaration, kept with the windows so a rebuild restores it.
#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Sources {
    version: u32,
    sources: BTreeMap<String, SourceEntry>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SourceEntry {
    verbatim: bool,
}

/// One record a live resolution obtained, as one line of a file in the state directory.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Resolved {
    fetched_at: DateTime<Utc>,
    source: String,
    verbatim: Option<bool>,
    record: Record,
}

impl Store {
    /// Opens the tree's index, rebuilding it from the files when it is missing or stale, and
    /// reads into it every completed window it has not read yet. What it holds whole of each
    /// window `keep` decides; it notes the rest, which a read reads from its window ([`Keep`]).
    /// Then it retries each message a window should have held whole but could not
    /// ([`Store::retry_stuck`]), and holds whole each message `keep` cites that the index still
    /// notes, as a record written after the index was built can cite one ([`Store::hold_cited`]).
    /// Those two are bookkeeping: when another process keeps the write lock past SQLite's five
    /// seconds, each is said on standard error and left for the next load, and the load goes on.
    ///
    /// The fetch writes windows and never a machine's store, so that read is what keeps a store
    /// built before the newest windows answering from them. Each read window is recorded by
    /// its identifier, so a later backfill with an older identifier is read too.
    ///
    /// One caller rebuilds and the rest wait for it ([`REBUILDING`]), because a copy that
    /// builds its index while it answers reads would otherwise read the whole share once per
    /// caller. A caller that waited opens what the rebuild published rather than replaying
    /// the share again.
    ///
    /// A store some of whose messages another eligibility rule than `keep`'s noted, as after an
    /// edit of the rule, or another release of ctx noted, is not rebuilt for it: a rebuild would
    /// hold the caller for as long as replaying the share takes. Its thread reads give `keep`'s
    /// rule every message of a thread that other rule or release noted to judge instead
    /// ([`Store::thread_messages`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be opened, replayed, or replaced, or a window
    /// cannot be read into it.
    pub fn load(data: &DataDir, state: &StateDir, keep: &Keep<'_>) -> Result<Self> {
        let mut store = if usable(&state.store())? {
            Self::open(&state.store(), data, &state.resolved())?
        } else {
            let building = REBUILDING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let store = if usable(&state.store())? {
                Self::open(&state.store(), data, &state.resolved())
            } else {
                Self::rebuild(data, state, keep)
            };
            drop(building);
            store?
        };
        store.rule = RuleName::of(keep.rule_fingerprint());
        store.read_share(data, keep)?;
        // Both write on a load that otherwise only reads, and in `ctx serve` the command holds
        // the tree while they run. So they do not wait for another process's write lock at all:
        // each tries once, and what it leaves is bookkeeping the next load does again.
        store.without_waiting("retrying the stuck messages", Self::retry_stuck)?;
        store.without_waiting("holding the cited messages whole", |store| {
            store.hold_cited(keep)
        })?;
        Ok(store)
    }

    /// Whether [`Store::load`] would rebuild the index in `state` from the share: it is
    /// missing, or another schema wrote it.
    ///
    /// # Errors
    ///
    /// Returns an error when the index's file cannot be read.
    pub fn needs_rebuild(state: &StateDir) -> Result<bool> {
        Ok(!usable(&state.store())?)
    }

    /// Opens a store at `path`, creating its parent directory and schema when needed, and
    /// takes the share's verbatim declarations into its cache.
    ///
    /// `data` is the data directory: its `sources.json` keeps each source's verbatim
    /// declaration, and its windows hold the bodies of the messages the index notes without one.
    /// `resolved` is the local directory holding the records live resolution obtained. An open
    /// store answers with the declarations that file holds now, so a source the fetch job
    /// declared after this machine built its index is not treated as one nothing has declared.
    /// A source the file does not name keeps what the store learned, which is what a live
    /// resolve wrote. This call writes the schema version straight away, so a caller that
    /// wants the store at `path` to hold a complete replay builds it elsewhere and links or
    /// copies it in, as [`Store::rebuild`] does.
    /// It does not validate an existing store's version or recompute its keys; use
    /// [`Store::load`] for a saved cache. A store it opens reads as the rule that keeps every
    /// message would ([`Store::thread_messages`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the parent cannot be created, SQLite cannot open or configure the
    /// database, the schema cannot be created, or the declarations cannot be read or cached.
    pub fn open(path: &Path, data: &DataDir, resolved: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)
            .context("setting how long the store waits for another writer")?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .context("enabling SQLite write-ahead logging")?;
        conn.pragma_update(None, "synchronous", "FULL")
            .context("enabling full SQLite synchronization")?;
        conn.execute_batch(&format!(
            "
            CREATE TABLE IF NOT EXISTS record (
                pointer TEXT NOT NULL,
                version TEXT NOT NULL,
                scheme TEXT NOT NULL,
                source TEXT NOT NULL,
                stream TEXT NOT NULL,
                thread TEXT,
                thread_key TEXT NOT NULL,
                ts TEXT NOT NULL,
                fetched_at TEXT NOT NULL,
                last_seen TEXT NOT NULL,
                window TEXT,
                json TEXT NOT NULL,
                PRIMARY KEY (pointer, version)
            );
            CREATE INDEX IF NOT EXISTS record_thread ON record(thread);
            CREATE INDEX IF NOT EXISTS record_thread_key ON record(thread_key, ts);
            CREATE INDEX IF NOT EXISTS record_source_ts ON record(source, ts);
            CREATE INDEX IF NOT EXISTS record_author
                ON record(json_extract(json, '$.author_id'), ts);
            CREATE TABLE IF NOT EXISTS source_metadata (
                source TEXT PRIMARY KEY,
                verbatim INTEGER NOT NULL CHECK (verbatim IN (0, 1))
            );
            CREATE TABLE IF NOT EXISTS indexed (
                window TEXT PRIMARY KEY
            );
            {}
            ",
            dropped::SCHEMA
        ))
        .context("creating record store schema")?;
        // Written only when it differs, so opening a current store takes no write lock.
        let version: u32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("reading the store's schema version")?;
        if version != SCHEMA_VERSION {
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)
                .context("writing the store's schema version")?;
        }
        let store = Self {
            conn,
            sources: data.sources(),
            resolved: resolved.to_path_buf(),
            windows: data.windows(),
            rebuilt: None,
            rule: RuleName::of(Eligibility::off().fingerprint()),
            said: Mutex::new(BTreeSet::new()),
        };
        store.take_declarations()?;
        Ok(store)
    }

    /// Replaces the tree's store with one replayed from every file that holds records.
    ///
    /// Those files are the completed windows in the data directory and the records live
    /// resolution kept in the state directory; the store is an index of them and carries
    /// nothing they do not. The replay runs in a staging file and is published only once it is
    /// complete, so an interrupted rebuild leaves the old index and is retried rather than
    /// answering from half the history. A store that holds an index gets the replay copied into
    /// its own file in one SQLite transaction, so a connection that already holds it open reads
    /// the old index or the new one in that same file. Where there is no store, or only an empty
    /// file a failed copy left, the replay's own file becomes the store, so the disk holds the
    /// index once rather than twice ([`missing_or_empty`]). Opening the replay takes the
    /// share's verbatim declarations, so what a live resolve learned here survives only for a
    /// source the share does not declare.
    ///
    /// The replay holds the records of at most [`REPLAY_AHEAD`] windows, or
    /// [`REPLAY_AHEAD_BYTES`] of them, at a time, the one it stores included, which
    /// [`REPLAY_READERS`] threads read in order. What it holds therefore does not grow with the
    /// number of windows on the share, and `tests/rebuild_bounded.rs` pins that bound. The
    /// records live resolution kept are the one exception, and the comment beside them gives the
    /// reason. The store returned says, in [`Store::rebuilt`], how the replay became the store.
    ///
    /// The staging file is this call's alone until it is published, and a replay that fails
    /// is thrown away, so the replay writes it with no journal, no sync and a large page cache
    /// ([`Store::replay_unjournaled`]). It makes it a write-ahead-log database again
    /// ([`Store::replay_journaled`]), and syncs it to the disk before it links it into place.
    ///
    /// # Errors
    ///
    /// Returns an error when a window or resolved file cannot be read, or the replay cannot be
    /// written, linked or copied into place.
    pub fn rebuild(data: &DataDir, state: &StateDir, keep: &Keep<'_>) -> Result<Self> {
        let path = state.store();
        // Declared before `staging`, so the lock is let go only after `Staging` removes its file.
        // `None` when the file system refuses locks: the rebuild goes on without one.
        let _rebuilding = hold_rebuild_lock(&path);
        // One staging file per rebuild, claimed so that no two rebuilds share one: two may run
        // at once, each holding the lock shared, in one process or in containers whose pids
        // repeat. The guard removes this call's own file on every way out, so a replay that
        // fails leaves nothing behind.
        let mut staging = claim_staging(&path, &NEXT_REBUILD)?;
        let linked = {
            let store = Self::open(staging.path(), data, &state.resolved())?;
            store.replay_unjournaled()?;
            let order = fetch_order(data)?;
            // `read_resolved` holds every resolved record at one time, and this replay keeps
            // that. The resolved directory is part of the state directory. A Cloud Run
            // execution of the fetch job starts with an empty state directory, so the
            // workload that rebuilds reads no resolved record. The bound of this function is
            // against the number of windows.
            let mut resolved = read_resolved(&state.resolved())?;
            for entry in &resolved {
                if let Some(verbatim) = entry.verbatim {
                    store.cache_source_verbatim(&entry.source, verbatim)?;
                }
            }
            resolved.sort_by_key(|entry| entry.fetched_at);
            let mut resolved = resolved.into_iter().peekable();
            #[cfg(test)]
            store.note_replay_settings(&path, "replaying")?;
            // A resolved record of a message whose noted versions cannot all be read is left
            // out, said on standard error, and replayed by the next rebuild.
            let replay_resolved = |entry: Resolved| -> Result<()> {
                let record = std::slice::from_ref(&entry.record);
                if store.promote_rebuild(record, &[true])?.is_empty() {
                    store.put_all(&entry.source, record, entry.fetched_at)?;
                }
                Ok(())
            };
            crate::read_ahead::in_order_within(
                &order,
                REPLAY_READERS,
                REPLAY_AHEAD,
                replay_ahead_bytes(),
                |fetched| fetched.bytes,
                |fetched| Ok(fetched.window.records_file()),
                |fetched, file| {
                    // Parsed here, one window at a time: a window's records parsed take several
                    // times its file's bytes, which is what the readers hold of the others. A
                    // window that cannot be read or parsed is left out and left unread, for the
                    // next load to read; the rest of the share is replayed.
                    let by_source =
                        match file.and_then(|file| fetched.window.records_grouped_from(&file)) {
                            Ok(by_source) => by_source,
                            Err(error) => {
                                left_unread(&fetched.window.id, &error);
                                return Ok(());
                            }
                        };
                    // A resolved record of an earlier fetch goes in first, as it would have in
                    // a store that read the fetches one at a time.
                    while let Some(entry) = resolved.next_if(|entry| entry.fetched_at < fetched.at)
                    {
                        replay_resolved(entry)?;
                    }
                    for (source, records) in by_source {
                        store.put_rebuild(
                            &source,
                            &records,
                            fetched.at,
                            &fetched.window.id,
                            keep,
                        )?;
                    }
                    store.mark_indexed(&fetched.window.id)?;
                    Ok(())
                },
            )?;
            for entry in resolved {
                replay_resolved(entry)?;
            }
            store.replay_journaled()?;
            #[cfg(test)]
            store.note_replay_settings(&path, "publishing")?;
            if missing_or_empty(&path)? {
                store.checkpoint(staging.path())?;
                store.close(staging.path())?;
                // The replay wrote with no sync, and a link must not give the store pages that
                // are still only in memory.
                sync_file(staging.path())?;
                move_into_place(&mut staging, &path)?
            } else {
                publish(&store.conn, &path)?;
                false
            }
        };
        let mut store = Self::open(&path, data, &state.resolved())?;
        store.rebuilt = Some(Rebuilt { linked });
        Ok(store)
    }

    /// What the rebuild that made this store did, or `None` for a store opened as it was.
    #[must_use]
    pub fn rebuilt(&self) -> Option<Rebuilt> {
        self.rebuilt
    }

    /// Readies a rebuild's staging connection for the replay: no journal, no sync, and a page
    /// cache of [`REPLAY_CACHE_KIB`]. Nothing else opens the staging file, a replay that fails
    /// is thrown away, and only a complete replay is published, so a journal could only restore
    /// a file nobody keeps, and each of the replay's commits would sync it for nothing.
    fn replay_unjournaled(&self) -> Result<()> {
        self.conn
            .pragma_update(None, "journal_mode", "OFF")
            .context("turning the replay's journal off")?;
        self.conn
            .pragma_update(None, "synchronous", "OFF")
            .context("turning the replay's sync off")?;
        self.conn
            .pragma_update(None, "cache_size", -REPLAY_CACHE_KIB)
            .context("setting the replay's page cache")
    }

    /// Makes a complete replay a write-ahead-log database again, as every store is. [`publish`]
    /// copies page one with its mode, so a store it creates takes this mode, and a replay linked
    /// into place is a store with nothing left to switch. Sync stays off: nothing is written
    /// through this connection after it but a checkpoint, a replay that is linked is synced
    /// whole just before the link ([`sync_file`]), and a copy is made durable by the store's
    /// own connection that [`publish`] writes through.
    fn replay_journaled(&self) -> Result<()> {
        let mode: String = self
            .conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))
            .context("putting the replay back in write-ahead-log mode")?;
        if !mode.eq_ignore_ascii_case("wal") {
            bail!("the replay stayed in journal mode {mode}, not write-ahead logging");
        }
        Ok(())
    }

    /// Notes this connection's journal mode, synchronous level and page cache setting as the
    /// replay that rebuilds the store at `store`, at `point` ([`REPLAY_SETTINGS`]).
    #[cfg(test)]
    fn note_replay_settings(&self, store: &Path, point: &'static str) -> Result<()> {
        let journal: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        let synchronous: i64 = self
            .conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))?;
        let cache: i64 = self
            .conn
            .pragma_query_value(None, "cache_size", |row| row.get(0))?;
        REPLAY_SETTINGS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((store.to_path_buf(), point), (journal, synchronous, cache));
        Ok(())
    }

    /// Copies every page the store's write-ahead log holds into the database file, while the
    /// log stays beside it until [`Store::close`]. SQLite checkpoints on close as well, but when
    /// that checkpoint cannot finish, as on a full disk, it leaves the log beside the file and
    /// reports nothing.
    fn checkpoint(&self, path: &Path) -> Result<()> {
        let (busy, log, checkpointed): (i64, i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(FULL)", params![], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })
            .with_context(|| format!("checkpointing {}", path.display()))?;
        if busy != 0 || log != checkpointed {
            bail!(
                "{} kept frames of its write-ahead log that a checkpoint did not copy",
                path.display()
            );
        }
        Ok(())
    }

    /// Closes a store whose log [`Store::checkpoint`] copied in full and removes the files
    /// SQLite keeps beside it, so the database file can take another name.
    fn close(self, path: &Path) -> Result<()> {
        self.conn
            .close()
            .map_err(|(_, error)| error)
            .with_context(|| format!("closing {}", path.display()))?;
        remove_companions(path)
    }

    /// Keeps the records one live resolution obtained, so a rebuilt index still holds them.
    ///
    /// They are written to this machine's state directory, never to the shared data directory:
    /// `ctx resolve` and `ctx cite verify` are read commands, and only the fetch job writes the
    /// share.
    ///
    /// # Errors
    ///
    /// Returns an error when the resolved file cannot be written or SQLite cannot be updated.
    pub fn put_resolved(
        &self,
        source: &str,
        verbatim: Option<bool>,
        records: &[Record],
        fetched_at: DateTime<Utc>,
    ) -> Result<usize> {
        if let Some(verbatim) = verbatim {
            self.cache_source_verbatim(source, verbatim)?;
        }
        if !records.is_empty() {
            let mut jsonl = Vec::new();
            for record in records {
                serde_json::to_writer(
                    &mut jsonl,
                    &Resolved {
                        fetched_at,
                        source: source.to_owned(),
                        verbatim,
                        record: record.clone(),
                    },
                )
                .with_context(|| format!("serializing resolved record {}", record.pointer))?;
                jsonl.push(b'\n');
            }
            let name = format!(
                "{}-{}-{:010}-{source}.jsonl",
                fetched_at.format("%Y%m%dT%H%M%S%.6fZ"),
                std::process::id(),
                NEXT_RESOLVED.fetch_add(1, Ordering::Relaxed)
            );
            write_replace(&self.resolved.join(name), &jsonl)?;
        }
        self.put_all(source, records, fetched_at)
    }

    /// Stores whether a source's records are verbatim, as declared in its protocol hello, in
    /// this machine's index and beside the windows ([`write_source_verbatim`]).
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite or the source file cannot be written.
    pub fn set_source_verbatim(&self, source: &str, verbatim: bool) -> Result<()> {
        self.cache_source_verbatim(source, verbatim)?;
        write_source_verbatim(&self.sources, source, verbatim)
    }

    /// Notes a source's verbatim declaration in this machine's index only.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot persist the source metadata.
    pub fn cache_source_verbatim(&self, source: &str, verbatim: bool) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO source_metadata(source, verbatim) VALUES (?1, ?2)
                 ON CONFLICT(source) DO UPDATE SET verbatim = excluded.verbatim",
                params![source, verbatim],
            )
            .with_context(|| format!("storing metadata for source {source}"))?;
        Ok(())
    }

    /// Takes the share's verbatim declarations into the cache, so an open store answers with
    /// what `sources.json` holds now rather than only what it held when the index was built.
    ///
    /// A source the share declares overrides the cache: the fetch job writes that file, and its
    /// declaration is the authority on whether a source's records are its own words. A source
    /// the share does not name keeps the cache, which is what a live resolve on this machine
    /// learned and wrote to `resolved/`. Only a declaration the cache does not hold yet is
    /// written, so opening a store whose cache is current takes no write lock.
    ///
    /// # Errors
    ///
    /// Returns an error when the declarations cannot be read or SQLite cannot cache them.
    fn take_declarations(&self) -> Result<()> {
        for (source, verbatim) in read_sources(&self.sources)? {
            if self.source_verbatim(&source)? != Some(verbatim) {
                self.cache_source_verbatim(&source, verbatim)?;
            }
        }
        Ok(())
    }

    /// Returns the stored verbatim declaration for one source.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the source metadata.
    pub fn source_verbatim(&self, source: &str) -> Result<Option<bool>> {
        self.conn
            .query_row(
                "SELECT verbatim FROM source_metadata WHERE source = ?1",
                [source],
                |row| row.get(0),
            )
            .optional()
            .with_context(|| format!("reading metadata for source {source}"))
    }

    /// Looks up the version of one canonical pointer that the newest fetch returned. A message
    /// the index notes without its body is read from its window, and nothing is written
    /// ([`Keep`]).
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, the stored JSON is invalid, or the windows
    /// directory or a window cannot be read.
    pub fn get(&self, pointer: &Pointer) -> Result<Option<Record>> {
        Ok(self
            .get_sourced(&pointer.to_string())?
            .map(|(_, record)| record))
    }

    /// [`Store::get`] by the pointer's text, with the id of the source that first delivered that
    /// version.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, the stored JSON is invalid, or the windows
    /// directory or a window cannot be read.
    pub fn get_sourced(&self, pointer: &str) -> Result<Option<(String, Record)>> {
        Ok(self
            .stored(pointer)?
            .map(|stored| (stored.source, stored.record)))
    }

    /// Reads multiple tables against the same SQLite snapshot without a write lock.
    fn reading<T>(&self, read: impl FnOnce() -> Result<T>) -> Result<T> {
        if !self.conn.is_autocommit() {
            return read();
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Deferred)
            .context("starting a read of the store")?;
        let value = read()?;
        transaction
            .commit()
            .context("finishing a read of the store")?;
        Ok(value)
    }

    /// Runs `step`, a bookkeeping step named `named`, without waiting for another connection's
    /// write lock: where a read gives SQLite's five seconds ([`BUSY_TIMEOUT`]), this tries once.
    /// A lock another process holds is said on standard error and left for the next load, since
    /// the load's own answer needs none of this, and in `ctx serve` the command holds the tree
    /// while it runs.
    fn without_waiting(&self, named: &str, step: impl FnOnce(&Self) -> Result<()>) -> Result<()> {
        self.conn
            .busy_timeout(Duration::ZERO)
            .context("setting the bookkeeping step's wait for another writer")?;
        let done = step(self);
        self.conn
            .busy_timeout(BUSY_TIMEOUT)
            .context("restoring how long the store waits for another writer")?;
        match done {
            Err(error) if is_busy(&error) => {
                eprintln!(
                    "ctx: {named} waits for the next load, as another process holds the index's \
                     write lock: {error:#}"
                );
                Ok(())
            }
            done => done,
        }
    }

    /// Returns every stored version of one pointer with the fetch time that first saw it,
    /// oldest first. A message the index notes without its body is read from its windows, and
    /// nothing is written.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored value is invalid, or the windows
    /// directory or a window cannot be read.
    pub fn versions(&self, pointer: &Pointer) -> Result<Vec<(DateTime<Utc>, Record)>> {
        self.reading(|| self.versions_of(&pointer.to_string()))
    }

    fn versions_of(&self, pointer: &str) -> Result<Vec<(DateTime<Utc>, Record)>> {
        let mut statement = self
            .conn
            .prepare(
                "SELECT fetched_at, json FROM record WHERE pointer = ?1
                 ORDER BY fetched_at ASC, rowid ASC",
            )
            .context("preparing version lookup")?;
        let rows = statement
            .query_map([pointer], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .context("reading record versions from store")?
            .collect::<rusqlite::Result<Vec<_>>>()
            .context("collecting record versions")?;
        if rows.is_empty() {
            // A noted message's rows, in a whole index's rowid order, which is its order by first
            // fetch time.
            return self
                .noted_rows(&BTreeSet::from([pointer.to_owned()]))?
                .into_iter()
                .map(|row| Ok((decode_time(&row.fetched_at)?, row.record)))
                .collect();
        }
        rows.into_iter()
            .map(|(fetched_at, json)| Ok((decode_time(&fetched_at)?, decode_record(&json)?)))
            .collect()
    }

    /// Returns the newest version of the parent and replies for a thread, ordered by
    /// occurrence time. The noted messages among them are read from their windows, and nothing
    /// is written.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored record JSON value is invalid, or the
    /// windows directory or a window cannot be read.
    pub fn thread(&self, thread: &Pointer) -> Result<Vec<Record>> {
        self.reading(|| Ok(self.thread_of(&thread.to_string(), None)?.records))
    }

    /// [`Store::thread`] for a quote check, which searches the thread around the message it
    /// cites: a noted message of the thread other than `named` one of whose versions cannot be
    /// read, as after an edit of the share by hand, is left out, and returned with why, naming
    /// its window, so the check can still find a quote in the messages it can read. A read of
    /// `named` itself fails as any read that names a noted message does.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored record JSON value is invalid, the
    /// windows directory cannot be read, or `named` cannot be read.
    pub fn thread_readable(&self, thread: &Pointer, named: &str) -> Result<ThreadRead> {
        self.reading(|| self.thread_of(&thread.to_string(), Some(named)))
    }

    /// The thread's newest versions, as [`Store::thread`] reads them, or, given `named`, as
    /// [`Store::thread_readable`] reads them.
    fn thread_of(&self, thread: &str, named: Option<&str>) -> Result<ThreadRead> {
        let mut statement = self
            .conn
            .prepare(concat!(
                "SELECT json FROM record AS newest
                 WHERE (pointer = ?1 OR thread = ?1) AND ",
                newest_version!(),
                " ORDER BY ts ASC, pointer ASC"
            ))
            .context("preparing thread lookup")?;
        let rows = statement
            .query_map([thread], |row| row.get::<_, String>(0))
            .context("reading thread from store")?;
        let mut records = rows
            .collect::<rusqlite::Result<Vec<String>>>()
            .context("collecting thread records")?
            .iter()
            .map(|record| decode_record(record))
            .collect::<Result<Vec<_>>>()?;
        let noted = self.noted_in_thread(thread)?;
        let (newest, unreadable) = match named {
            None => (self.newest_noted(&noted)?, BTreeMap::new()),
            Some(named) => {
                let (newest, unreadable) = self.newest_noted_readable(&noted)?;
                if let Some(why) = unreadable.get(named) {
                    bail!("reading {named}, which the index notes without its body: {why}");
                }
                (newest, unreadable)
            }
        };
        records.extend(
            newest.into_values().map(|row| row.record).filter(|record| {
                record.pointer == thread || record.thread.as_deref() == Some(thread)
            }),
        );
        records.sort_by(|left, right| (left.ts, &left.pointer).cmp(&(right.ts, &right.pointer)));
        Ok(ThreadRead {
            records,
            unreadable: unreadable
                .into_iter()
                .map(|(pointer, why)| format!("{pointer}: {why}"))
                .collect(),
        })
    }

    /// The newest version of each message in a thread that the reader's eligibility rule is to
    /// judge, in source-time order: each message the index holds whole, and each another rule
    /// noted, read from its window without writing, since the reader's rule may keep it.
    /// [`Store::thread_messages`] also counts the ones the reader's rule drops.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored record cannot be decoded, or the
    /// windows directory or a window cannot be read.
    pub fn thread_records(&self, key: &str) -> Result<Vec<Record>> {
        Ok(self
            .reading(|| self.thread_rows(key))?
            .into_iter()
            .map(|stored| stored.record)
            .collect())
    }

    /// The messages for eligibility judgment, including notes made by another rule.
    fn thread_rows(&self, key: &str) -> Result<Vec<Stored>> {
        let mut rows = self.held_in_thread(key)?;
        rows.extend(self.judged_in_thread(key)?);
        rows.sort_by(|left, right| {
            (left.record.ts, &left.record.pointer).cmp(&(right.record.ts, &right.record.pointer))
        });
        Ok(rows)
    }

    fn held_in_thread(&self, key: &str) -> Result<Vec<Stored>> {
        let mut statement = self
            .conn
            .prepare_cached(concat!(
                "SELECT source, ",
                delivering_window!(),
                ", json FROM record AS newest WHERE thread_key = ?1 AND ",
                newest_version!(),
                " ORDER BY ts ASC, pointer ASC"
            ))
            .context("preparing the stored thread lookup")?;
        let rows = statement.query_map([key], stored_row)?;
        rows.map(|row| decode_stored(row?)).collect()
    }

    /// The newest version of one message, with its source and the newest window that delivered
    /// any of its versions as a new message, or `None` when the store holds none.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read or the stored record cannot be decoded.
    pub fn stored(&self, pointer: &str) -> Result<Option<Stored>> {
        self.reading(|| {
            let whole = self
                .conn
                .prepare_cached(concat!(
                    "SELECT source, ",
                    delivering_window!(),
                    ", json FROM record AS newest WHERE pointer = ?1
                         ORDER BY last_seen DESC, rowid DESC LIMIT 1",
                ))
                .context("preparing the stored message lookup")?
                .query_row([pointer], stored_row)
                .optional()
                .context("reading a stored message")?;
            if let Some(whole) = whole {
                return Ok(Some(decode_stored(whole)?));
            }
            Ok(self.newest_one(pointer)?.map(dropped::Row::into_stored))
        })
    }

    /// Who wrote the newest version of one message, where, and when, read from the store's
    /// columns and two JSON fields rather than the whole record, or `None` when the store holds
    /// none. The joins ask this of every pointer a candidate record cites.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read.
    pub fn authorship(&self, pointer: &str) -> Result<Option<Authorship>> {
        self.reading(|| {
            let found = self
                .conn
                .prepare_cached(
                    "SELECT source, stream, thread_key, ts, json_extract(json, '$.author'),
                        json_extract(json, '$.author_id')
                 FROM record WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC LIMIT 1",
                )
                .context("preparing the authorship lookup")?
                .query_row([pointer], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                    ))
                })
                .optional()
                .context("reading a message's authorship")?;
            if let Some((source, stream, thread_key, ts, author, author_id)) = found {
                return Ok(Some(Authorship {
                    source,
                    stream,
                    thread_key,
                    ts: decode_time(&ts)?,
                    author,
                    author_id,
                }));
            }
            Ok(self.newest_one(pointer)?.map(|row| {
                let source = row.source;
                let record = row.record;
                Authorship {
                    source,
                    thread_key: record.thread_key(),
                    stream: record.stream,
                    ts: record.ts,
                    author: record.author,
                    author_id: record.author_id,
                }
            }))
        })
    }

    /// The newest version of each message `sources` delivered whose time is within `from` and
    /// `to`, inclusive, oldest first: the Calendar events a meeting's notes may belong to.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read or a stored record cannot be decoded.
    pub fn delivered_between(
        &self,
        sources: &[String],
        from: DateTime<Utc>,
        to: DateTime<Utc>,
    ) -> Result<Vec<Stored>> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        self.reading(|| {
            let in_sources = (0..sources.len())
                .map(|index| format!("?{}", index + 3))
                .collect::<Vec<_>>()
                .join(", ");
            let mut statement = self
                .conn
                .prepare(&format!(
                    "SELECT source, {}, json FROM record AS newest
                 WHERE source IN ({in_sources}) AND ts >= ?1 AND ts <= ?2 AND {}
                 ORDER BY ts ASC, pointer ASC",
                    delivering_window!(),
                    newest_version!()
                ))
                .context("preparing the lookup by time")?;
            // The stored times are RFC 3339 text, which sorts as time only when it is written
            // alike: a minute either side takes in what a fraction of a second writes after the
            // seconds, and the decoded times are compared here.
            let wide_from = (from - chrono::Duration::minutes(1)).to_rfc3339();
            let wide_to = (to + chrono::Duration::minutes(1)).to_rfc3339();
            let parameters: Vec<&str> = [wide_from.as_str(), wide_to.as_str()]
                .into_iter()
                .chain(sources.iter().map(String::as_str))
                .collect();
            let rows = statement.query_map(rusqlite::params_from_iter(&parameters), stored_row)?;
            let mut found = Vec::new();
            for row in rows {
                let stored = decode_stored(row?)?;
                if stored.record.ts >= from && stored.record.ts <= to {
                    found.push(stored);
                }
            }
            let mut notes = self
                .conn
                .prepare(&format!(
                    "SELECT DISTINCT pointer FROM dropped
             WHERE source IN ({in_sources}) AND ts >= ?1 AND ts <= ?2"
                ))
                .context("preparing noted messages by time")?;
            let pointers = notes
                .query_map(rusqlite::params_from_iter(&parameters), |row| row.get(0))?
                .collect::<rusqlite::Result<BTreeSet<String>>>()?;
            found.extend(
                self.newest_noted(&pointers)?
                    .into_values()
                    .filter(|row| {
                        sources.contains(&row.source)
                            && row.record.ts >= from
                            && row.record.ts <= to
                    })
                    .map(dropped::Row::into_stored),
            );
            found.sort_by(|left, right| {
                (left.record.ts, &left.record.pointer)
                    .cmp(&(right.record.ts, &right.record.pointer))
            });
            Ok(found)
        })
    }

    /// The thread key of the newest stored version of a message, whether the index holds it
    /// whole or notes it.
    ///
    /// A thread view asks this of every message an answer lists and every pointer a record
    /// cites, so the statement is prepared once per connection.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read.
    pub fn thread_key_of(&self, pointer: &str) -> Result<Option<String>> {
        self.reading(|| {
            let whole = self
                .conn
                .prepare_cached(
                    "SELECT thread_key FROM record WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC LIMIT 1",
                )
                .context("preparing the thread-key lookup")?
                .query_row([pointer], |row| row.get(0))
                .optional()
                .context("reading a message's thread key")?;
            match whole {
                Some(key) => Ok(Some(key)),
                None => self.noted_thread_key(pointer),
            }
        })
    }

    /// The newest text the records `author_id` wrote, under one of `schemes`, hold at `path`, a
    /// JSON path into the stored record such as `$.author`: the newest that is neither empty nor
    /// the author's id, which a source writes when it could not learn the name.
    ///
    /// The index on `author_id` answers it from that author's own records, newest first, so it
    /// reads only the ones the answer passes over, never the whole store. Every caller names
    /// Slack schemes, and no eligibility rule judges Slack, so the index holds every record of
    /// them whole and none is a note.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the records.
    pub fn authored(
        &self,
        schemes: &[String],
        author_id: &str,
        path: &str,
    ) -> Result<Option<String>> {
        if schemes.is_empty() {
            return Ok(None);
        }
        let mut statement = self
            .conn
            .prepare(&authored_query(
                schemes.len(),
                "ORDER BY ts DESC, rowid DESC LIMIT 1",
            ))
            .context("preparing the author name lookup")?;
        let parameters = [author_id, path]
            .into_iter()
            .chain(schemes.iter().map(String::as_str));
        let value: Option<String> = statement
            .query_row(rusqlite::params_from_iter(parameters), |row| row.get(0))
            .optional()
            .with_context(|| format!("reading what {author_id}'s records hold at {path}"))?;
        Ok(value.map(|value| value.trim().to_owned()))
    }

    /// Every text the records `author_id` wrote, under one of `schemes`, hold at `path`, as
    /// [`Store::authored`] reads one: each distinct one that is neither empty nor the author's
    /// id, in no particular order. The index on `author_id` answers it from that author's own
    /// records.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the records.
    pub fn authored_all(
        &self,
        schemes: &[String],
        author_id: &str,
        path: &str,
    ) -> Result<Vec<String>> {
        if schemes.is_empty() {
            return Ok(Vec::new());
        }
        let mut statement = self
            .conn
            .prepare(&authored_query(schemes.len(), ""))
            .context("preparing the author names lookup")?;
        let parameters = [author_id, path]
            .into_iter()
            .chain(schemes.iter().map(String::as_str));
        let values = statement
            .query_map(rusqlite::params_from_iter(parameters), |row| {
                row.get::<_, String>(0)
            })
            .with_context(|| format!("reading what {author_id}'s records hold at {path}"))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .with_context(|| format!("collecting what {author_id}'s records hold at {path}"))?;
        let mut values = values
            .into_iter()
            .map(|value| value.trim().to_owned())
            .collect::<Vec<_>>();
        values.sort();
        values.dedup();
        Ok(values)
    }
}

/// The query [`Store::authored`] and [`Store::authored_all`] run for `schemes` schemes, with
/// `order` after its conditions: `?1` the author's id, `?2` the JSON path, and `?3` onward the
/// schemes. It names `author_id` exactly as the `record_author` index does, which is what lets
/// SQLite answer it from that index.
fn authored_query(schemes: usize, order: &str) -> String {
    let in_schemes = (0..schemes)
        .map(|index| format!("?{}", index + 3))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "SELECT json_extract(json, ?2) FROM record
         WHERE json_extract(json, '$.author_id') = ?1
           AND scheme IN ({in_schemes})
           AND typeof(json_extract(json, ?2)) = 'text'
           AND trim(json_extract(json, ?2)) NOT IN ('', ?1)
         {order}"
    )
}

/// Whether `error` is SQLite giving up on another connection's lock.
fn is_busy(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        matches!(
            cause.downcast_ref::<rusqlite::Error>(),
            Some(rusqlite::Error::SqliteFailure(failure, _))
                if matches!(
                    failure.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        )
    })
}

/// Reports whether the store at `path` is one this build can read.
///
/// It reads the schema version, which every store carries from the moment it is created. What
/// keeps a half-replayed store from being read is [`Store::rebuild`]: it replays into a staging
/// file of its own and, only once the replay is complete, links that file as `path` or copies
/// it into `path` in one transaction.
fn usable(path: &Path) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .with_context(|| format!("reading the schema version of {}", path.display()))?;
    Ok(version == SCHEMA_VERSION)
}

/// Copies a complete replay into the store at `path`, replacing everything it held.
///
/// SQLite's backup copies every page under the store's own write lock, in one transaction:
/// a connection that holds the store open reads the old index or the new one, and a copy that
/// dies part way leaves the old one. A store's file is never swapped for another. Renaming a
/// new file over it would leave every open connection on a file no path names, sharing its
/// write-ahead log and shared-memory file with the new one, which SQLite does not survive.
/// Where there is no store, or only the empty file a failed copy leaves with nothing beside it,
/// the replay's own file becomes the store instead, by a hard link ([`move_into_place`]). That
/// empty file is the one file the link takes the place of. Inside one process, a rebuild runs
/// through [`Store::load`], which lets one run at a time ([`REBUILDING`]), and any other
/// connection on that file only reads its schema version and closes ([`usable`]). Another
/// process that opens that file in the moment before it is removed, as its own copy does, is
/// left on a file no path names.
///
/// The copy does not switch the store's journal mode itself: page one carries the replay's
/// write-ahead-log header, so a store this call creates is in that mode once the copy commits.
/// Switching a new, empty file to it here would take an exclusive lock that a second rebuild
/// opening the same file refuses at once rather than waiting for.
fn publish(replay: &Connection, path: &Path) -> Result<()> {
    let mut live = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    let backup = Backup::new(replay, &mut live)
        .with_context(|| format!("starting to copy the rebuilt index into {}", path.display()))?;
    // A negative page count copies every page in one step. The store's busy timeout waits out
    // a connection writing one batch; where waiting could deadlock, SQLite answers busy at once
    // instead, and the step is tried again.
    let deadline = Instant::now() + PUBLISH_PATIENCE;
    loop {
        let step = backup
            .step(-1)
            .with_context(|| format!("copying the rebuilt index into {}", path.display()))?;
        if step == StepResult::Done {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "{} stayed locked by another connection for {} seconds, so the rebuilt index was not copied in",
                path.display(),
                PUBLISH_PATIENCE.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Makes the closed, complete replay in `staging` the store at `path`, where the rebuild found
/// no store, and reports whether it did.
///
/// A hard link gives the store the replay's own file, so the disk holds the index once rather
/// than twice. It replaces no file: the empty file a failed copy leaves is removed first, and a
/// file that appears after that makes the link fail. When the link is not made, because the
/// path names a store again or because the link fails, as on a file system with no hard links,
/// [`publish`] copies the replay into the store at `path` instead. The staging name of a linked
/// replay is removed here, and the guard released with it, so a removed name and a released
/// guard go together; that of a copied one is left to the guard.
fn move_into_place(staging: &mut Staging, path: &Path) -> Result<bool> {
    if missing_or_empty(path)? {
        remove_file(path)?;
        if fs::hard_link(staging.path(), path).is_ok() {
            remove_file(staging.path())?;
            staging.release();
            return Ok(true);
        }
    }
    let replay = Connection::open(staging.path())
        .with_context(|| format!("opening the replay at {}", staging.path().display()))?;
    publish(&replay, path)?;
    Ok(false)
}

/// Reports whether `path` names no store a connection can be on: no file, or an empty one, as a
/// copy into a new store that failed part way leaves, with no write-ahead log, shared-memory
/// file or rollback journal beside it. Such a file can be removed and the replay linked in its
/// place. Beside any other file, or beside a log or a journal that SQLite would read into the
/// file at `path`, the replay is copied.
fn missing_or_empty(path: &Path) -> Result<bool> {
    for suffix in ["-wal", "-shm", "-journal"] {
        if companion(path, suffix).exists() {
            return Ok(false);
        }
    }
    match fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len() == 0),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Removes a SQLite database and the write-ahead log files beside it.
fn remove_database(path: &Path) -> Result<()> {
    remove_file(path)?;
    remove_companions(path)
}

/// Writes the file at `path` to the disk.
fn sync_file(path: &Path) -> Result<()> {
    let file = fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|file| file.sync_all().map(|()| file))
        .with_context(|| format!("syncing {}", path.display()))?;
    #[cfg(all(test, unix))]
    {
        use std::os::unix::fs::MetadataExt as _;
        SYNCED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(file.metadata()?.ino());
    }
    drop(file);
    Ok(())
}

/// Removes the write-ahead log files beside a SQLite database.
fn remove_companions(path: &Path) -> Result<()> {
    for suffix in ["-wal", "-shm"] {
        remove_file(&companion(path, suffix))?;
    }
    Ok(())
}

/// The file SQLite keeps beside the database at `path` under `suffix`.
fn companion(path: &Path, suffix: &str) -> PathBuf {
    let mut companion = path.as_os_str().to_os_string();
    companion.push(suffix);
    PathBuf::from(companion)
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("removing {}", path.display())),
    }
}

/// Reads every record a live resolution kept, oldest file first.
fn read_resolved(directory: &Path) -> Result<Vec<Resolved>> {
    if !directory.is_dir() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    for entry in
        fs::read_dir(directory).with_context(|| format!("reading {}", directory.display()))?
    {
        let entry = entry.with_context(|| format!("reading {}", directory.display()))?;
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "jsonl")
        {
            files.push(path);
        }
    }
    files.sort();
    let mut resolved = Vec::new();
    for path in files {
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        for (number, line) in text.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            resolved.push(
                serde_json::from_str(line)
                    .with_context(|| format!("decoding {} line {}", path.display(), number + 1))?,
            );
        }
    }
    Ok(resolved)
}

/// Identifies one version of a record by the content a reader quotes: the SHA-256 of its text,
/// title, label and author.
pub(crate) fn version_digest(record: &Record) -> Result<[u8; 32]> {
    #[derive(Serialize)]
    struct Version<'a> {
        text: &'a str,
        title: Option<&'a str>,
        label: Option<&'a str>,
        author: Option<&'a str>,
    }

    let canonical = serde_json::to_vec(&Version {
        text: &record.text,
        title: record.title.as_deref(),
        label: record.label.as_deref(),
        author: record.author.as_deref(),
    })
    .with_context(|| format!("serializing the version of record {}", record.pointer))?;
    Ok(Sha256::digest(&canonical).into())
}

/// [`version_digest`] in hexadecimal, as the record table keeps it and a thread view names each
/// delivered occurrence's version.
pub(crate) fn version(record: &Record) -> Result<String> {
    Ok(version_digest(record)?
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        }))
}

fn read_sources(path: &Path) -> Result<BTreeMap<String, bool>> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let sources: Sources =
        serde_json::from_slice(&bytes).with_context(|| format!("decoding {}", path.display()))?;
    if sources.version != 1 {
        return Err(anyhow!(
            "{} has unsupported source metadata version {}",
            path.display(),
            sources.version
        ));
    }
    Ok(sources
        .sources
        .into_iter()
        .map(|(source, entry)| (source, entry.verbatim))
        .collect())
}

/// Writes whether a source's records are verbatim, as declared in its protocol hello, to
/// `sources`, the file beside the windows, unless it already says so.
///
/// Every store reads the declaration there when it opens ([`Store::open`]), a rebuilt one too,
/// so `ctx cite verify` still checks that source's quotes. Only the fetch path calls this: it
/// writes the shared data directory.
///
/// # Errors
///
/// Returns an error when the file cannot be read or written.
pub fn write_source_verbatim(sources: &Path, source: &str, verbatim: bool) -> Result<()> {
    let mut declared = read_sources(sources)?;
    if declared.get(source) == Some(&verbatim) {
        return Ok(());
    }
    declared.insert(source.to_owned(), verbatim);
    write_sources(sources, &declared)
}

fn write_sources(path: &Path, sources: &BTreeMap<String, bool>) -> Result<()> {
    let sources = Sources {
        version: 1,
        sources: sources
            .iter()
            .map(|(source, verbatim)| {
                (
                    source.clone(),
                    SourceEntry {
                        verbatim: *verbatim,
                    },
                )
            })
            .collect(),
    };
    let bytes = serde_json::to_vec_pretty(&sources).context("serializing source metadata")?;
    write_replace(path, &bytes)
}

fn decode_time(value: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(value)
        .with_context(|| format!("decoding fetch time {value} stored in SQLite"))?
        .with_timezone(&Utc))
}

fn decode_record(json: &str) -> Result<Record> {
    serde_json::from_str(json).context("decoding record stored in SQLite")
}

/// One stored message: its newest version, the source that delivered it, and the newest window
/// that delivered any of its versions as a new message, read from all of them, so a newest
/// version that windows held only as context does not hide the message's delivery. `None` when
/// no window delivered it, as for one only windows that held it as context, or only a live
/// resolution, stored.
#[derive(Clone, Debug)]
pub struct Stored {
    pub source: String,
    pub window: Option<String>,
    pub record: Record,
}

/// Who wrote one stored message, where, and when ([`Store::authorship`]).
#[derive(Clone, Debug)]
pub struct Authorship {
    pub source: String,
    pub stream: String,
    pub thread_key: String,
    pub ts: DateTime<Utc>,
    pub author: Option<String>,
    pub author_id: Option<String>,
}

fn stored_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, Option<String>, String)> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
}

fn decode_stored((source, window, json): (String, Option<String>, String)) -> Result<Stored> {
    Ok(Stored {
        source,
        window,
        record: decode_record(&json)?,
    })
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{Context as _, Result};
    use chrono::{DateTime, TimeZone as _, Utc};

    use super::{
        authored_query, companion, missing_or_empty, move_into_place, publish, Keep, Staging, Store,
    };
    use crate::config::{DataDir, StateDir};
    use crate::pointer::Pointer;
    use crate::record::Record;
    use crate::windows::{Manifest, SourcedRecord, Status};

    mod kept;
    mod promotion;

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    pub(super) fn scratch(label: &str) -> Result<PathBuf> {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-store-{label}-test-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(root)
    }

    pub(super) fn remove_scratch(path: &Path) -> Result<()> {
        std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    }

    /// The staging databases, and their write-ahead logs, left in a state directory.
    pub(super) fn staging_files(state: &StateDir) -> Result<Vec<String>> {
        let root = state.root();
        let mut found = Vec::new();
        for entry in
            std::fs::read_dir(root).with_context(|| format!("reading {}", root.display()))?
        {
            let name = entry
                .with_context(|| format!("reading {}", root.display()))?
                .file_name()
                .to_string_lossy()
                .into_owned();
            if name.starts_with("store.rebuilding") {
                found.push(name);
            }
        }
        found.sort();
        Ok(found)
    }

    /// The inode of the file at `path`.
    #[cfg(unix)]
    fn inode(path: &Path) -> Result<u64> {
        use std::os::unix::fs::MetadataExt as _;

        Ok(std::fs::metadata(path)
            .with_context(|| format!("reading {}", path.display()))?
            .ino())
    }

    /// The bytes of the regular files in a state directory, and the bytes of its store with the
    /// write-ahead log files beside it.
    #[cfg(unix)]
    fn state_bytes(state: &StateDir) -> Result<(u64, u64)> {
        let mut held = 0;
        for entry in std::fs::read_dir(state.root())? {
            let metadata = entry?.metadata()?;
            if metadata.is_file() {
                held += metadata.len();
            }
        }
        Ok((held, database_bytes(&state.store())?))
    }

    /// The bytes of the SQLite database at `path` and of the write-ahead log files beside it.
    #[cfg(unix)]
    fn database_bytes(path: &Path) -> std::io::Result<u64> {
        let mut total = 0;
        for suffix in ["", "-wal", "-shm"] {
            match std::fs::metadata(companion(path, suffix)) {
                Ok(metadata) => total += metadata.len(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        Ok(total)
    }

    /// A complete replay at `staging` that holds one record, closed as a rebuild closes a
    /// replay before it links it.
    #[cfg(unix)]
    fn closed_replay(staging: &Path, data: &DataDir, resolved: &Path) -> Result<()> {
        let replay = Store::open(staging, data, resolved)?;
        replay.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the window text")],
            at(12),
        )?;
        replay.checkpoint(staging)?;
        replay.close(staging)
    }

    pub(super) fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
            .single()
            .unwrap_or(DateTime::UNIX_EPOCH)
    }

    pub(super) fn record(pointer: &str, text: &str) -> Record {
        Record {
            pointer: pointer.to_owned(),
            stream: "C0EXAMPLE01".to_owned(),
            ts: at(12),
            label: None,
            author: Some("Alice".to_owned()),
            author_id: None,
            thread: None,
            title: None,
            url: None,
            text: text.to_owned(),
            aliases: Vec::new(),
            context: false,
            raw: serde_json::Value::Null,
        }
    }

    pub(super) fn pointer(value: &str) -> Result<Pointer> {
        let (scheme, locator) = value
            .split_once(':')
            .context("test pointers are canonical")?;
        Ok(Pointer {
            scheme: scheme.to_owned(),
            locator: locator.to_owned(),
        })
    }

    pub(super) fn window(
        data: &DataDir,
        id: &str,
        generated_at: DateTime<Utc>,
        records: &[Record],
    ) -> Result<()> {
        let dir = data.windows().join(id);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = Manifest {
            version: 1,
            window: id.to_owned(),
            generated_at,
            window_end: generated_at,
            sources: std::collections::BTreeMap::new(),
            warnings: Vec::new(),
            exit_status: Status::Ok,
            replay_of: None,
            replay_cohort: None,
        };
        std::fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest)?,
        )?;
        let mut jsonl = Vec::new();
        for record in records {
            serde_json::to_writer(
                &mut jsonl,
                &SourcedRecord {
                    source: "slack".to_owned(),
                    record: record.clone(),
                },
            )?;
            jsonl.push(b'\n');
        }
        std::fs::write(dir.join("records.jsonl"), jsonl)?;
        std::fs::write(dir.join("rendered.md"), b"# window\n")?;
        Ok(())
    }

    #[test]
    fn thread_records_lists_each_pointer_once_at_its_newest_version_in_time_order() -> Result<()> {
        let root = scratch("thread-records")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let store = Store::load(&data, &state, &Keep::everything())?;
        let mut parent = record("echo:C0EXAMPLE01/1", "parent");
        parent.ts = at(1);
        let mut reply = record("echo:C0EXAMPLE01/2", "original");
        reply.thread = Some(parent.pointer.clone());
        reply.ts = at(2);
        store.put_all("echo", &[reply.clone(), parent], at(2))?;
        reply.text = "edited".to_owned();
        let mut other = record("echo:C0EXAMPLE01/9", "unrelated");
        other.ts = at(1) + chrono::Duration::minutes(30);
        store.put_all("echo", &[reply, other], at(3))?;
        let records: Vec<_> = store
            .thread_records("echo:C0EXAMPLE01/1")?
            .into_iter()
            .map(|record| (record.pointer, record.text))
            .collect();
        assert_eq!(
            records,
            vec![
                ("echo:C0EXAMPLE01/1".to_owned(), "parent".to_owned()),
                ("echo:C0EXAMPLE01/2".to_owned(), "edited".to_owned()),
            ]
        );
        assert_eq!(
            store.thread_key_of("echo:C0EXAMPLE01/2")?.as_deref(),
            Some("echo:C0EXAMPLE01/1")
        );
        assert_eq!(store.thread_key_of("echo:C0EXAMPLE01/404")?, None);
        remove_scratch(&root)
    }

    /// The store the build before thread keys wrote: schema 5, whose record table has no
    /// `thread_key`, as `Store::open` of that build created it.
    const SCHEMA_5: &str = "
        CREATE TABLE record (
            pointer TEXT NOT NULL,
            version TEXT NOT NULL,
            scheme TEXT NOT NULL,
            source TEXT NOT NULL,
            stream TEXT NOT NULL,
            thread TEXT,
            ts TEXT NOT NULL,
            fetched_at TEXT NOT NULL,
            last_seen TEXT NOT NULL,
            json TEXT NOT NULL,
            PRIMARY KEY (pointer, version)
        );
        CREATE INDEX record_thread ON record(thread);
        CREATE INDEX record_author ON record(json_extract(json, '$.author_id'), ts);
        CREATE TABLE source_metadata (
            source TEXT PRIMARY KEY,
            verbatim INTEGER NOT NULL CHECK (verbatim IN (0, 1))
        );
        CREATE TABLE indexed (window TEXT PRIMARY KEY);
        PRAGMA user_version = 5;
    ";

    /// A store of schema 5 holds no thread key, so this build reads it as another schema's and
    /// rebuilds it from the windows: every record then has its thread key, and nothing of the
    /// old file is read. Control: the store this build wrote is used as it is the next time.
    #[test]
    fn a_schema_5_store_without_thread_keys_is_rebuilt_and_this_schema_is_reused() -> Result<()> {
        let root = scratch("thread-migration")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let parent = record("echo:C0EXAMPLE01/1", "parent");
        let mut reply = record("echo:C0EXAMPLE01/2", "reply");
        reply.thread = Some(parent.pointer.clone());
        window(&data, "20261025T020000Z-0000", at(2), &[parent, reply])?;
        std::fs::create_dir_all(state.root())?;
        let old = rusqlite::Connection::open(state.store())?;
        old.execute_batch(SCHEMA_5)?;
        old.execute(
            "INSERT INTO record(pointer, version, scheme, source, stream, thread, ts, fetched_at,
                 last_seen, json)
             VALUES ('echo:C0EXAMPLE01/old', 'v', 'echo', 'echo', 's', NULL, ?1, ?1, ?1, '{}')",
            [at(1).to_rfc3339()],
        )?;
        drop(old);
        let first = Store::load(&data, &state, &Keep::everything())?;
        let rebuilt = first.rebuilt().is_some();
        let threaded = first.thread_records("echo:C0EXAMPLE01/1")?.len();
        let old_row = first.get(&pointer("echo:C0EXAMPLE01/old")?)?.is_some();
        drop(first);
        let second = Store::load(&data, &state, &Keep::everything())?;
        let reused = second.rebuilt().is_none();
        drop(second);
        remove_scratch(&root)?;
        assert!(rebuilt, "a schema 5 store was opened as it was");
        assert_eq!(threaded, 2, "the rebuilt store holds no thread keys");
        assert!(!old_row, "the rebuilt store kept the schema 5 file's rows");
        assert!(reused, "the store this build wrote was rebuilt again");
        Ok(())
    }

    /// A schema 6 cache can hold configured GitHub records under individual pointers. Its
    /// windows are already read, so only a rebuild groups those records under their item.
    /// A `github` record keeps its key and each record keeps its text. Rebuilding must not
    /// populate `thread` metadata, and the rebuilt store is reused on the next load.
    #[test]
    fn a_schema_6_store_rebuilds_configured_github_thread_keys() -> Result<()> {
        let root = scratch("configured-thread-keys")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let item = "gh-alt:example-org/tasks#58";
        let comment = "gh-alt:example-org/tasks#58/comment/1";
        let review = "gh-alt:example-org/tasks#58/review/2";
        let other_item = "github:example-org/tasks#7";
        let mut records = [
            record(comment, "comment on the item"),
            record(review, "review of the item"),
            record("github:example-org/tasks#7/comment/3", "another item"),
        ];
        for entry in &mut records {
            entry.stream = "github:example-org/tasks".to_owned();
        }
        window(&data, "20261025T120000Z-0000", at(12), &records)?;
        let old = Store::load(&data, &state, &Keep::everything())?;
        old.conn.execute_batch(
            "UPDATE record SET thread_key = pointer WHERE scheme = 'gh-alt';
             PRAGMA user_version = 6;",
        )?;
        let legacy = old.thread_records(item)?.is_empty() && old.unread(&data)?.is_empty();
        drop(old);
        let view = |found: Record| (found.pointer, found.thread, found.text);
        let threads = |store: &Store| {
            [item, comment, review, other_item]
                .into_iter()
                .map(|key| -> Result<_> {
                    let members = store.thread_records(key)?.into_iter().map(view);
                    Ok((key, members.collect::<Vec<_>>()))
                })
                .collect::<Result<Vec<_>>>()
        };
        let first = Store::load(&data, &state, &Keep::everything())?;
        let rebuilt = first.rebuilt().is_some();
        let regrouped = threads(&first)?;
        drop(first);
        let second = Store::load(&data, &state, &Keep::everything())?;
        let reused = second.rebuilt().is_none();
        let kept = threads(&second)?;
        drop(second);
        remove_scratch(&root)?;
        let [on_item, under_item, elsewhere] = records.map(view);
        let expected = vec![
            (item, vec![on_item, under_item]),
            (comment, Vec::new()),
            (review, Vec::new()),
            (other_item, vec![elsewhere]),
        ];
        assert!(
            legacy,
            "the schema 6 store did not keep per-pointer keys of read windows"
        );
        assert!(rebuilt, "a schema 6 store was opened as it was");
        assert_eq!(regrouped, expected, "the schema 6 thread keys survived");
        assert!(reused, "the rebuilt store was rebuilt again");
        assert_eq!(kept, expected, "the reused store changed its threads");
        Ok(())
    }

    /// A store a reader built before the fetch published a window reads that window the next
    /// time it is loaded: the fetch does not write into this machine's store, so a machine that
    /// fetches and reads locally would otherwise answer from the windows of its last rebuild.
    #[test]
    fn load_reads_the_windows_the_share_gained_since_the_store_was_built() -> Result<()> {
        let root = scratch("load-reads")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let message = "slack:C0EXAMPLE01/1";
        drop(Store::load(&data, &state, &Keep::everything())?);
        window(
            &data,
            "20261025T110000Z-0000",
            at(11),
            &[record(message, "A")],
        )?;
        let loaded = Store::load(&data, &state, &Keep::everything())?;
        let found = loaded.get(&pointer(message)?)?.map(|record| record.text);
        let rebuilt = loaded.rebuilt().is_some();
        drop(loaded);
        remove_scratch(&root)?;

        assert!(
            !rebuilt,
            "the second load rebuilt the store instead of reading the window"
        );
        assert_eq!(found.as_deref(), Some("A"));
        Ok(())
    }

    #[test]
    fn load_reads_a_window_published_behind_its_newest_indexed_window() -> Result<()> {
        let root = scratch("load-backfilled-window")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let message = "slack:C0EXAMPLE01/1";
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record(message, "before the backfill")],
        )?;
        drop(Store::load(&data, &state, &Keep::everything())?);
        window(
            &data,
            "20261025T110000Z-0000",
            at(13),
            &[record(message, "from the backfill")],
        )?;

        let loaded = Store::load(&data, &state, &Keep::everything())?;
        let found = loaded.get(&pointer(message)?)?.map(|record| record.text);
        assert_eq!(found.as_deref(), Some("from the backfill"));
        drop(loaded);
        remove_scratch(&root)?;
        Ok(())
    }

    #[test]
    fn load_rebuilds_a_version_four_store_and_preserves_resolved_records() -> Result<()> {
        let root = scratch("load-schema-four")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "stored in the window")],
        )?;
        let old = Store::load(&data, &state, &Keep::everything())?;
        old.put_resolved(
            "echo",
            Some(true),
            &[record("echo:resolved", "stored by live resolution")],
            at(13),
        )?;
        old.put_all(
            "echo",
            &[record("echo:stray", "not backed by a file")],
            at(14),
        )?;
        old.conn.execute_batch(
            "DROP TABLE indexed;
             CREATE TABLE indexed (key TEXT PRIMARY KEY, window TEXT NOT NULL);
             INSERT INTO indexed VALUES ('windows', '20261025T120000Z-0000');
             CREATE TABLE delivered (pointer TEXT PRIMARY KEY, version TEXT NOT NULL);
             PRAGMA user_version = 4;",
        )?;
        drop(old);

        let loaded = Store::load(&data, &state, &Keep::everything())?;
        assert!(
            loaded.rebuilt().is_some(),
            "the old store was merely relabelled"
        );
        for (pointer_text, expected) in [
            ("slack:C0EXAMPLE01/1", Some("stored in the window")),
            ("echo:resolved", Some("stored by live resolution")),
            ("echo:stray", None),
        ] {
            let found = loaded
                .get(&pointer(pointer_text)?)?
                .map(|record| record.text);
            assert_eq!(found.as_deref(), expected, "{pointer_text}");
        }
        assert_eq!(loaded.source_verbatim("echo")?, Some(true));
        assert_eq!(
            loaded
                .conn
                .pragma_query_value(None, "user_version", |row| row.get::<_, u32>(0))?,
            super::SCHEMA_VERSION
        );
        drop(loaded);
        remove_scratch(&root)?;
        Ok(())
    }

    #[test]
    fn a_loaded_store_does_not_stat_the_files_of_windows_it_has_read() -> Result<()> {
        let root = scratch("load-listing-cost")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "A")],
        )?;
        drop(Store::load(&data, &state, &Keep::everything())?);

        let before = crate::windows::COMPLETION_CHECKS.with(std::cell::Cell::get);
        let hot = Store::load(&data, &state, &Keep::everything())?;
        let checked = crate::windows::COMPLETION_CHECKS.with(std::cell::Cell::get) - before;
        let hot_rebuilt = hot.rebuilt().is_some();
        drop(hot);
        // A rebuild inspects windows on its reader threads, which this thread's count does not
        // see, so the load is also checked not to have rebuilt.
        assert!(!hot_rebuilt, "a hot load rebuilt the store");
        assert_eq!(checked, 0, "a hot load inspected an already-read window");

        window(
            &data,
            "20261025T110000Z-0000",
            at(13),
            &[record("slack:C0EXAMPLE01/2", "B")],
        )?;
        let before = crate::windows::COMPLETION_CHECKS.with(std::cell::Cell::get);
        let loaded = Store::load(&data, &state, &Keep::everything())?;
        let checked = crate::windows::COMPLETION_CHECKS.with(std::cell::Cell::get) - before;
        assert_eq!(
            checked, 3,
            "only the unread window's three files are inspected"
        );
        assert!(loaded.get(&pointer("slack:C0EXAMPLE01/2")?)?.is_some());
        drop(loaded);
        remove_scratch(&root)?;
        Ok(())
    }

    /// A rebuild reads each window's records once: the order it stores them in comes from the
    /// manifests alone.
    #[test]
    fn a_rebuild_reads_each_windows_records_once() -> Result<()> {
        let root = scratch("rebuild-reads")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        for (id, hour) in [
            ("20261025T110000Z-0000", 11),
            ("20261025T120000Z-0000", 12),
            ("20261025T130000Z-0000", 13),
        ] {
            window(
                &data,
                id,
                at(hour),
                &[record("slack:C0EXAMPLE01/1", &format!("at {hour}"))],
            )?;
        }
        // The rebuild reads on threads other than this one, so the reads are counted for this
        // test's share wherever they ran.
        let records_read = || {
            crate::windows::read_probe::reads(&data.windows(), crate::windows::read_probe::RECORDS)
                .begun
        };
        let before = records_read();
        let store = Store::rebuild(&data, &state, &Keep::everything())?;
        let read = records_read() - before;
        let newest = store
            .get(&pointer("slack:C0EXAMPLE01/1")?)?
            .map(|record| record.text);
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(read, 3);
        assert_eq!(newest.as_deref(), Some("at 13"));
        Ok(())
    }

    #[test]
    fn edited_message_keeps_both_versions() -> Result<()> {
        let root = scratch("versions")?;
        let store = Store::open(
            &root.join("store.sqlite3"),
            &DataDir::new(root.clone()),
            &root.join("resolved"),
        )?;
        let inserted = store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the first text")],
            at(12),
        )?;
        let edited = store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the edited text")],
            at(13),
        )?;
        let repeated = store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the edited text")],
            at(14),
        )?;
        let pointer = pointer("slack:C0EXAMPLE01/1")?;
        let newest = store.get(&pointer)?;
        let versions = store.versions(&pointer)?;
        remove_scratch(&root)?;

        assert_eq!((inserted, edited, repeated), (1, 1, 0));
        assert_eq!(
            newest.map(|record| record.text),
            Some("the edited text".to_owned())
        );
        assert_eq!(
            versions
                .iter()
                .map(|(fetched_at, record)| (*fetched_at, record.text.clone()))
                .collect::<Vec<_>>(),
            vec![
                (at(12), "the first text".to_owned()),
                (at(13), "the edited text".to_owned()),
            ]
        );
        Ok(())
    }

    #[test]
    fn rebuild_matches_incremental() -> Result<()> {
        let root = scratch("rebuild")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the first text")],
        )?;
        window(
            &data,
            "20261025T130000Z-0000",
            at(13),
            &[record("slack:C0EXAMPLE01/1", "the edited text")],
        )?;
        let pointer = pointer("slack:C0EXAMPLE01/1")?;

        let incremental = Store::load(&data, &state, &Keep::everything())?;
        incremental.set_source_verbatim("slack", true)?;
        incremental.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the first text")],
            at(12),
        )?;
        incremental.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the edited text")],
            at(13),
        )?;
        let expected = incremental
            .versions(&pointer)?
            .into_iter()
            .map(|(fetched_at, record)| (fetched_at, record.text))
            .collect::<Vec<_>>();
        drop(incremental);

        std::fs::remove_file(state.store())?;
        let rebuilt = Store::load(&data, &state, &Keep::everything())?;
        let found = rebuilt
            .versions(&pointer)?
            .into_iter()
            .map(|(fetched_at, record)| (fetched_at, record.text))
            .collect::<Vec<_>>();
        let verbatim = rebuilt.source_verbatim("slack")?;
        remove_scratch(&root)?;

        assert_eq!(found, expected);
        assert_eq!(found.len(), 2);
        assert_eq!(
            verbatim,
            Some(true),
            "a rebuilt store restores each source's verbatim flag"
        );
        Ok(())
    }

    /// A backfill gives a window an older identifier and a newer fetch time. `WindowId`
    /// reads the window end, which `ctx fetch --window-end <past>` puts in the past, and the
    /// fetch time is the manifest's `generated_at`. The replay stores in fetch order, which a
    /// share with a backfill separates from identifier order.
    #[test]
    fn rebuild_matches_incremental_across_a_backfilled_window() -> Result<()> {
        let root = scratch("rebuild-backfill")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        // The fetch of 12:00 read the window that ends at 12:00.
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[
                record("slack:C0EXAMPLE01/1", "the first text"),
                record("slack:C0EXAMPLE01/2", "the first text"),
            ],
        )?;
        // The fetch of 13:00 backfilled the window that ends at 11:00. That window holds the
        // older identifier and the newer fetch time.
        window(
            &data,
            "20261025T110000Z-0000",
            at(13),
            &[
                record("slack:C0EXAMPLE01/1", "the first text"),
                record("slack:C0EXAMPLE01/2", "the edited text"),
            ],
        )?;
        let repeated = pointer("slack:C0EXAMPLE01/1")?;
        let edited = pointer("slack:C0EXAMPLE01/2")?;
        // What a store answers for the two pointers: each version with the fetch that first
        // saw it, and the text a lookup returns.
        let answers = |store: &Store| -> Result<Vec<String>> {
            let mut lines = Vec::new();
            for pointer in [&repeated, &edited] {
                for (fetched_at, record) in store.versions(pointer)? {
                    lines.push(format!(
                        "{pointer} {} {}",
                        fetched_at.to_rfc3339(),
                        record.text
                    ));
                }
                let newest = store.get(pointer)?.map(|record| record.text);
                lines.push(format!("{pointer} newest {}", newest.unwrap_or_default()));
            }
            Ok(lines)
        };

        // A store that read the two fetches one at a time, in the order they ran.
        let incremental = Store::open(&root.join("incremental.sqlite3"), &data, &state.resolved())?;
        incremental.put_all(
            "slack",
            &[
                record("slack:C0EXAMPLE01/1", "the first text"),
                record("slack:C0EXAMPLE01/2", "the first text"),
            ],
            at(12),
        )?;
        incremental.put_all(
            "slack",
            &[
                record("slack:C0EXAMPLE01/1", "the first text"),
                record("slack:C0EXAMPLE01/2", "the edited text"),
            ],
            at(13),
        )?;
        let expected = answers(&incremental)?;
        drop(incremental);

        let rebuilt = Store::load(&data, &state, &Keep::everything())?;
        let found = answers(&rebuilt)?;
        drop(rebuilt);
        remove_scratch(&root)?;

        assert_eq!(
            expected,
            vec![
                format!("slack:C0EXAMPLE01/1 {} the first text", at(12).to_rfc3339()),
                "slack:C0EXAMPLE01/1 newest the first text".to_owned(),
                format!("slack:C0EXAMPLE01/2 {} the first text", at(12).to_rfc3339()),
                format!(
                    "slack:C0EXAMPLE01/2 {} the edited text",
                    at(13).to_rfc3339()
                ),
                "slack:C0EXAMPLE01/2 newest the edited text".to_owned(),
            ],
            "the fetch of 12:00 first saw the text both windows hold, and the backfill of \
             13:00 added the edited version"
        );
        assert_eq!(
            found, expected,
            "a rebuild of a backfilled share answers as the fetches did, one at a time"
        );
        Ok(())
    }

    #[test]
    fn an_open_store_reads_a_declaration_written_after_it_was_built() -> Result<()> {
        let root = scratch("late-declaration")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        // This machine builds its index while the share declares nothing.
        let built = Store::load(&data, &state, &Keep::everything())?;
        let before = built.source_verbatim("echo")?;
        drop(built);

        // The fetch job declares the source beside the windows, as another machine's fetch
        // does, and the share reaches this one.
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            data.sources(),
            b"{\"version\":1,\"sources\":{\"echo\":{\"verbatim\":true}}}",
        )?;
        let loaded = Store::load(&data, &state, &Keep::everything())?;
        let after = loaded.source_verbatim("echo")?;
        drop(loaded);
        remove_scratch(&root)?;

        assert_eq!(before, None, "nothing had declared the source yet");
        assert_eq!(
            after,
            Some(true),
            "an index that was already built answers with the share's declaration"
        );
        Ok(())
    }

    #[test]
    fn reverted_message_resolves_to_the_newest_fetch() -> Result<()> {
        let root = scratch("reverted")?;
        let store = Store::open(
            &root.join("store.sqlite3"),
            &DataDir::new(root.clone()),
            &root.join("resolved"),
        )?;
        let pointer = pointer("slack:C0EXAMPLE01/1")?;
        store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the first text")],
            at(11),
        )?;
        store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the edited text")],
            at(12),
        )?;
        let reverted = store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the first text")],
            at(13),
        )?;
        let newest = store.get(&pointer)?;
        let versions = store.versions(&pointer)?;
        remove_scratch(&root)?;

        assert_eq!(reverted, 0, "the reverted text is a version already held");
        assert_eq!(
            newest.map(|record| record.text),
            Some("the first text".to_owned()),
            "the newest fetch answers the lookup"
        );
        assert_eq!(
            versions
                .iter()
                .map(|(fetched_at, record)| (*fetched_at, record.text.clone()))
                .collect::<Vec<_>>(),
            vec![
                (at(11), "the first text".to_owned()),
                (at(12), "the edited text".to_owned()),
            ],
            "versions keep the fetch that first saw each of them"
        );
        Ok(())
    }

    #[test]
    fn live_resolved_records_survive_a_rebuild() -> Result<()> {
        let root = scratch("live-resolved")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let pointer = pointer("echo:x")?;
        let store = Store::load(&data, &state, &Keep::everything())?;
        store.put_resolved(
            "echo",
            Some(true),
            &[record("echo:x", "live resolved text")],
            at(12),
        )?;
        drop(store);

        std::fs::remove_file(state.store())?;
        let rebuilt = Store::load(&data, &state, &Keep::everything())?;
        let found = rebuilt.get(&pointer)?;
        let verbatim = rebuilt.source_verbatim("echo")?;
        let shared = data.sources().exists();
        remove_scratch(&root)?;

        assert_eq!(
            found.map(|record| record.text),
            Some("live resolved text".to_owned()),
            "a rebuild replays the records a live resolve kept"
        );
        assert_eq!(verbatim, Some(true));
        assert!(
            !shared,
            "a live resolve keeps its records out of the shared data directory"
        );
        Ok(())
    }

    #[test]
    fn an_interrupted_rebuild_is_not_trusted() -> Result<()> {
        let root = scratch("interrupted")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        // A rebuild that died mid-replay: its own staging file holds part of the history and
        // was never copied into the store. No rebuild holds the rebuild lock now, so the next
        // rebuild removes the file before it starts.
        let staging = state.store().with_extension("rebuilding-0-0");
        let partial = Store::open(&staging, &data, &state.resolved())?;
        partial.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "a half-replayed record")],
            at(12),
        )?;
        drop(partial);

        let loaded = Store::load(&data, &state, &Keep::everything())?;
        let window_record = loaded.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let half = loaded.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        let leftover = staging.exists();
        drop(loaded);

        // The other half of the rule: a rebuild that runs holds the rebuild lock shared, and
        // its staging file is its own to remove. Another run is shown here by an open file
        // holding the lock shared, beside a staging file of its own. This window cannot be
        // decoded, so the replay below stops at its manifest.
        let other_run = state.store().with_extension("rebuilding-0-1");
        std::fs::write(&other_run, b"another run's replay")?;
        let other_lock = std::fs::File::create(state.store().with_extension("rebuild-lock"))?;
        fs2::FileExt::lock_shared(&other_lock)?;
        let broken = data.windows().join("20261025T130000Z-0001");
        std::fs::create_dir_all(&broken)
            .with_context(|| format!("creating {}", broken.display()))?;
        std::fs::write(broken.join("manifest.json"), b"{ not a manifest")?;
        std::fs::write(broken.join("records.jsonl"), b"")?;
        std::fs::write(broken.join("rendered.md"), b"# window\n")?;
        let failed = Store::rebuild(&data, &state, &Keep::everything());
        let staging_files = staging_files(&state)?;
        drop(other_lock);
        remove_scratch(&root)?;

        assert_eq!(
            window_record.map(|record| record.text),
            Some("the window text".to_owned()),
            "the next run replays the windows instead of trusting the staging file"
        );
        assert_eq!(
            half.map(|record| record.text),
            None,
            "nothing the interrupted rebuild left behind is trusted"
        );
        assert!(
            !leftover,
            "the staging file of a rebuild that holds no lock was kept"
        );
        assert!(
            failed.is_err(),
            "a rebuild that cannot read a window fails instead of publishing a partial index"
        );
        assert_eq!(
            staging_files,
            vec!["store.rebuilding-0-1".to_owned()],
            "a failed rebuild removes the staging files it made and leaves a running one's alone"
        );
        Ok(())
    }

    /// A rebuild replaces the index inside the file every open store already holds, so a write
    /// through a store opened before the rebuild lands in the index every later open reads.
    /// Renaming a new file over the old one would leave that store writing into a file no path
    /// names any more, while the two databases share one write-ahead log and one shared-memory
    /// file, which SQLite does not survive.
    #[test]
    fn a_store_opened_before_a_rebuild_writes_into_the_rebuilt_index() -> Result<()> {
        let root = scratch("open-across-rebuild")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        let held = Store::load(&data, &state, &Keep::everything())?;

        drop(Store::rebuild(&data, &state, &Keep::everything())?);
        held.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "written after the rebuild")],
            at(13),
        )?;
        let reopened = Store::load(&data, &state, &Keep::everything())?;
        let window_record = reopened.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let late = reopened.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        drop(held);
        drop(reopened);
        remove_scratch(&root)?;

        assert_eq!(
            window_record.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert_eq!(
            late.map(|record| record.text),
            Some("written after the rebuild".to_owned()),
            "a write through a store opened before the rebuild was lost"
        );
        Ok(())
    }

    /// A store a rebuild creates is in write-ahead-log mode as soon as the copy commits, so no
    /// later open has to switch a file other connections may hold to it.
    #[test]
    fn a_copied_replay_leaves_a_new_store_in_write_ahead_log_mode() -> Result<()> {
        let root = scratch("publish-mode")?;
        let replay = Store::open(
            &root.join("replay.sqlite3"),
            &DataDir::new(root.clone()),
            &root.join("resolved"),
        )?;
        replay.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the window text")],
            at(12),
        )?;
        let path = root.join("store.sqlite3");

        publish(&replay.conn, &path)?;
        let mode: String =
            rusqlite::Connection::open(&path)?
                .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        drop(replay);
        remove_scratch(&root)?;

        assert_eq!(mode, "wal");
        Ok(())
    }

    #[test]
    fn concurrent_rebuilds_do_not_collide() -> Result<()> {
        let root = scratch("concurrent-rebuild")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        let mut failures = Vec::new();
        for _ in 0..8 {
            // Every tree rebuilds once after a schema change, and no lock covers a read.
            let _ = std::fs::remove_file(state.store());
            let outcomes = std::thread::scope(|scope| {
                let handles = (0..2)
                    .map(|_| {
                        scope.spawn(|| -> Result<Option<String>> {
                            let store = Store::load(&data, &state, &Keep::everything())?;
                            Ok(store
                                .get(&pointer("slack:C0EXAMPLE01/1")?)?
                                .map(|record| record.text))
                        })
                    })
                    .collect::<Vec<_>>();
                handles
                    .into_iter()
                    .map(std::thread::ScopedJoinHandle::join)
                    .collect::<Vec<_>>()
            });
            for outcome in outcomes {
                match outcome {
                    Ok(Ok(text)) if text.as_deref() == Some("the window text") => {}
                    Ok(Ok(text)) => failures.push(format!("a rebuild answered {text:?}")),
                    Ok(Err(error)) => failures.push(format!("{error:#}")),
                    Err(_) => failures.push("a rebuild panicked".to_owned()),
                }
            }
        }
        remove_scratch(&root)?;

        assert!(
            failures.is_empty(),
            "two rebuilds at once both answer from the windows: {failures:?}"
        );
        Ok(())
    }

    /// A person's name is read from the records they wrote, newest first, and so is every name
    /// those records hold: a record whose text at the path is empty or the author's own id
    /// names nobody, and a record of a scheme not asked about is not read. SQLite answers
    /// through the index on `author_id`.
    #[test]
    fn an_authors_name_comes_from_their_newest_record_through_the_author_index() -> Result<()> {
        let root = scratch("authored")?;
        let store = Store::open(
            &root.join("store.sqlite3"),
            &DataDir::new(root.clone()),
            &root.join("resolved"),
        )?;
        let by = |pointer: &str, hour: u32, author: &str, full: Option<&str>| {
            let mut written = record(pointer, "a message");
            written.ts = at(hour);
            written.author = Some(author.to_owned());
            written.author_id = Some("U0EXAMPLEA".to_owned());
            if let Some(full) = full {
                written.raw = serde_json::json!({ "user_profile": { "real_name": full } });
            }
            written
        };
        store.put_all(
            "slack",
            &[
                by("slack:C0EXAMPLE01/1", 9, "Kimberly", Some("Kim Lee")),
                by("slack:C0EXAMPLE01/2", 10, "Kim", Some("")),
                by("slack:C0EXAMPLE01/3", 11, "U0EXAMPLEA", None),
            ],
            at(12),
        )?;
        store.put_all(
            "other",
            &[by(
                "other:C0EXAMPLE01/4",
                12,
                "Someone Else",
                Some("Someone Else"),
            )],
            at(12),
        )?;
        let slack = ["slack".to_owned()];
        let full = store.authored(&slack, "U0EXAMPLEA", "$.raw.user_profile.real_name")?;
        let author = store.authored(&slack, "U0EXAMPLEA", "$.author")?;
        let nobody = store.authored(&slack, "U0EXAMPLEB", "$.author")?;
        let no_scheme = store.authored(&[], "U0EXAMPLEA", "$.author")?;
        let every_author = store.authored_all(&slack, "U0EXAMPLEA", "$.author")?;
        let plan = store
            .conn
            .prepare(&format!(
                "EXPLAIN QUERY PLAN {}",
                authored_query(slack.len(), "")
            ))?
            .query_map(
                rusqlite::params!["U0EXAMPLEA", "$.author", "slack"],
                |row| row.get::<_, String>(3),
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(full.as_deref(), Some("Kim Lee"));
        assert_eq!(author.as_deref(), Some("Kim"));
        assert_eq!(nobody, None);
        assert_eq!(no_scheme, None);
        assert_eq!(every_author, ["Kim", "Kimberly"]);
        assert!(
            plan.iter()
                .any(|step| step.contains("USING INDEX record_author")),
            "the lookup reads the author index: {plan:?}"
        );
        Ok(())
    }

    /// Where there is no store, the replay becomes the store's own file, not a copy of it, and
    /// the staging guard is released along with the name the link removed.
    #[cfg(unix)]
    #[test]
    fn a_missing_store_gets_the_replays_own_file() -> Result<()> {
        let root = scratch("link-replay")?;
        let sources = DataDir::new(root.clone());
        let resolved = root.join("resolved");
        let mut staging = Staging::new(root.join("store.rebuilding-0-0"));
        let path = root.join("store.sqlite3");
        closed_replay(staging.path(), &sources, &resolved)?;
        let log = companion(staging.path(), "-wal").exists()
            || companion(staging.path(), "-shm").exists();
        let replayed = inode(staging.path())?;

        let moved = move_into_place(&mut staging, &path)?;
        let released = staging.released;
        let linked = inode(&path)?;
        let left_behind = staging.path().exists();
        drop(staging);
        let store = Store::open(&path, &sources, &resolved)?;
        let found = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        drop(store);
        remove_scratch(&root)?;

        assert!(moved, "the replay was copied instead of linked");
        assert!(
            released,
            "the link removed the staging name and kept the guard"
        );
        assert!(
            !log,
            "a closed replay leaves no write-ahead log or shared-memory file beside it"
        );
        assert_eq!(
            linked, replayed,
            "the store is the replay's own file, not a copy of it"
        );
        assert!(
            !left_behind,
            "the staging name is removed once the store holds the replay's file"
        );
        assert_eq!(
            found.map(|record| record.text),
            Some("the window text".to_owned())
        );
        Ok(())
    }

    /// A rebuild where there is no store leaves one index in the state directory and no staging
    /// file, and answers from the windows.
    #[cfg(unix)]
    #[test]
    fn a_cold_rebuild_leaves_one_copy_of_the_index() -> Result<()> {
        let root = scratch("cold-rebuild")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;

        let store = Store::rebuild(&data, &state, &Keep::everything())?;
        let found = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let rebuilt = store.rebuilt();
        let staging_files = staging_files(&state)?;
        let (held, index) = state_bytes(&state)?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(
            rebuilt.map(|rebuilt| rebuilt.linked),
            Some(true),
            "the rebuild copied its replay instead of linking it"
        );
        assert_eq!(
            found.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert_eq!(staging_files, Vec::<String>::new());
        assert!(
            held <= index,
            "the state directory holds {held} bytes, more than its one index of {index}"
        );
        Ok(())
    }

    /// A rebuild over a store that exists copies the replay into that store's own file rather
    /// than putting another file in its place.
    #[cfg(unix)]
    #[test]
    fn a_rebuild_over_an_existing_store_copies_into_its_file() -> Result<()> {
        let root = scratch("warm-rebuild")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        drop(Store::open(&state.store(), &data, &state.resolved())?);
        let existing = inode(&state.store())?;

        let store = Store::rebuild(&data, &state, &Keep::everything())?;
        let found = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let published = store.rebuilt().map(|rebuilt| rebuilt.linked);
        let rebuilt = inode(&state.store())?;
        let staging_files = staging_files(&state)?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(
            published,
            Some(false),
            "the rebuild linked its replay over a store that exists"
        );
        assert_eq!(
            rebuilt, existing,
            "the rebuild replaced the store's file instead of copying into it"
        );
        assert_eq!(
            found.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert_eq!(staging_files, Vec::<String>::new());
        Ok(())
    }

    /// A store another process made while the replay ran is not replaced: the replay is copied
    /// into that store's file, which a connection already open on it then reads, and the
    /// staging file is left to the caller's guard.
    #[cfg(unix)]
    #[test]
    fn a_store_made_during_the_replay_gets_the_replay_copied_in() -> Result<()> {
        let root = scratch("link-race")?;
        let sources = DataDir::new(root.clone());
        let resolved = root.join("resolved");
        let mut staging = Staging::new(root.join("store.rebuilding-0-0"));
        let path = root.join("store.sqlite3");
        closed_replay(staging.path(), &sources, &resolved)?;
        let other = Store::open(&path, &sources, &resolved)?;
        other.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "only in the other store")],
            at(12),
        )?;
        let existing = inode(&path)?;

        let moved = move_into_place(&mut staging, &path)?;
        let released = staging.released;
        let copied = inode(&path)?;
        let replayed = other.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let overwritten = other.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        let left = staging.path().exists();
        drop(staging);
        let collected = !root.join("store.rebuilding-0-0").exists();
        drop(other);
        remove_scratch(&root)?;

        assert!(!moved, "the replay was linked over a store that exists");
        assert!(
            !released,
            "the copy released the guard of a staging name that still exists"
        );
        assert_eq!(
            copied, existing,
            "the replay replaced a store another process made instead of copying into it"
        );
        assert_eq!(
            replayed.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert_eq!(
            overwritten.map(|record| record.text),
            None,
            "the copy replaces what the store held"
        );
        assert!(
            left,
            "the staging file of a copied replay is left for the caller to remove"
        );
        assert!(
            collected,
            "the caller's guard removes the staging file of a copied replay"
        );
        Ok(())
    }

    /// Only a missing file, or an empty one with no write-ahead log, shared-memory file or
    /// rollback journal beside it, is no store: an empty file beside a log or a journal is one
    /// SQLite may still read, and a file that holds anything is a store.
    #[test]
    fn only_a_missing_or_empty_file_with_nothing_beside_it_is_no_store() -> Result<()> {
        let root = scratch("missing-or-empty")?;
        let path = root.join("store.sqlite3");
        let missing = missing_or_empty(&path)?;
        std::fs::write(&path, b"")?;
        let empty = missing_or_empty(&path)?;
        std::fs::write(companion(&path, "-wal"), b"")?;
        let beside_a_log = missing_or_empty(&path)?;
        std::fs::remove_file(companion(&path, "-wal"))?;
        std::fs::write(companion(&path, "-journal"), b"")?;
        let beside_a_journal = missing_or_empty(&path)?;
        std::fs::remove_file(companion(&path, "-journal"))?;
        std::fs::write(&path, b"SQLite format 3\0")?;
        let written = missing_or_empty(&path)?;
        remove_scratch(&root)?;

        assert_eq!(
            [missing, empty, beside_a_log, beside_a_journal, written],
            [true, true, false, false, false]
        );
        Ok(())
    }

    /// A rebuild over the empty file a failed copy leaves links its replay in that file's place
    /// rather than copying into it, so the disk holds one index.
    #[cfg(unix)]
    #[test]
    fn a_rebuild_over_an_empty_store_file_links_its_replay_in_place() -> Result<()> {
        let root = scratch("empty-store")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        std::fs::create_dir_all(state.root())?;
        std::fs::write(state.store(), b"")?;
        let empty = inode(&state.store())?;

        let store = Store::rebuild(&data, &state, &Keep::everything())?;
        let found = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let published = store.rebuilt().map(|rebuilt| rebuilt.linked);
        let rebuilt = inode(&state.store())?;
        let (held, index) = state_bytes(&state)?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(
            published,
            Some(true),
            "the rebuild copied into the empty file instead of linking its replay"
        );
        assert_ne!(
            rebuilt, empty,
            "the rebuild copied into the empty file instead of linking its replay there"
        );
        assert_eq!(
            found.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert!(
            held <= index,
            "the state directory holds {held} bytes, more than its one index of {index}"
        );
        Ok(())
    }

    /// A write-ahead log left without its database is not read into the store a rebuild makes:
    /// the replay is copied into a store SQLite creates empty, which discards the log, rather
    /// than linked into a place where SQLite would read the log into it.
    #[test]
    fn a_rebuild_beside_a_stray_write_ahead_log_does_not_read_it() -> Result<()> {
        let root = scratch("stray-log")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record("slack:C0EXAMPLE01/1", "the window text")],
        )?;
        let log = companion(&state.store(), "-wal");
        let kept = root.join("kept-wal");
        let crashed = Store::open(&state.store(), &data, &state.resolved())?;
        crashed.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "a record of another index")],
            at(12),
        )?;
        std::fs::copy(&log, &kept)?;
        drop(crashed);
        std::fs::remove_file(state.store())?;
        std::fs::rename(&kept, &log)?;

        let store = Store::rebuild(&data, &state, &Keep::everything())?;
        let window_record = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let stray = store.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(
            window_record.map(|record| record.text),
            Some("the window text".to_owned())
        );
        assert_eq!(
            stray.map(|record| record.text),
            None,
            "a record of the stray log's own index was read into the rebuilt one"
        );
        Ok(())
    }

    /// Two live resolutions of one source that end in the same microsecond, as two resolves this
    /// copy runs at once can, keep a file each: a rebuilt index replays both.
    #[test]
    fn two_resolves_of_one_source_in_one_microsecond_keep_a_file_each() -> Result<()> {
        let root = scratch("resolved-names")?;
        let resolved = root.join("resolved");
        let store = Store::open(
            &root.join("store.sqlite3"),
            &DataDir::new(root.clone()),
            &resolved,
        )?;
        let fetched_at = at(12);
        store.put_resolved(
            "slack",
            None,
            &[record("slack:C0EXAMPLE01/1", "the first resolve")],
            fetched_at,
        )?;
        store.put_resolved(
            "slack",
            None,
            &[record("slack:C0EXAMPLE01/2", "the second resolve")],
            fetched_at,
        )?;
        drop(store);
        let kept: Vec<String> = super::read_resolved(&resolved)?
            .into_iter()
            .map(|kept| kept.record.pointer)
            .collect();
        remove_scratch(&root)?;

        assert_eq!(
            kept,
            ["slack:C0EXAMPLE01/1", "slack:C0EXAMPLE01/2"],
            "a resolve's file replaced another's"
        );
        Ok(())
    }
}

#[cfg(test)]
mod rebuild_tests;
