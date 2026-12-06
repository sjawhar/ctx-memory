//! Local SQLite index of normalized source records, rebuilt from the fetch windows.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::atomic::write_replace;
use crate::config::{DataDir, StateDir};
use crate::pointer::Pointer;
use crate::record::Record;
use crate::windows::{self, Window, WindowId};

/// The schema this build reads. A store written by another one is rebuilt from the files.
const SCHEMA_VERSION: u32 = 5;

/// Numbers the staging files of rebuilds that run at the same time in one process.
static NEXT_REBUILD: AtomicUsize = AtomicUsize::new(0);

/// Lets one rebuild at a time run in this process. A copy that builds its index while it
/// answers reads would otherwise replay every window once per caller, each replay reading the
/// whole share; and a replay publishes a whole database, so the last one to be published is
/// the one that stands, whatever another had added to the store meanwhile.
static REBUILDING: Mutex<()> = Mutex::new(());

/// How long a rebuild keeps trying to copy its replay into a store other connections keep
/// locked. One batch holds the store for well under a second.
const PUBLISH_PATIENCE: Duration = Duration::from_secs(60);

/// The watermark of the windows a fetch has read in, with what each delivered as new. The
/// name is the one older stores wrote, so a store built before this key existed is read as
/// the fetch's own.
const FETCHED: &str = "windows";

/// The watermark of the windows a server has read in, which is its own: a server delivers
/// nothing, and the fetch's watermark means that a window's deliveries are recorded.
const SERVED: &str = "served-windows";

/// The staging database of one rebuild, which that rebuild removes on every way out.
///
/// The file belongs to the call that made it: its name carries this process's id and a counter,
/// so no other run can name it, and no other run may remove it — the process that made one may
/// still be writing it. That leaves this call as the only one able to collect the file a failed
/// replay wrote, and nothing else in the tree ever does. A successful rebuild has by then either
/// copied the file into the store, and it is removed the same way, or made it the store's own
/// file under the store's name and removed the staging name itself.
struct Staging(PathBuf);

impl Staging {
    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        // Nowhere to report a failure here, and the rebuild's own error is the one that
        // matters; a file left by a failed removal is collected by the next rebuild that
        // draws this pid and counter.
        let _ = remove_database(&self.0);
    }
}

/// SQLite-backed local record index.
pub struct Store {
    conn: Connection,
    sources: PathBuf,
    resolved: PathBuf,
    rebuilt: Option<Rebuilt>,
}

/// The bytes in use on a file system, and the bytes it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskUse {
    pub used: u64,
    pub total: u64,
}

