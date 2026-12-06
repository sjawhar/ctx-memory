//! The fetch's own account of what the windows delivered, kept on the share between runs.
//!
//! For each message a window delivered as new, the index holds the version the newest such
//! window delivered, and it names every window it has read. A fetch asks it which messages a
//! source sent again unchanged ([`FetchIndex::unchanged`]). It works on a copy on this
//! machine's disk and writes that copy back whole ([`FetchIndex::keep`]), so a run that starts
//! with an empty disk reads the windows published since the last kept copy, not every window on
//! the share.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context as _, Result};
use rusqlite::{params, Connection, OptionalExtension as _};

use crate::config::{DataDir, StateDir};
use crate::record::Record;
use crate::redact::one_line;
use crate::store::version_digest;
use crate::windows::{self, Window};

/// The schema this build reads. A kept index of another version is not read, and the index
/// starts empty.
pub const FETCH_INDEX_VERSION: u32 = 2;

/// How [`FetchIndex::open`] found the kept index.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Opened {
    /// The share held a kept index of this version, of `bytes` bytes.
    Kept { bytes: u64 },
    /// The index started empty, for the reason `why` names in one line.
    Rebuilt { why: String },
}

/// The delivered-version index one fetch works on.
pub struct FetchIndex {
    conn: Connection,
    local: PathBuf,
    opened: Opened,
}

impl FetchIndex {
    /// Opens a working copy of the share's kept index on this machine's disk, or an empty index
    /// when the share holds none this build can read.
    ///
    /// Whatever an earlier run left at the working copy's path is removed first. A kept index
    /// that cannot be copied, that SQLite cannot read, whose schema version is another one, that
    /// fails SQLite's `quick_check`, or that lacks the index's tables, is not used, and the index
    /// starts empty; the next [`FetchIndex::catch_up`] reads every window.
    ///
    /// # Errors
    ///
    /// Returns an error when the state directory or the empty index cannot be written.
    pub fn open(data: &DataDir, state: &StateDir) -> Result<Self> {
        fs::create_dir_all(state.root())
            .with_context(|| format!("creating {}", state.root().display()))?;
        let local = state.fetch_index();
        remove_local(&local)?;
        let why = match copy_kept(&data.fetch_index(), &local) {
            Ok(Kept::Usable { conn, bytes }) => {
                return Ok(Self {
                    conn,
                    local,
                    opened: Opened::Kept { bytes },
                });
            }
            Ok(Kept::Refused(why)) => why,
            Err(error) => format!("kept index unreadable: {}", one_line(&format!("{error:#}"))),
        };
        remove_local(&local)?;
        let conn = connect(&local)?;
        conn.execute_batch(&format!(
            "CREATE TABLE indexed (
                 window TEXT PRIMARY KEY,
                 stamp TEXT NOT NULL
             ) WITHOUT ROWID;
             CREATE TABLE delivered (
                 pointer TEXT PRIMARY KEY,
                 version BLOB NOT NULL,
                 window TEXT NOT NULL
             ) WITHOUT ROWID;
             PRAGMA user_version = {FETCH_INDEX_VERSION};"
        ))
        .with_context(|| format!("creating the fetch index at {}", local.display()))?;
        Ok(Self {
            conn,
            local,
            opened: Opened::Rebuilt { why },
        })
    }

    /// How the kept index was found.
    #[must_use]
    pub fn opened(&self) -> &Opened {
        &self.opened
    }

    /// Reads every completed window the index has not read, oldest first, and returns how many
    /// it read. A window counts by its name, not by its place: one older than the newest the
    /// index read is read too. A removed or changed record file invalidates the cached
    /// deliveries, which are rebuilt from the remaining completed windows.
    ///
    /// # Errors
    ///
    /// Returns an error when the windows cannot be listed or read, or SQLite cannot write.
    pub fn catch_up(&mut self, data: &DataDir) -> Result<usize> {
        let mut indexed = self.indexed()?;
        let windows = windows::after(&data.windows(), None)?;
        let stamps = windows
            .iter()
            .map(|window| Ok((window.id.as_str(), records_stamp(window)?)))
            .collect::<Result<BTreeMap<_, _>>>()?;
        if indexed
            .iter()
            .any(|(id, stamp)| stamps.get(id.as_str()) != Some(stamp))
        {
            self.conn
                .execute_batch("BEGIN; DELETE FROM delivered; DELETE FROM indexed; COMMIT;")
                .context("discarding deliveries of removed or changed windows")?;
            indexed.clear();
            self.opened = Opened::Rebuilt {
                why: "indexed window removed or changed".to_owned(),
            };
        }
        let mut read = 0;
        for window in windows {
            if !indexed.contains_key(window.id.as_str()) {
                self.index_window(&window)?;
                read += 1;
            }
        }
        Ok(read)
    }

    /// Whether each record is the version of its message the newest window that delivered the
    /// message as new delivered, in `records`' order: then a source that sends it again sends
    /// nothing new. A message edited back to an earlier text is new again.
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
                let delivered: Option<Vec<u8>> = statement
                    .query_row(params![record.pointer], |row| row.get(0))
                    .optional()
                    .with_context(|| format!("looking up the delivered {}", record.pointer))?;
                Ok(match delivered {
                    Some(delivered) => delivered.as_slice() == version_digest(record)?.as_slice(),
                    None => false,
                })
            })
            .collect()
    }

    /// Notes, in one transaction, the version `window` delivered of each message it delivered
    /// as new, unless a newer window delivered that message, and that the index read it. A
    /// context record is not new, so it leaves the delivered version as it was.
    ///
    /// # Errors
    ///
    /// Returns an error when the window cannot be read or SQLite cannot write.
    pub fn index_window(&self, window: &Window) -> Result<()> {
        let stamp = records_stamp(window)?;
        let records = window.records()?;
        if records_stamp(window)? != stamp {
            bail!("window {} changed while its records were read", window.id);
        }
        let id = window.id.as_str();
        let transaction = self
            .conn
            .unchecked_transaction()
            .context("starting the fetch index transaction")?;
        {
            let mut upsert = transaction
                .prepare(
                    "INSERT INTO delivered(pointer, version, window) VALUES (?1, ?2, ?3)
                     ON CONFLICT(pointer) DO UPDATE
                     SET version = excluded.version, window = excluded.window
                     WHERE excluded.window >= delivered.window",
                )
                .context("preparing the delivered version update")?;
            for sourced in records.iter().filter(|sourced| !sourced.record.context) {
                let record = &sourced.record;
                upsert
                    .execute(params![record.pointer, version_digest(record)?, id])
                    .with_context(|| {
                        format!(
                            "noting the version window {id} delivered of {}",
                            record.pointer
                        )
                    })?;
            }
            transaction
                .execute(
                    "INSERT OR REPLACE INTO indexed(window, stamp) VALUES (?1, ?2)",
                    params![id, stamp],
                )
                .with_context(|| format!("noting window {id} as indexed"))?;
        }
        transaction
            .commit()
            .with_context(|| format!("committing the fetch index of window {id}"))
    }

    /// Writes the index back to the share whole, and returns the bytes written.
    ///
    /// The copy goes to a temporary file beside the kept index, named for this process and a
    /// random value, is synced, and is renamed over the kept index, so a reader finds the old
    /// kept index or the new one, never part of one. `before_publish` checks the writer's lease
    /// after the copy and sync, immediately before the rename; a copy can outlast its lease.
    /// The temporary file is removed on any failure, including a refused lease check.
    ///
    /// # Errors
    ///
    /// Returns an error when the index cannot be closed, the writer's check refuses the
    /// publication, or the copy cannot be written, synced or renamed into place.
    pub fn keep(self, data: &DataDir, before_publish: impl FnOnce() -> Result<()>) -> Result<u64> {
        let Self { conn, local, .. } = self;
        conn.close()
            .map_err(|(_, error)| error)
            .with_context(|| format!("closing {}", local.display()))?;
        let kept = data.fetch_index();
        let directory = kept
            .parent()
            .ok_or_else(|| anyhow!("{} has no parent directory", kept.display()))?;
        fs::create_dir_all(directory)
            .with_context(|| format!("creating {}", directory.display()))?;
        let temporary = directory.join(format!(
            "index.sqlite3.{}.{}.tmp",
            std::process::id(),
            nonce()
        ));
        let written = write_whole(&local, &temporary).and_then(|bytes| {
            before_publish()?;
            fs::rename(&temporary, &kept)
                .with_context(|| format!("replacing {}", kept.display()))?;
            Ok(bytes)
        });
        let bytes = match written {
            Ok(bytes) => bytes,
            Err(error) => {
                return Err(match fs::remove_file(&temporary) {
                    Ok(()) => error,
                    Err(cleanup) if cleanup.kind() == std::io::ErrorKind::NotFound => error,
                    Err(cleanup) => error.context(format!(
                        "removing {} after the failed write: {cleanup}",
                        temporary.display()
                    )),
                });
            }
        };
        File::open(directory)
            .with_context(|| format!("opening {} for sync", directory.display()))?
            .sync_all()
            .with_context(|| format!("syncing {}", directory.display()))?;
        Ok(bytes)
    }

    /// The windows the index has read, with the identity of each record file.
    fn indexed(&self) -> Result<BTreeMap<String, String>> {
        let mut statement = self
            .conn
            .prepare("SELECT window, stamp FROM indexed")
            .context("preparing the indexed windows lookup")?;
        let windows = statement
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .context("reading the indexed windows")?
            .collect::<rusqlite::Result<BTreeMap<String, String>>>()
            .context("collecting the indexed windows")?;
        Ok(windows)
    }
}