/// What a rebuild did, and what it saw of the file system that holds the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rebuilt {
    /// Whether the replay's own file became the store ([`move_into_place`]), rather than being
    /// copied into the store's file ([`publish`]).
    pub linked: bool,
    /// The sample with the most bytes in use. The rebuild samples the file system after each
    /// window of both passes of the replay, once the replay is complete, after the checkpoint
    /// of a replay that becomes the store while its write-ahead log is still beside it, and
    /// once the store holds the replay. `None` when the file system answered none of them.
    pub peak: Option<DiskUse>,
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
    /// Opens the tree's index, rebuilding it from the files when it is missing or stale.
    ///
    /// One caller rebuilds and the rest wait for it ([`REBUILDING`]), because a copy that
    /// builds its index while it answers reads would otherwise read the whole share once per
    /// caller. A caller that waited opens what the rebuild published rather than replaying
    /// the share again.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot be opened, replayed, or replaced.
    pub fn load(data: &DataDir, state: &StateDir) -> Result<Self> {
        if usable(&state.store())? {
            return Self::open(&state.store(), &data.sources(), &state.resolved());
        }
        let building = REBUILDING
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if usable(&state.store())? {
            drop(building);
            return Self::open(&state.store(), &data.sources(), &state.resolved());
        }
        let rebuilt = Self::rebuild(data, state);
        drop(building);
        rebuilt
    }

    /// Opens a store at `path`, creating its parent directory and schema when needed, and
    /// takes the share's verbatim declarations into its cache.
    ///
    /// `sources` is the file that keeps each source's verbatim declaration beside the windows;
    /// `resolved` is the local directory holding the records live resolution obtained. An open
    /// store answers with the declarations that file holds now, so a source the fetch job
    /// declared after this machine built its index is not treated as one nothing has declared.
    /// A source the file does not name keeps what the store learned, which is what a live
    /// resolve wrote. This call writes the schema version straight away, so a caller that
    /// wants the store at `path` to hold a complete replay builds it elsewhere and links or
    /// copies it in, as [`Store::rebuild`] does.
    ///
    /// # Errors
    ///
    /// Returns an error when the parent cannot be created, SQLite cannot open or configure the
    /// database, the schema cannot be created, or the declarations cannot be read or cached.
    pub fn open(path: &Path, sources: &Path, resolved: &Path) -> Result<Self> {
        let parent = path
            .parent()
            .ok_or_else(|| anyhow!("{} has no parent directory", path.display()))?;
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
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
                json TEXT NOT NULL,
                PRIMARY KEY (pointer, version)
            );
            CREATE INDEX IF NOT EXISTS record_thread ON record(thread);
            CREATE INDEX IF NOT EXISTS record_thread_key ON record(thread_key, ts);
            CREATE INDEX IF NOT EXISTS record_author
                ON record(json_extract(json, '$.author_id'), ts);
            CREATE TABLE IF NOT EXISTS source_metadata (
                source TEXT PRIMARY KEY,
                verbatim INTEGER NOT NULL CHECK (verbatim IN (0, 1))
            );
            CREATE TABLE IF NOT EXISTS delivered (
                pointer TEXT PRIMARY KEY,
                version TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS indexed (
                key TEXT PRIMARY KEY,
                window TEXT NOT NULL
            );
            PRAGMA user_version = {SCHEMA_VERSION};
            "
        ))
        .context("creating record store schema")?;
        let store = Self {
            conn,
            sources: sources.to_path_buf(),
            resolved: resolved.to_path_buf(),
            rebuilt: None,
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
    /// The replay holds the records of one window at a time. What it holds therefore does not
    /// grow with the number of windows on the share, and `tests/rebuild_bounded.rs` pins that
    /// bound. The records live resolution kept are the one exception, and the comment beside
    /// them gives the reason. The store returned says, in [`Store::rebuilt`], the most of its
    /// file system the rebuild had in use.
    ///
    /// # Errors
    ///
    /// Returns an error when a window or resolved file cannot be read, or the replay cannot be
    /// written, linked or copied into place.
    pub fn rebuild(data: &DataDir, state: &StateDir) -> Result<Self> {
        let path = state.store();
        // One rebuild per caller: no lock covers a read command, and two of them racing must
        // not unlink each other's replay. The guard removes this call's own file on every way
        // out, so a replay that fails leaves nothing behind.
        let staging = Staging(path.with_extension(format!(
            "rebuilding-{}-{}",
            std::process::id(),
            NEXT_REBUILD.fetch_add(1, Ordering::Relaxed)
        )));
        remove_database(staging.path())?;
        let mut peak = None;
        let linked = {
            let store = Self::open(staging.path(), &data.sources(), &state.resolved())?;
            // The replay reads the windows twice, in two orders, because the two tables it
            // writes read back in two orders. `deliver` writes the delivered table, where the
            // last write of a pointer wins, so the first pass keeps window order. `put_all`
            // writes the record table, where `INSERT OR IGNORE` fixes a version's fetch time
            // at its first write. `versions` and `get` read by that time and then by rowid,
            // so the second pass keeps fetch order. A backfill separates the two orders. A
            // window identifier comes from the window end, and a fetch time comes from the
            // manifest, so `ctx fetch --window-end <past>` writes a window with an older
            // identifier and a newer fetch time.
            let mut order = Vec::new();
            let mut through = None;
            for window in windows::after(&data.windows(), None)? {
                let (fetched_at, by_source) = window.records_by_source()?;
                store.deliver(by_source.values().flatten(), &window.id)?;
                through = Some(window.id.clone());
                // The records of this window end here. One fetch time and one identifier stay
                // for each window, and no number of records makes that pair larger.
                order.push((fetched_at, window));
                sample(&mut peak, state.root());
            }
            order.sort_by(|left, right| {
                left.0
                    .cmp(&right.0)
                    .then_with(|| left.1.id.cmp(&right.1.id))
            });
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
            for (fetched_at, window) in order {
                // A resolved record of an earlier fetch goes in first, as it would have in a
                // store that read the fetches one at a time.
                while let Some(entry) = resolved.next_if(|entry| entry.fetched_at < fetched_at) {
                    store.put_all(&entry.source, &[entry.record], entry.fetched_at)?;
                }
                let (_, by_source) = window.records_by_source()?;
                for (source, records) in by_source {
                    store.put_all(&source, &records, fetched_at)?;
                }
                sample(&mut peak, state.root());
            }
            for entry in resolved {
                store.put_all(&entry.source, &[entry.record], entry.fetched_at)?;
            }
            if let Some(through) = through {
                // The replay read every window there is, as a fetch and as a server each
                // read it, so neither reads any of them again.
                store.mark_indexed(FETCHED, &through)?;
                store.mark_indexed(SERVED, &through)?;
            }
            sample(&mut peak, state.root());
            let linked = if missing_or_empty(&path)? {
                store.checkpoint(staging.path())?;
                sample(&mut peak, state.root());
                store.close(staging.path())?;
                move_into_place(staging.path(), &path)?
            } else {
                publish(&store.conn, &path)?;
                false
            };
            sample(&mut peak, state.root());
            linked
        };
        let mut store = Self::open(&path, &data.sources(), &state.resolved())?;
        store.rebuilt = Some(Rebuilt { linked, peak });
        Ok(store)
    }

    /// What the rebuild that made this store saw of the file system that holds it, or `None`
    /// for a store opened as it was.
    #[must_use]
    pub fn rebuilt(&self) -> Option<Rebuilt> {
        self.rebuilt
    }

    /// Inserts the versions of `records` the store does not hold yet, and notes that this fetch
    /// saw the ones it does.
    ///
    /// A pointer keeps every version a fetch saw and `get` answers with the version the newest
    /// fetch returned, so an edit that is undone resolves to the restored text while the
    /// intermediate one still verifies a quote taken from it. The count returned is the number
    /// of versions this call added.
    ///
    /// # Errors
    ///
    /// Returns an error when a record has no canonical pointer scheme, cannot be serialized, or
    /// SQLite cannot write the transaction.
    pub fn put_all(
        &self,
        source: &str,
        records: &[Record],
        fetched_at: DateTime<Utc>,
    ) -> Result<usize> {
        let transaction = self
            .conn
            .unchecked_transaction()
            .context("starting record store transaction")?;
        let inserted = {
            let mut insert = transaction
                .prepare(
                    "INSERT OR IGNORE INTO record(
                         pointer, version, scheme, source, stream, thread, thread_key, ts,
                         fetched_at, last_seen, json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10)",
                )
                .context("preparing record insertion")?;
            let mut touch = transaction
                .prepare(
                    "UPDATE record SET last_seen = ?3
                     WHERE pointer = ?1 AND version = ?2 AND last_seen < ?3",
                )
                .context("preparing record refresh")?;
            let mut inserted = 0;
            for record in records {
                let scheme = record
                    .pointer
                    .split_once(':')
                    .filter(|(scheme, locator)| !scheme.is_empty() && !locator.is_empty())
                    .map(|(scheme, _)| scheme)
                    .ok_or_else(|| anyhow!("record pointer {} is not canonical", record.pointer))?;
                let json = serde_json::to_string(record)
                    .with_context(|| format!("serializing record {}", record.pointer))?;
                let version = version(record)?;
                let added = insert
                    .execute(params![
                        record.pointer,
                        version,
                        scheme,
                        source,
                        record.stream,
                        record.thread,
                        record.thread_key(),
                        record.ts.to_rfc3339(),
                        fetched_at.to_rfc3339(),
                        json,
                    ])
                    .with_context(|| format!("storing record {}", record.pointer))?;
                if added == 0 {
                    touch
                        .execute(params![record.pointer, version, fetched_at.to_rfc3339()])
                        .with_context(|| {
                            format!("recording this fetch of record {}", record.pointer)
                        })?;
                }
                inserted += added;
            }
            inserted
        };
        transaction
            .commit()
            .context("committing record store transaction")?;
        Ok(inserted)
    }

    /// Whether each record is the version of its message the newest window that delivered the
    /// message as new delivered, in `records`' order: then a source that sends it again sends
    /// nothing new.
    ///
    /// Only windows count. A record a live resolve obtained, or one a window carried only as
    /// context, was never handed to the agent as new, so it hides nothing. And only the newest
    /// delivered version counts, so a message edited back to an earlier text is new again.
    ///
    /// # Errors
    ///
    /// Returns an error when a record cannot be serialized or SQLite cannot answer.
    pub fn unchanged(&self, records: &[Record]) -> Result<Vec<bool>> {
        let mut statement = self
            .conn
            .prepare("SELECT version FROM delivered WHERE pointer = ?1")
            .context("preparing the delivered version lookup")?;
        records
            .iter()
            .map(|record| {
                let delivered: Option<String> = statement
                    .query_row(params![record.pointer], |row| row.get(0))
                    .optional()
                    .with_context(|| format!("looking up the delivered {}", record.pointer))?;
                Ok(match delivered {
                    Some(delivered) => version(record)? == delivered,
                    None => false,
                })
            })
            .collect()
    }

    /// Adds a published window to the store: every record it holds, and, for each message it
    /// delivered as new, the version it delivered. The store then counts the window as indexed,
    /// so [`Store::catch_up`] does not read it again.
    ///
    /// # Errors
    ///
    /// Returns an error when the window cannot be read or SQLite cannot write.
    pub fn index_window(&self, window: &Window) -> Result<()> {
        let (fetched_at, by_source) = window.records_by_source()?;
        for (source, records) in &by_source {
            self.put_all(source, records, fetched_at)?;
        }
        self.deliver(by_source.values().flatten(), &window.id)?;
        self.mark_indexed(FETCHED, &window.id)
    }

    /// Indexes every completed window after the last one the store indexed, oldest first, so a
    /// store that another machine's fetches left behind knows what they delivered.
    ///
    /// # Errors
    ///
    /// Returns an error when a window cannot be read or SQLite cannot write.
    pub fn catch_up(&self, data: &DataDir) -> Result<()> {
        for window in self.unindexed(data, FETCHED)? {
            self.index_window(&window)?;
        }
        Ok(())
    }

    /// Reads into the store every completed window a server has not read yet, oldest first.
    ///
    /// A server indexes the share so that it can answer from it; it delivers nothing to
    /// anybody, so it adds each window's records and nothing else. What a window delivered as
    /// new is the fetch's own account of its own work, under its own watermark ([`FETCHED`]),
    /// and a server that wrote it could tell a fetch sharing this state directory that a
    /// message it never handed over was already delivered.
    ///
    /// # Errors
    ///
    /// Returns an error when a window cannot be read or SQLite cannot write.
    pub fn read_share(&self, data: &DataDir) -> Result<()> {
        for window in self.unindexed(data, SERVED)? {
            let (fetched_at, by_source) = window.records_by_source()?;
            for (source, records) in &by_source {
                self.put_all(source, records, fetched_at)?;
            }
            self.mark_indexed(SERVED, &window.id)?;
        }
        Ok(())
    }

    /// The completed windows after the one `key`'s watermark names, oldest first.
    fn unindexed(&self, data: &DataDir, key: &str) -> Result<Vec<Window>> {
        let indexed: Option<String> = self
            .conn
            .query_row(
                "SELECT window FROM indexed WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
            .context("reading the newest indexed window")?;
        let indexed = indexed.map(|window| WindowId::parse(&window)).transpose()?;
        windows::after(&data.windows(), indexed.as_ref())
    }

    /// Notes, for each record a window delivered as new, the version it delivered. Context
    /// records are not new, so they leave the delivered version as it was.
    fn deliver<'a>(
        &self,
        records: impl IntoIterator<Item = &'a Record>,
        window: &WindowId,
    ) -> Result<()> {
        let transaction = self
            .conn
            .unchecked_transaction()
            .context("starting the delivered versions transaction")?;
        {
            let mut upsert = transaction
                .prepare(
                    "INSERT INTO delivered(pointer, version) VALUES (?1, ?2)
                     ON CONFLICT(pointer) DO UPDATE SET version = excluded.version",
                )
                .context("preparing the delivered version update")?;
            for record in records.into_iter().filter(|record| !record.context) {
                upsert
                    .execute(params![record.pointer, version(record)?])
                    .with_context(|| {
                        format!(
                            "noting the version window {window} delivered of {}",
                            record.pointer
                        )
                    })?;
            }
        }
        transaction
            .commit()
            .context("committing the delivered versions")
    }

    /// Notes `window` as indexed under `key`, unless the store already counts a later one: a
    /// server and a fetch that share a state directory both read windows, each under its own
    /// key, and two passes of either must not put the watermark back.
    fn mark_indexed(&self, key: &str, window: &WindowId) -> Result<()> {
        self.conn
            .execute(
                "INSERT INTO indexed(key, window) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET window = excluded.window
                 WHERE excluded.window > indexed.window",
                params![key, window.to_string()],
            )
            .with_context(|| format!("noting window {window} as indexed"))?;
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
                "{}-{}-{source}.jsonl",
                fetched_at.format("%Y%m%dT%H%M%S%.6fZ"),
                std::process::id()
            );
            write_replace(&self.resolved.join(name), &jsonl)?;
        }
        self.put_all(source, records, fetched_at)
    }

    /// Stores whether a source's records are verbatim, as declared in its protocol hello.
    ///
    /// The declaration is written beside the windows as well, so a rebuilt store keeps it and
    /// `ctx cite verify` still checks that source's quotes. Only the fetch path calls this: it
    /// writes the shared data directory.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite or the source file cannot be written.
    pub fn set_source_verbatim(&self, source: &str, verbatim: bool) -> Result<()> {
        self.cache_source_verbatim(source, verbatim)?;
        let mut sources = read_sources(&self.sources)?;
        if sources.get(source) == Some(&verbatim) {
            return Ok(());
        }
        sources.insert(source.to_owned(), verbatim);
        write_sources(&self.sources, &sources)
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
    /// learned and wrote to `resolved/`.
    ///
    /// # Errors
    ///
    /// Returns an error when the declarations cannot be read or SQLite cannot cache them.
    fn take_declarations(&self) -> Result<()> {
        for (source, verbatim) in read_sources(&self.sources)? {
            self.cache_source_verbatim(&source, verbatim)?;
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

    /// Looks up the version of one canonical pointer that the newest fetch returned.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the record or its stored JSON is invalid.
    pub fn get(&self, pointer: &Pointer) -> Result<Option<Record>> {
        let pointer = pointer.to_string();
        let json = self
            .conn
            .query_row(
                "SELECT json FROM record WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC
                 LIMIT 1",
                [pointer],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("reading record from store")?;
        json.map(|record| decode_record(&record)).transpose()
    }

    /// [`Store::get`] by the pointer's text, with the id of the source that first delivered that
    /// version.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the record or its stored JSON is invalid.
    pub fn get_sourced(&self, pointer: &str) -> Result<Option<(String, Record)>> {
        let found = self
            .conn
            .query_row(
                "SELECT source, json FROM record WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC
                 LIMIT 1",
                [pointer],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .context("reading record from store")?;
        found
            .map(|(source, json)| Ok((source, decode_record(&json)?)))
            .transpose()
    }

    /// Returns every stored version of one pointer with the fetch time that first saw it,
    /// oldest first.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the versions or a stored value is invalid.
    pub fn versions(&self, pointer: &Pointer) -> Result<Vec<(DateTime<Utc>, Record)>> {
        let pointer = pointer.to_string();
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
            .context("reading record versions from store")?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .context("collecting record versions")?
            .into_iter()
            .map(|(fetched_at, json)| Ok((decode_time(&fetched_at)?, decode_record(&json)?)))
            .collect()
    }

    /// Returns the newest version of the parent and replies for a thread, ordered by
    /// occurrence time.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read the thread or a stored record JSON value is
    /// invalid.
    pub fn thread(&self, thread: &Pointer) -> Result<Vec<Record>> {
        let thread = thread.to_string();
        let mut statement = self
            .conn
            .prepare(
                "SELECT json FROM record AS newest
                 WHERE (pointer = ?1 OR thread = ?1)
                   AND rowid = (
                       SELECT rowid FROM record
                       WHERE pointer = newest.pointer
                       ORDER BY last_seen DESC, rowid DESC
                       LIMIT 1)
                 ORDER BY ts ASC, pointer ASC",
            )
            .context("preparing thread lookup")?;
        let rows = statement
            .query_map([thread], |row| row.get::<_, String>(0))
            .context("reading thread from store")?;
        let json = rows
            .collect::<rusqlite::Result<Vec<String>>>()
            .context("collecting thread records")?;
        json.into_iter()
            .map(|record| decode_record(&record))
            .collect()
    }

    /// The newest version of each message in a thread, in source-time order.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read or a stored record cannot be decoded.
    pub fn thread_records(&self, key: &str) -> Result<Vec<Record>> {
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT json FROM record AS newest
             WHERE thread_key = ?1
               AND rowid = (
                   SELECT rowid FROM record
                   WHERE pointer = newest.pointer
                   ORDER BY last_seen DESC, rowid DESC
                   LIMIT 1)
             ORDER BY ts ASC, pointer ASC",
            )
            .context("preparing thread-key lookup")?;
        let rows = statement.query_map([key], |row| row.get::<_, String>(0))?;
        rows.map(|row| decode_record(&row?)).collect()
    }

    /// The thread key of the newest stored version of a message.
    ///
    /// A thread view asks this of every message an answer lists and every pointer a record
    /// cites, so the statement is prepared once per connection.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read.
    pub fn thread_key_of(&self, pointer: &str) -> Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT thread_key FROM record WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC LIMIT 1",
            )
            .context("preparing the thread-key lookup")?
            .query_row([pointer], |row| row.get(0))
            .optional()
            .context("reading a message's thread key")
    }

    /// The newest text the records `author_id` wrote, under one of `schemes`, hold at `path`, a
    /// JSON path into the stored record such as `$.author`: the newest that is neither empty nor
    /// the author's id, which a source writes when it could not learn the name.
    ///
    /// The index on `author_id` answers it from that author's own records, newest first, so it
    /// reads only the ones the answer passes over, never the whole store.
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

/// Makes the closed, complete replay at `staging` the store at `path`, where the rebuild found
/// no store, and reports whether it did.
///
/// A hard link gives the store the replay's own file, so the disk holds the index once rather
/// than twice. It replaces no file: the empty file a failed copy leaves is removed first, and a
/// file that appears after that makes the link fail. When the link is not made, because the
/// path names a store again or because the link fails, as on a file system with no hard links,
/// [`publish`] copies the replay into the store at `path` instead. The staging name of a linked
/// replay is removed here; that of a copied one is left to the caller.
fn move_into_place(staging: &Path, path: &Path) -> Result<bool> {
    if missing_or_empty(path)? {
        remove_file(path)?;
        if fs::hard_link(staging, path).is_ok() {
            remove_file(staging)?;
            return Ok(true);
        }
    }
    let replay = Connection::open(staging)
        .with_context(|| format!("opening the replay at {}", staging.display()))?;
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

/// The bytes of the SQLite database at `path` and of the write-ahead log files beside it.
///
/// # Errors
///
/// Returns an error when a file that is there cannot be read.
pub fn database_bytes(path: &Path) -> std::io::Result<u64> {
    let mut total = 0;
    for suffix in ["", "-wal", "-shm"] {
        match fs::metadata(companion(path, suffix)) {
            Ok(metadata) => total += metadata.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(total)
}

/// The bytes in use on the file system that holds `path`, and the bytes it holds, or `None`
/// when that file system does not say.
#[cfg(unix)]
#[must_use]
pub fn disk_use(path: &Path) -> Option<DiskUse> {
    use std::os::unix::ffi::OsStrExt as _;

    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // A zeroed `statvfs` is a valid value: every field is a number.
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    // `path` is a NUL-terminated string and `stat` a valid `statvfs` that this call fills.
    if unsafe { libc::statvfs(path.as_ptr(), &raw mut stat) } != 0 {
        return None;
    }
    let block = u128::from(stat.f_frsize);
    let used = u128::from(stat.f_blocks.saturating_sub(stat.f_bfree)) * block;
    let total = u128::from(stat.f_blocks) * block;
    Some(DiskUse {
        used: u64::try_from(used).ok()?,
        total: u64::try_from(total).ok()?,
    })
}

/// A file system outside Unix is not sampled.
#[cfg(not(unix))]
#[must_use]
pub fn disk_use(_path: &Path) -> Option<DiskUse> {
    None
}

/// Keeps in `peak` whichever of it and a sample of the file system that holds `directory` has
/// more bytes in use.
fn sample(peak: &mut Option<DiskUse>, directory: &Path) {
    *peak = peak
        .take()
        .into_iter()
        .chain(disk_use(directory))
        .max_by_key(|disk| disk.used);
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

/// Identifies one version of a record by the content a reader quotes.
pub(crate) fn version(record: &Record) -> Result<String> {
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
    Ok(format!("{:x}", Sha256::digest(&canonical)))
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

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{Context as _, Result};
    use chrono::{DateTime, TimeZone as _, Utc};

    use super::{
        authored_query, companion, database_bytes, missing_or_empty, move_into_place, publish,
        Staging, Store,
    };
    use crate::config::{DataDir, StateDir};
    use crate::pointer::Pointer;
    use crate::record::Record;
    use crate::windows::{Manifest, SourcedRecord, Status};

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    fn scratch(label: &str) -> Result<PathBuf> {
        let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "ctx-memory-store-{label}-test-{}-{suffix}",
            std::process::id()
        ));
        std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
        Ok(root)
    }

    fn remove_scratch(path: &Path) -> Result<()> {
        std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
    }

    /// The staging databases, and their write-ahead logs, left in a state directory.
    fn staging_files(state: &StateDir) -> Result<Vec<String>> {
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

    /// A complete replay at `staging` that holds one record, closed as a rebuild closes a
    /// replay before it links it.
    #[cfg(unix)]
    fn closed_replay(staging: &Path, sources: &Path, resolved: &Path) -> Result<()> {
        let replay = Store::open(staging, sources, resolved)?;
        replay.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the window text")],
            at(12),
        )?;
        replay.checkpoint(staging)?;
        replay.close(staging)
    }

    fn at(hour: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 10, 25, hour, 0, 0)
            .single()
            .unwrap_or(DateTime::UNIX_EPOCH)
    }

    fn record(pointer: &str, text: &str) -> Record {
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

    fn pointer(value: &str) -> Result<Pointer> {
        let (scheme, locator) = value
            .split_once(':')
            .context("test pointers are canonical")?;
        Ok(Pointer {
            scheme: scheme.to_owned(),
            locator: locator.to_owned(),
        })
    }

    fn window(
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
        let store = Store::load(&data, &state)?;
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

    #[test]
    fn a_store_of_the_previous_schema_is_rebuilt_with_thread_keys() -> Result<()> {
        let root = scratch("thread-migration")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let parent = record("echo:C0EXAMPLE01/1", "parent");
        let mut reply = record("echo:C0EXAMPLE01/2", "reply");
        reply.thread = Some(parent.pointer.clone());
        window(&data, "20261025T020000Z-0000", at(2), &[parent, reply])?;
        std::fs::create_dir_all(state.root())?;
        let old = rusqlite::Connection::open(state.store())?;
        old.execute_batch("CREATE TABLE record (pointer TEXT NOT NULL, thread TEXT);")?;
        old.pragma_update(None, "user_version", super::SCHEMA_VERSION - 1)?;
        drop(old);
        let store = Store::load(&data, &state)?;
        assert!(
            store.rebuilt().is_some(),
            "an older store was opened as it was"
        );
        assert_eq!(store.thread_records("echo:C0EXAMPLE01/1")?.len(), 2);
        remove_scratch(&root)
    }

    /// What `unchanged` says of `text` at `pointer`.
    fn unchanged(store: &Store, pointer: &str, text: &str) -> Result<bool> {
        Ok(store
            .unchanged(&[record(pointer, text)])?
            .first()
            .copied()
            .unwrap_or_default())
    }

    /// Only a window that delivered a message as new makes it not new again: a live resolve
    /// and a window that carried it as context do not, and a message edited back to an earlier
    /// text is new again.
    #[test]
    fn only_the_newest_version_a_window_delivered_is_unchanged() -> Result<()> {
        let root = scratch("delivered")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let store = Store::load(&data, &state)?;
        let resolved = "slack:C0EXAMPLE01/1";
        store.put_resolved(
            "slack",
            Some(true),
            &[record(resolved, "resolved live")],
            at(10),
        )?;
        let parent = "slack:C0EXAMPLE01/2";
        let mut context = record(parent, "a parent");
        context.context = true;
        let edited = "slack:C0EXAMPLE01/3";
        window(
            &data,
            "20261025T110000Z-0000",
            at(11),
            &[context, record(edited, "A")],
        )?;
        window(
            &data,
            "20261025T120000Z-0000",
            at(12),
            &[record(edited, "B")],
        )?;
        store.catch_up(&data)?;
        let caught_up = (
            unchanged(&store, resolved, "resolved live")?,
            unchanged(&store, parent, "a parent")?,
            unchanged(&store, edited, "B")?,
            unchanged(&store, edited, "A")?,
        );
        window(
            &data,
            "20261025T130000Z-0000",
            at(13),
            &[record(edited, "A")],
        )?;
        store.catch_up(&data)?;
        let restored = unchanged(&store, edited, "A")?;
        let rebuilt = Store::rebuild(&data, &state)?;
        let after_rebuild = (
            unchanged(&rebuilt, edited, "A")?,
            unchanged(&rebuilt, edited, "B")?,
        );
        drop((store, rebuilt));
        remove_scratch(&root)?;

        assert_eq!(
            caught_up,
            (false, false, true, false),
            "resolved, context, newest delivered, earlier delivered"
        );
        assert!(restored, "the restored text is the newest delivered");
        assert_eq!(after_rebuild, (true, false), "a rebuild agrees");
        Ok(())
    }

    /// A server reads the share into its index, and writes no account of what the fetch
    /// delivered: it hands nothing to anybody. A server and a fetch can share a state
    /// directory, and a server that wrote that account would tell the fetch a message it
    /// never handed over had already been delivered. Each keeps its own watermark, so
    /// neither skips what the other read.
    #[test]
    fn a_server_reading_the_share_leaves_the_fetchs_account_of_it_alone() -> Result<()> {
        let root = scratch("read-share")?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let store = Store::load(&data, &state)?;
        let message = "slack:C0EXAMPLE01/1";
        window(
            &data,
            "20261025T110000Z-0000",
            at(11),
            &[record(message, "A")],
        )?;
        store.read_share(&data)?;
        let served = (
            store.get(&pointer(message)?)?.is_some(),
            unchanged(&store, message, "A")?,
        );
        // The fetch's own read of the same window is not skipped by the server's.
        store.catch_up(&data)?;
        let fetched = unchanged(&store, message, "A")?;
        drop(store);
        remove_scratch(&root)?;

        assert_eq!(
            served,
            (true, false),
            "the server's read holds the record, and says nothing was delivered"
        );
        assert!(
            fetched,
            "the fetch's read of a window the server had read recorded no delivery"
        );
        Ok(())
    }

    #[test]
    fn edited_message_keeps_both_versions() -> Result<()> {
        let root = scratch("versions")?;
        let store = Store::open(
            &root.join("store.sqlite3"),
            &root.join("sources.json"),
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

        let incremental = Store::load(&data, &state)?;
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
        let rebuilt = Store::load(&data, &state)?;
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
    /// fetch time is the manifest's `generated_at`. The replay delivers in identifier order
    /// and stores in fetch order, so a share with a backfill separates the two orders.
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
        let incremental = Store::open(
            &root.join("incremental.sqlite3"),
            &data.sources(),
            &state.resolved(),
        )?;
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

        let rebuilt = Store::load(&data, &state)?;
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
        let built = Store::load(&data, &state)?;
        let before = built.source_verbatim("echo")?;
        drop(built);

        // The fetch job declares the source beside the windows, as another machine's fetch
        // does, and the share reaches this one.
        std::fs::create_dir_all(root.join("data"))?;
        std::fs::write(
            data.sources(),
            b"{\"version\":1,\"sources\":{\"echo\":{\"verbatim\":true}}}",
        )?;
        let loaded = Store::load(&data, &state)?;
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
            &root.join("sources.json"),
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
        let store = Store::load(&data, &state)?;
        store.put_resolved(
            "echo",
            Some(true),
            &[record("echo:x", "live resolved text")],
            at(12),
        )?;
        drop(store);

        std::fs::remove_file(state.store())?;
        let rebuilt = Store::load(&data, &state)?;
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
        // was never copied into the store. Another run never deletes that file, because
        // the process that made it may still be writing it. No process has pid 0, so this
        // name can never be one the test binary itself would draw.
        let staging = state.store().with_extension("rebuilding-0-0");
        let partial = Store::open(&staging, &data.sources(), &state.resolved())?;
        partial.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "a half-replayed record")],
            at(12),
        )?;
        drop(partial);

        let loaded = Store::load(&data, &state)?;
        let window_record = loaded.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let half = loaded.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        let leftover = staging.exists();
        drop(loaded);

        // The other half of the rule: the file a rebuild makes is that rebuild's own to
        // remove. This window cannot be decoded, so the replay below stops at its manifest.
        let broken = data.windows().join("20261025T130000Z-0001");
        std::fs::create_dir_all(&broken)
            .with_context(|| format!("creating {}", broken.display()))?;
        std::fs::write(broken.join("manifest.json"), b"{ not a manifest")?;
        std::fs::write(broken.join("records.jsonl"), b"")?;
        std::fs::write(broken.join("rendered.md"), b"# window\n")?;
        let failed = Store::rebuild(&data, &state);
        let staging_files = staging_files(&state)?;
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
            leftover,
            "another run's staging file is left where it is, not unlinked"
        );
        assert!(
            failed.is_err(),
            "a rebuild that cannot read a window fails instead of publishing a partial index"
        );
        assert_eq!(
            staging_files,
            vec!["store.rebuilding-0-0".to_owned()],
            "a failed rebuild removes the staging files it made and leaves another run's alone"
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
        let held = Store::load(&data, &state)?;

        drop(Store::rebuild(&data, &state)?);
        held.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "written after the rebuild")],
            at(13),
        )?;
        let reopened = Store::load(&data, &state)?;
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
            &root.join("sources.json"),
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
                            let store = Store::load(&data, &state)?;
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
            &root.join("sources.json"),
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

    /// Where there is no store, the replay becomes the store's own file, not a copy of it.
    #[cfg(unix)]
    #[test]
    fn a_missing_store_gets_the_replays_own_file() -> Result<()> {
        let root = scratch("link-replay")?;
        let sources = root.join("sources.json");
        let resolved = root.join("resolved");
        let staging = root.join("store.rebuilding-0-0");
        let path = root.join("store.sqlite3");
        closed_replay(&staging, &sources, &resolved)?;
        let log = companion(&staging, "-wal").exists() || companion(&staging, "-shm").exists();
        let replayed = inode(&staging)?;

        let moved = move_into_place(&staging, &path)?;
        let linked = inode(&path)?;
        let left_behind = staging.exists();
        let store = Store::open(&path, &sources, &resolved)?;
        let found = store.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        drop(store);
        remove_scratch(&root)?;

        assert!(moved, "the replay was copied instead of linked");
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
    /// file, answers from the windows, and says how much of its file system it had in use.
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

        let store = Store::rebuild(&data, &state)?;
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
        let peak = rebuilt.and_then(|rebuilt| rebuilt.peak);
        assert!(
            peak.is_some_and(|peak| peak.used > 0 && peak.used <= peak.total),
            "the rebuild sampled its file system: {peak:?}"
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
        drop(Store::open(
            &state.store(),
            &data.sources(),
            &state.resolved(),
        )?);
        let existing = inode(&state.store())?;

        let store = Store::rebuild(&data, &state)?;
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
        let sources = root.join("sources.json");
        let resolved = root.join("resolved");
        let staging = Staging(root.join("store.rebuilding-0-0"));
        let path = root.join("store.sqlite3");
        closed_replay(staging.path(), &sources, &resolved)?;
        let other = Store::open(&path, &sources, &resolved)?;
        other.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "only in the other store")],
            at(12),
        )?;
        let existing = inode(&path)?;

        let moved = move_into_place(staging.path(), &path)?;
        let copied = inode(&path)?;
        let replayed = other.get(&pointer("slack:C0EXAMPLE01/1")?)?;
        let overwritten = other.get(&pointer("slack:C0EXAMPLE01/2")?)?;
        let left = staging.path().exists();
        drop(staging);
        let collected = !root.join("store.rebuilding-0-0").exists();
        drop(other);
        remove_scratch(&root)?;

        assert!(!moved, "the replay was linked over a store that exists");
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

        let store = Store::rebuild(&data, &state)?;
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
        let crashed = Store::open(&state.store(), &data.sources(), &state.resolved())?;
        crashed.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/2", "a record of another index")],
            at(12),
        )?;
        std::fs::copy(&log, &kept)?;
        drop(crashed);
        std::fs::remove_file(state.store())?;
        std::fs::rename(&kept, &log)?;

        let store = Store::rebuild(&data, &state)?;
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
}