/// What the share's kept index is to this build.
enum Kept {
    Usable { conn: Connection, bytes: u64 },
    Refused(String),
}

/// Copies the kept index at `kept` to `local` and opens it there, when it is one this build
/// reads.
fn copy_kept(kept: &Path, local: &Path) -> Result<Kept> {
    let bytes = match copy_through_memory(kept, local) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Kept::Refused("no kept index".to_owned()));
        }
        Err(error) => return Err(error).with_context(|| format!("copying {}", kept.display())),
    };
    let conn = connect(local)?;
    let version: u32 = conn
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .context("reading its schema version")?;
    if version != FETCH_INDEX_VERSION {
        return Ok(Kept::Refused(format!("kept index of version {version}")));
    }
    let check: String = conn
        .query_row("PRAGMA quick_check", [], |row| row.get(0))
        .context("checking it")?;
    if check != "ok" {
        bail!("SQLite's quick_check answered {check}");
    }
    for probe in [
        "SELECT window, stamp FROM indexed",
        "SELECT pointer, version, window FROM delivered",
    ] {
        conn.prepare(probe).context("reading its tables")?;
    }
    Ok(Kept::Usable { conn, bytes })
}

/// Identifies a record file without rereading its contents. Completed windows are immutable;
/// the metadata also detects replacement, truncation, and ordinary in-place edits or restores.
fn records_stamp(window: &Window) -> Result<String> {
    let path = window.dir.join("records.jsonl");
    let metadata = fs::metadata(&path).with_context(|| format!("inspecting {}", path.display()))?;
    let modified = metadata
        .modified()
        .with_context(|| format!("reading the modification time of {}", path.display()))?
        .duration_since(std::time::SystemTime::UNIX_EPOCH)
        .with_context(|| format!("reading the modification time of {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        Ok(format!(
            "{}:{}:{}:{}:{}:{}",
            metadata.len(),
            modified.as_secs(),
            modified.subsec_nanos(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        ))
    }
    #[cfg(not(unix))]
    Ok(format!(
        "{}:{}:{}",
        metadata.len(),
        modified.as_secs(),
        modified.subsec_nanos()
    ))
}

/// Copies `from` into a new file at `to` by reading and writing its bytes, and returns how many.
///
/// Where both are on one file system that shares blocks between files, a copy the file system
/// makes itself (`copy_file_range`) leaves the new file's pages out of the page cache, and the
/// `quick_check` that follows then reads each of them from the disk, one page at a time. The
/// writer is taken as a trait object so the standard library copies through a buffer.
fn copy_through_memory(from: &Path, to: &Path) -> std::io::Result<u64> {
    let mut source = File::open(from)?;
    let mut target = OpenOptions::new().write(true).create_new(true).open(to)?;
    let target: &mut dyn std::io::Write = &mut target;
    std::io::copy(&mut source, target)
}

/// Opens the index at `path` on this machine's disk, with a rollback journal that SQLite
/// removes on every commit, so the closed file is the whole index.
fn connect(path: &Path) -> Result<Connection> {
    let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "DELETE")
        .with_context(|| format!("setting the journal mode of {}", path.display()))?;
    conn.pragma_update(None, "synchronous", "NORMAL")
        .with_context(|| format!("setting the synchronous mode of {}", path.display()))?;
    Ok(conn)
}

/// Removes the working copy at `path` and the rollback journal beside it.
fn remove_local(path: &Path) -> Result<()> {
    let mut journal = path.as_os_str().to_os_string();
    journal.push("-journal");
    for file in [path, Path::new(&journal)] {
        match fs::remove_file(file) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("removing {}", file.display()));
            }
        }
    }
    Ok(())
}

/// Copies `from` into a new file at `to` and syncs it, returning the bytes copied.
fn write_whole(from: &Path, to: &Path) -> Result<u64> {
    let mut source = File::open(from).with_context(|| format!("opening {}", from.display()))?;
    let mut target = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(to)
        .with_context(|| format!("creating {}", to.display()))?;
    let bytes = std::io::copy(&mut source, &mut target)
        .with_context(|| format!("writing {}", to.display()))?;
    target
        .sync_all()
        .with_context(|| format!("syncing {}", to.display()))?;
    Ok(bytes)
}

/// Sixteen hexadecimal digits of a value drawn at random, so two copies that share a process
/// id, as Cloud Run containers do, do not name the same temporary file.
fn nonce() -> String {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("{:016x}", hasher.finish())
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::{Context as _, Result};
    use chrono::{DateTime, TimeZone as _, Utc};

    use super::{FetchIndex, Opened};
    use crate::config::{DataDir, StateDir};
    use crate::record::Record;
    use crate::windows::{Manifest, SourcedRecord, Status, Window};

    static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

    /// A data directory and a state directory of their own.
    struct Dirs {
        root: PathBuf,
        data: DataDir,
        state: StateDir,
    }

    impl Dirs {
        fn new(label: &str) -> Result<Self> {
            let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!(
                "ctx-memory-fetch-index-{label}-test-{}-{suffix}",
                std::process::id()
            ));
            std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
            Ok(Self {
                data: DataDir::new(root.join("data")),
                state: StateDir::new(root.join("state")),
                root,
            })
        }

        /// A state directory as a new Cloud Run execution has it: empty.
        fn fresh_state(&self, label: &str) -> StateDir {
            StateDir::new(self.root.join(label))
        }
    }

    impl Drop for Dirs {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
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

    fn context(pointer: &str, text: &str) -> Record {
        let mut record = record(pointer, text);
        record.context = true;
        record
    }

    /// Publishes a completed window `id` that holds `records`.
    fn window(data: &DataDir, id: &str, hour: u32, records: &[Record]) -> Result<Window> {
        let dir = data.windows().join(id);
        std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = Manifest {
            version: 1,
            window: id.to_owned(),
            generated_at: at(hour),
            window_end: at(hour),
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
        Window::open(dir)
    }

    /// What `unchanged` says of `text` at `pointer`.
    fn unchanged(index: &FetchIndex, pointer: &str, text: &str) -> Result<bool> {
        Ok(index
            .unchanged(&[record(pointer, text)])?
            .first()
            .copied()
            .unwrap_or_default())
    }

    /// The names in `directory`, sorted.
    fn names(directory: &Path) -> Result<Vec<String>> {
        let mut names = std::fs::read_dir(directory)
            .with_context(|| format!("reading {}", directory.display()))?
            .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    const MESSAGE: &str = "slack:C0EXAMPLE01/1";

    #[test]
    fn unchanged_answers_by_the_newest_window_that_delivered_a_pointer_whatever_the_indexing_order(
    ) -> Result<()> {
        let dirs = Dirs::new("order")?;
        let newer = window(
            &dirs.data,
            "20261025T130000Z-0000",
            13,
            &[record(MESSAGE, "v2")],
        )?;
        let older = window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "v1")],
        )?;
        let index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.index_window(&newer)?;
        index.index_window(&older)?;

        assert_eq!(
            (
                unchanged(&index, MESSAGE, "v2")?,
                unchanged(&index, MESSAGE, "v1")?
            ),
            (true, false),
            "the older window, indexed last, took the delivered version from the newer one"
        );
        Ok(())
    }

    #[test]
    fn a_context_record_leaves_the_delivered_version_alone() -> Result<()> {
        let dirs = Dirs::new("context")?;
        let only_context = "slack:C0EXAMPLE01/2";
        window(
            &dirs.data,
            "20261025T110000Z-0000",
            11,
            &[record(MESSAGE, "A"), context(only_context, "a parent")],
        )?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[context(MESSAGE, "B")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        let caught_up = index.catch_up(&dirs.data)?;

        assert_eq!(caught_up, 2);
        assert_eq!(
            (
                unchanged(&index, MESSAGE, "A")?,
                unchanged(&index, MESSAGE, "B")?,
                unchanged(&index, only_context, "a parent")?,
            ),
            (true, false, false),
            "delivered as new, carried later as context, only ever carried as context"
        );
        Ok(())
    }

    /// Only the newest version a window delivered counts, so a message edited back to an
    /// earlier text is new again; an index built again from the same windows agrees.
    #[test]
    fn a_message_edited_back_to_an_earlier_text_is_new_again() -> Result<()> {
        let dirs = Dirs::new("edited-back")?;
        let parent = "slack:C0EXAMPLE01/2";
        window(
            &dirs.data,
            "20261025T110000Z-0000",
            11,
            &[context(parent, "a parent"), record(MESSAGE, "A")],
        )?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "B")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        let caught_up = (
            unchanged(&index, parent, "a parent")?,
            unchanged(&index, MESSAGE, "B")?,
            unchanged(&index, MESSAGE, "A")?,
        );
        window(
            &dirs.data,
            "20261025T130000Z-0000",
            13,
            &[record(MESSAGE, "A")],
        )?;
        index.catch_up(&dirs.data)?;
        let restored = (
            unchanged(&index, MESSAGE, "A")?,
            unchanged(&index, MESSAGE, "B")?,
        );
        let mut again = FetchIndex::open(&dirs.data, &dirs.fresh_state("again"))?;
        again.catch_up(&dirs.data)?;
        let rebuilt = (
            unchanged(&again, MESSAGE, "A")?,
            unchanged(&again, MESSAGE, "B")?,
        );

        assert_eq!(
            caught_up,
            (false, true, false),
            "context, newest delivered, earlier delivered"
        );
        assert_eq!(restored, (true, false), "the restored text is the newest");
        assert_eq!(rebuilt, (true, false), "an index built again agrees");
        Ok(())
    }

    /// A kept index can lack a window older than its newest one: a write-back that failed, or a
    /// fetch with a past window end. The index reads every window it has not read, whatever
    /// its place.
    #[test]
    fn catch_up_indexes_a_window_older_than_the_newest_indexed_one() -> Result<()> {
        let dirs = Dirs::new("older-window")?;
        let older_only = "slack:C0EXAMPLE01/2";
        let newer = window(
            &dirs.data,
            "20261025T130000Z-0000",
            13,
            &[record(MESSAGE, "v2")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.index_window(&newer)?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            14,
            &[record(older_only, "only here")],
        )?;

        let first = index.catch_up(&dirs.data)?;
        let second = index.catch_up(&dirs.data)?;

        assert_eq!((first, second), (1, 0));
        assert!(
            unchanged(&index, older_only, "only here")?,
            "the older window's delivery was not indexed"
        );
        Ok(())
    }

    #[test]
    fn catch_up_forgets_deliveries_of_a_deleted_window() -> Result<()> {
        let dirs = Dirs::new("deleted-window")?;
        window(
            &dirs.data,
            "20261025T110000Z-0000",
            11,
            &[record(MESSAGE, "A")],
        )?;
        let removed_only = "slack:C0EXAMPLE01/2";
        let removed = window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "B"), record(removed_only, "lost")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        index.keep(&dirs.data, || Ok(()))?;
        std::fs::remove_dir_all(removed.dir)?;

        let mut index = FetchIndex::open(&dirs.data, &dirs.fresh_state("next-run"))?;
        index.catch_up(&dirs.data)?;
        assert_eq!(
            (
                unchanged(&index, MESSAGE, "A")?,
                unchanged(&index, MESSAGE, "B")?,
                unchanged(&index, removed_only, "lost")?,
            ),
            (true, false, false),
            "a deleted delivery must not suppress the next fetch"
        );
        assert_eq!(index.catch_up(&dirs.data)?, 0);
        Ok(())
    }

    #[test]
    fn catch_up_replaces_deliveries_of_a_rewritten_window() -> Result<()> {
        let dirs = Dirs::new("rewritten-window")?;
        let removed_only = "slack:C0EXAMPLE01/2";
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A"), record(removed_only, "lost")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        index.keep(&dirs.data, || Ok(()))?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "replacement")],
        )?;

        let mut index = FetchIndex::open(&dirs.data, &dirs.fresh_state("next-run"))?;
        index.catch_up(&dirs.data)?;
        assert_eq!(
            (
                unchanged(&index, MESSAGE, "A")?,
                unchanged(&index, MESSAGE, "replacement")?,
                unchanged(&index, removed_only, "lost")?,
            ),
            (false, true, false),
            "the same window name does not prove its records are unchanged"
        );
        assert_eq!(index.catch_up(&dirs.data)?, 0);
        Ok(())
    }

    #[test]
    fn keep_checks_its_writer_after_copying_and_keeps_the_old_index_on_refusal() -> Result<()> {
        let dirs = Dirs::new("keep-revoked")?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        index.keep(&dirs.data, || Ok(()))?;
        let previous = std::fs::read(dirs.data.fetch_index())?;
        let directory = dirs.data.root().join("fetch-index");
        let index = FetchIndex::open(&dirs.data, &dirs.fresh_state("next-run"))?;
        let refused = index.keep(&dirs.data, || {
            assert!(
                names(&directory)?
                    .iter()
                    .any(|name| Path::new(name).extension().is_some_and(|ext| ext == "tmp")),
                "the writer must be checked after the slow copy, before its rename"
            );
            anyhow::bail!("the fetch lease was lost during the copy")
        });

        assert!(
            refused.is_err_and(|error| error.to_string().contains("lease was lost")),
            "a writer that lost its lease replaced the kept index"
        );
        assert_eq!(std::fs::read(dirs.data.fetch_index())?, previous);
        assert_eq!(names(&directory)?, vec!["index.sqlite3"]);
        Ok(())
    }

    #[test]
    fn keep_writes_the_index_whole_and_open_reads_it_back() -> Result<()> {
        let dirs = Dirs::new("keep")?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        let first_opened = index.opened().clone();
        let caught_up = index.catch_up(&dirs.data)?;
        let before = (
            unchanged(&index, MESSAGE, "A")?,
            unchanged(&index, MESSAGE, "B")?,
        );
        let written = index.keep(&dirs.data, || Ok(()))?;
        let on_share = std::fs::metadata(dirs.data.fetch_index())?.len();
        let left = names(
            dirs.data
                .fetch_index()
                .parent()
                .context("the kept index has a directory")?,
        )?;

        let mut reopened = FetchIndex::open(&dirs.data, &dirs.fresh_state("next-run"))?;
        let opened = reopened.opened().clone();
        let after = (
            unchanged(&reopened, MESSAGE, "A")?,
            unchanged(&reopened, MESSAGE, "B")?,
        );
        let caught_up_again = reopened.catch_up(&dirs.data)?;

        assert_eq!(
            first_opened,
            Opened::Rebuilt {
                why: "no kept index".to_owned()
            }
        );
        assert_eq!(caught_up, 1);
        assert_eq!(written, on_share, "keep reports the bytes it wrote");
        assert_eq!(
            left,
            vec!["index.sqlite3".to_owned()],
            "a temporary was left"
        );
        assert_eq!(opened, Opened::Kept { bytes: written });
        assert_eq!(before, (true, false));
        assert_eq!(after, before, "the kept index answers as the one kept");
        assert_eq!(caught_up_again, 0, "the kept index forgot what it had read");
        Ok(())
    }

    #[test]
    fn a_kept_index_reads_records_only_of_missing_windows() -> Result<()> {
        let dirs = Dirs::new("records-read")?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        index.keep(&dirs.data, || Ok(()))?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.fresh_state("next-run"))?;
        assert!(matches!(index.opened(), Opened::Kept { .. }));
        let before = crate::windows::RECORDS_READ.with(std::cell::Cell::get);
        assert_eq!(index.catch_up(&dirs.data)?, 0);
        assert_eq!(
            crate::windows::RECORDS_READ.with(std::cell::Cell::get) - before,
            0
        );

        window(
            &dirs.data,
            "20261025T110000Z-0000",
            13,
            &[record("slack:C0EXAMPLE01/2", "B")],
        )?;
        let before = crate::windows::RECORDS_READ.with(std::cell::Cell::get);
        assert_eq!(index.catch_up(&dirs.data)?, 1);
        assert_eq!(
            crate::windows::RECORDS_READ.with(std::cell::Cell::get) - before,
            1
        );
        let before = crate::windows::RECORDS_READ.with(std::cell::Cell::get);
        assert_eq!(index.catch_up(&dirs.data)?, 0);
        assert_eq!(
            crate::windows::RECORDS_READ.with(std::cell::Cell::get) - before,
            0
        );
        assert!(unchanged(&index, "slack:C0EXAMPLE01/2", "B")?);
        Ok(())
    }

    #[test]
    fn open_rebuilds_from_a_damaged_or_foreign_kept_index() -> Result<()> {
        let dirs = Dirs::new("damaged")?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A")],
        )?;
        let kept = dirs.data.fetch_index();
        std::fs::create_dir_all(kept.parent().context("the kept index has a directory")?)?;
        std::fs::write(&kept, b"these bytes are no SQLite database ".repeat(128))?;
        let mut damaged = FetchIndex::open(&dirs.data, &dirs.state)?;
        let damaged_opened = damaged.opened().clone();
        let damaged_caught_up = damaged.catch_up(&dirs.data)?;
        drop(damaged);

        std::fs::remove_file(&kept)?;
        let foreign = rusqlite::Connection::open(&kept)?;
        foreign.execute_batch("CREATE TABLE other (x TEXT); PRAGMA user_version = 9;")?;
        drop(foreign);
        let mut opened = FetchIndex::open(&dirs.data, &dirs.fresh_state("foreign"))?;
        let foreign_opened = opened.opened().clone();
        let foreign_caught_up = opened.catch_up(&dirs.data)?;
        let answers = unchanged(&opened, MESSAGE, "A")?;
        drop(opened);

        // A file of this version without the index's tables, which no fetch writes.
        std::fs::remove_file(&kept)?;
        let tableless = rusqlite::Connection::open(&kept)?;
        tableless.execute_batch("CREATE TABLE other (x TEXT); PRAGMA user_version = 2;")?;
        drop(tableless);
        let mut opened = FetchIndex::open(&dirs.data, &dirs.fresh_state("tableless"))?;
        let tableless_opened = opened.opened().clone();
        let tableless_caught_up = opened.catch_up(&dirs.data)?;

        let why = |opened: &Opened| match opened {
            Opened::Rebuilt { why } => why.clone(),
            Opened::Kept { .. } => String::new(),
        };
        for (case, opened) in [
            ("damaged", &damaged_opened),
            ("tableless", &tableless_opened),
        ] {
            let why = why(opened);
            assert!(
                why.starts_with("kept index unreadable") && !why.contains('\n'),
                "a {case} kept index was not rebuilt with a one-line reason: {opened:?}"
            );
        }
        assert_eq!(
            foreign_opened,
            Opened::Rebuilt {
                why: "kept index of version 9".to_owned()
            }
        );
        assert_eq!(
            (damaged_caught_up, foreign_caught_up, tableless_caught_up),
            (1, 1, 1)
        );
        assert!(
            answers,
            "the rebuilt index does not answer from the windows"
        );
        Ok(())
    }

    #[test]
    fn open_rebuilds_a_truncated_copy_and_a_version_one_index() -> Result<()> {
        let dirs = Dirs::new("partial-copy")?;
        window(
            &dirs.data,
            "20261025T120000Z-0000",
            12,
            &[record(MESSAGE, "A")],
        )?;
        let mut index = FetchIndex::open(&dirs.data, &dirs.state)?;
        index.catch_up(&dirs.data)?;
        index.keep(&dirs.data, || Ok(()))?;
        let kept = dirs.data.fetch_index();
        let bytes = std::fs::metadata(&kept)?.len();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&kept)?
            .set_len(bytes / 2)?;

        let mut truncated = FetchIndex::open(&dirs.data, &dirs.fresh_state("truncated"))?;
        assert!(matches!(
            truncated.opened(),
            Opened::Rebuilt { why } if why.starts_with("kept index unreadable")
        ));
        assert_eq!(truncated.catch_up(&dirs.data)?, 1);
        assert!(unchanged(&truncated, MESSAGE, "A")?);
        drop(truncated);

        std::fs::remove_file(&kept)?;
        let old = rusqlite::Connection::open(&kept)?;
        old.execute_batch(
            "CREATE TABLE indexed (window TEXT PRIMARY KEY) WITHOUT ROWID;
             CREATE TABLE delivered (
                 pointer TEXT PRIMARY KEY, version BLOB NOT NULL, window TEXT NOT NULL
             ) WITHOUT ROWID;
             PRAGMA user_version = 1;",
        )?;
        drop(old);
        let mut reopened = FetchIndex::open(&dirs.data, &dirs.fresh_state("version-one"))?;
        assert_eq!(
            reopened.opened(),
            &Opened::Rebuilt {
                why: "kept index of version 1".to_owned()
            }
        );
        assert_eq!(reopened.catch_up(&dirs.data)?, 1);
        assert!(unchanged(&reopened, MESSAGE, "A")?);
        Ok(())
    }
}
