//! The messages a store's index notes without their body, and reading them from their windows.
//!
//! [`Keep`](super::Keep) decides which records the index holds whole. Each other record is a
//! `dropped` row with its pointer, version, thread, source, author id, times, the window that
//! first held it, the window that last delivered it, and the rule that noted it; a null last
//! delivering window means the window that first held it delivered it. A message's versions are
//! all in `record` or all in `dropped`, never some in each: holding a version whole brings the
//! noted versions in first ([`read_back`]), all of them or none.
//!
//! A read that names a noted message reads each version from the window that first held it,
//! which a completed window never stops doing, and answers with them as the rows a replay that
//! held every record whole would have stored, in that replay's order, and writes nothing: a read
//! never takes the index's write lock. A version that window no longer holds, as after an edit
//! of the share by hand, or a window that cannot be read, fails the read, naming the window; a
//! rebuild from the windows as they are now restores it. A load holds whole each noted message
//! the tree cites ([`Store::hold_cited`]).

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use rusqlite::types::ToSqlOutput;
use rusqlite::{params, Connection, OptionalExtension, ToSql};

use super::{version, Store, Stored};
use crate::record::Record;
use crate::windows::{Window, WindowId};

mod bounded;
pub(super) use bounded::read_back_bounded;

#[cfg(test)]
mod probes;
#[cfg(test)]
pub(crate) use probes::note_probe;
#[cfg(test)]
pub(super) use probes::{
    batch_probe, insert_probe, memory_probe, race_probe, say_probe, scan_probe, write_race_probe,
};

/// Says on standard error that `pointer` stays noted without its body, and why, naming the
/// window: a message is held whole with every version or not at all.
pub(super) fn kept_noted(pointer: &str, why: &str) {
    #[cfg(test)]
    say_probe::observe();
    eprintln!("ctx: {pointer} stays noted without its body: {why}");
}

/// The table beside `record`: `dropped`, the messages noted without their body. Its rowid order
/// is the order a replay noted them in, which breaks a tie between two versions seen last by
/// the same fetch as `record`'s rowid does. A GitHub record names no thread, so `dropped_thread`
/// indexes only the notes that name one. `cited_record` holds, for each record of the tree whose
/// citations the index holds whole, the SHA-256 digest of the text it held them for
/// ([`Store::hold_cited`]). `stuck` holds each noted message a window should have held whole
/// but could not, as a window one of its versions was in is gone or cannot be read, with that
/// window, so each load retries that message alone ([`Store::retry_stuck`]); its rows go in the
/// transaction that holds the message whole, so no message is both stuck and held whole.
pub(super) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS dropped (
        pointer TEXT NOT NULL,
        version TEXT NOT NULL,
        thread TEXT,
        thread_key TEXT NOT NULL,
        source TEXT NOT NULL,
        ts TEXT NOT NULL,
        author_id TEXT,
        fetched_at TEXT NOT NULL,
        last_seen TEXT NOT NULL,
        window TEXT NOT NULL,
        delivered_window TEXT,
        rule TEXT NOT NULL
    );
    CREATE UNIQUE INDEX IF NOT EXISTS dropped_version ON dropped(pointer, version);
    CREATE INDEX IF NOT EXISTS dropped_thread ON dropped(thread) WHERE thread IS NOT NULL;
    CREATE INDEX IF NOT EXISTS dropped_thread_key ON dropped(thread_key);
    CREATE INDEX IF NOT EXISTS dropped_source_ts ON dropped(source, ts);
    CREATE INDEX IF NOT EXISTS dropped_author ON dropped(author_id) WHERE author_id IS NOT NULL;
    CREATE TABLE IF NOT EXISTS cited_record (
        path TEXT PRIMARY KEY,
        digest BLOB NOT NULL
    );
    CREATE TABLE IF NOT EXISTS stuck (
        pointer TEXT NOT NULL,
        window TEXT NOT NULL,
        PRIMARY KEY (pointer, window)
    );
";

/// Records that `pointer`, which the window `window` should have held whole, stays noted, in
/// the caller's transaction, so each later load retries it alone ([`Store::retry_stuck`]).
pub(super) fn note_stuck(conn: &Connection, pointer: &str, window: &str) -> Result<()> {
    conn.prepare_cached("INSERT OR IGNORE INTO stuck(pointer, window) VALUES (?1, ?2)")
        .context("preparing the note of a message held whole too early")?
        .execute(params![pointer, window])
        .with_context(|| format!("noting that {pointer} stays noted"))?;
    Ok(())
}

/// The newest of `rows` for each pointer: the version seen last, the later in a whole replay's
/// order on a tie, as a whole index's read of its newest row picks it, with the newest window
/// that delivered any of the pointer's versions, as a whole index's read gives it
/// ([`super::Stored::window`]).
fn newest_of(rows: Vec<Row>) -> BTreeMap<String, Row> {
    let mut newest = BTreeMap::<String, Row>::new();
    let mut delivering = BTreeMap::<String, String>::new();
    for row in rows {
        let window = delivering.entry(row.record.pointer.clone()).or_default();
        if row.window > *window {
            row.window.clone_into(window);
        }
        match newest.entry(row.record.pointer.clone()) {
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(row);
            }
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                if row.last_seen >= entry.get().last_seen {
                    entry.insert(row);
                }
            }
        }
    }
    for (pointer, row) in &mut newest {
        if let Some(window) = delivering.remove(pointer) {
            row.window = window;
        }
    }
    newest
}

/// The name a note records for the eligibility rule that made it: the rule's fingerprint in
/// sixteen hexadecimal digits, then the version of the ctx that applied it. The fingerprint
/// hashes the rule's settings, not the code that judges by them, and another release may judge
/// a message differently under the same settings, as when it keeps a kind of message this one
/// drops; so a note another release made is read back for this release's rule to judge, as a
/// note another rule made is ([`Store::thread_messages`]). It is text, not an integer, since
/// SQLite's integers are signed and a fingerprint can be any `u64`.
pub(super) struct RuleName(String);

impl RuleName {
    /// The name of the eligibility rule of fingerprint `fingerprint`, as this release of ctx
    /// applies it.
    pub(super) fn of(fingerprint: u64) -> Self {
        Self(format!("{fingerprint:016x}-{}", env!("CARGO_PKG_VERSION")))
    }
}

impl ToSql for RuleName {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        self.0.to_sql()
    }
}

/// A noted version: its pointer and version.
type Key = (String, String);

/// A noted version's window and fetch times, by [`Key`].
type Notes = BTreeMap<Key, Note>;

/// A noted version's window, where the replay met it first, the window that last delivered it,
/// and its first and last fetch times.
struct Note {
    window: WindowId,
    delivered_window: String,
    /// The source that delivered it.
    source: String,
    fetched_at: String,
    last_seen: String,
}

/// A noted version's body, read from its window.
struct Body {
    /// Where it is among the window's records of its source, in window order: with `source`,
    /// where a replay stores it, as [`Window::records_by_source`] groups a window's records by
    /// source.
    place: usize,
    source: String,
    record: Record,
    #[cfg(test)]
    alive: memory_probe::Alive,
}

impl Body {
    fn new(place: usize, source: String, record: Record) -> Self {
        Self {
            place,
            source,
            record,
            #[cfg(test)]
            alive: memory_probe::Alive::new(),
        }
    }
}

/// Why no window gave a noted version's body, naming the window.
enum Missing {
    /// The window that first held it is gone or no longer holds it.
    Gone(String),
    /// Its window could not be read.
    Unreadable(String),
}

impl Missing {
    fn why(&self) -> &str {
        match self {
            Self::Gone(why) | Self::Unreadable(why) => why,
        }
    }
}

/// Why `key`, which `note` first saw in its window, cannot be read: that window is gone or no
/// longer holds it, which only an edit of the share by hand does, and what restores the index.
fn gone(key: &Key, note: &Note) -> Missing {
    Missing::Gone(format!(
        "version {} of {} is not in window {}, which held it: the window was removed or edited \
         on the share; to rebuild the index from the windows as they are now, restart `ctx \
         serve`, or for the command line remove the store.sqlite3 that `ctx state path` names",
        key.1.get(..12).unwrap_or(&key.1),
        key.0,
        note.window
    ))
}

/// What reading the windows found of some notes: each version's body, and each version no window
/// gave, with why.
#[derive(Default)]
pub(super) struct Bodies {
    found: BTreeMap<Key, Body>,
    missing: BTreeMap<Key, Missing>,
}

impl Bodies {
    /// The bodies of every noted version of `pointers`, read from the windows under `windows`.
    /// A caller that reads them before it takes the write lock and then gives them to
    /// [`read_back`] under it does not hold the lock while the share is read.
    ///
    /// A window that is gone, or that cannot be read, leaves the versions it held missing, each
    /// with why. Only a windows directory that cannot be read, or that holds no window, as a share
    /// that is not mounted, is an error.
    pub(super) fn of(
        conn: &Connection,
        windows: &Path,
        pointers: &BTreeSet<String>,
    ) -> Result<Self> {
        read_bodies(windows, &noted(conn, pointers)?)
    }

    /// Why `pointer` cannot be read whole: the first of its versions no window gave.
    pub(super) fn missing_of(&self, pointer: &str) -> Option<&str> {
        self.missing
            .range((
                std::ops::Bound::Included((pointer.to_owned(), String::new())),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .filter(|(key, _)| key.0 == pointer)
            .map(|(_, missing)| missing.why())
    }

    /// Keeps `record`, which this batch noted as version `version` at `place` of its source's
    /// records in its window, as that note's body: a later record of the same batch holds the
    /// message whole, and the body of the note is the record in hand, so nothing is read for it
    /// under the write lock.
    pub(super) fn noted_here(
        &mut self,
        record: &Record,
        version: String,
        source: &str,
        place: usize,
    ) {
        self.found.insert(
            (record.pointer.clone(), version),
            Body::new(place, source.to_owned(), record.clone()),
        );
    }

    /// Notes each of `keys` missing, as their window could not be read.
    fn unreadable<'k>(&mut self, keys: impl IntoIterator<Item = &'k Key>, why: &str) {
        for key in keys {
            self.found.remove(key);
            self.missing
                .insert(key.clone(), Missing::Unreadable(why.to_owned()));
        }
    }
}

/// The messages of a thread the index holds, read in one transaction.
pub struct ThreadMessages {
    /// The newest version of each message the reader's eligibility rule is to judge, in
    /// source-time order, with the id of the source that stored it: each message the index holds
    /// whole, and each another rule noted, read from its window.
    pub held: Vec<(String, Record)>,
    /// How many messages the reader's rule noted without their body, each counted under the
    /// thread of its newest noted version: messages that rule drops.
    pub dropped: usize,
}

/// The messages of a thread the index holds as [`ThreadMessages`] gives them, with the windows a
/// thread's unit and its ledger read, read in one transaction.
#[derive(Debug)]
pub struct ThreadHeld {
    /// The messages of [`ThreadMessages::held`], each with the source that stored it and the
    /// newest window that delivered any of its versions ([`Stored::window`]).
    pub held: Vec<Stored>,
    /// [`ThreadMessages::dropped`].
    pub dropped: usize,
    /// The newest window that delivered any version of one of the messages
    /// [`ThreadHeld::dropped`] counts, taken from their notes: the reader's rule drops each of
    /// them, so its window is all a reader needs of it, and no window is read for it. A note keeps
    /// the window it records even when that window was removed or edited by hand, as the count
    /// keeps it.
    pub dropped_window: Option<String>,
}

/// A thread read that leaves out the noted messages it cannot read ([`Store::thread_readable`]).
pub struct ThreadRead {
    /// The newest version of the parent and of each reply it could read, in source-time order.
    pub records: Vec<Record>,
    /// Each noted message it left out, as `<pointer>: <why>`, naming the window that could not
    /// give it.
    pub unreadable: Vec<String>,
}

impl ThreadHeld {
    /// Whether the index holds no message of the thread.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.held.is_empty() && self.dropped == 0
    }

    /// The newest window that last delivered one of the thread's messages, `None` when no
    /// window delivered any.
    #[must_use]
    pub fn newest_window(&self) -> Option<&str> {
        self.held
            .iter()
            .filter_map(|stored| stored.window.as_deref())
            .chain(self.dropped_window.as_deref())
            .max()
    }
}

/// Where and by which rule a noted record was delivered.
#[derive(Clone, Copy)]
pub(super) struct NoteDelivery<'a> {
    pub source: &'a str,
    pub fetched_at: &'a str,
    pub window: &'a WindowId,
    pub rule: &'a RuleName,
}

impl Store {
    /// Notes `record`, of version `version`, without its body, as first stored from `window` at
    /// `fetched_at` by the eligibility rule named `rule`, or notes that this fetch saw it again;
    /// the count is the versions it added.
    pub(super) fn note(
        conn: &Connection,
        record: &Record,
        version: &str,
        delivery: NoteDelivery<'_>,
    ) -> Result<usize> {
        #[cfg(test)]
        note_probe::saw(conn.path(), &record.pointer);
        let NoteDelivery {
            source,
            fetched_at,
            window,
            rule,
        } = delivery;
        let added = conn
            .prepare_cached(
                "INSERT OR IGNORE INTO dropped(
                     pointer, version, thread, thread_key, source, ts, author_id,
                     fetched_at, last_seen, window, delivered_window, rule)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, NULL, ?10)",
            )
            .context("preparing a noted message's insertion")?
            .execute(params![
                record.pointer,
                version,
                record.thread,
                record.thread_key(),
                source,
                record.ts.to_rfc3339(),
                record.author_id,
                fetched_at,
                window.as_str(),
                rule,
            ])
            .with_context(|| format!("noting record {}", record.pointer))?;
        if added == 0 {
            conn.prepare_cached(
                "UPDATE dropped SET last_seen = ?3,
                    delivered_window = CASE WHEN ?4 THEN delivered_window ELSE ?5 END
                 WHERE pointer = ?1 AND version = ?2 AND last_seen < ?3",
            )
            .context("preparing a noted message's refresh")?
            .execute(params![
                record.pointer,
                version,
                fetched_at,
                record.context,
                window.as_str()
            ])
            .with_context(|| format!("recording this fetch of noted record {}", record.pointer))?;
        }
        Ok(added)
    }

    /// Whether the index holds any version of `pointer` whole.
    pub(super) fn holds_whole(conn: &Connection, pointer: &str) -> Result<bool> {
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM record WHERE pointer = ?1)")
            .context("preparing the held-whole lookup")?
            .query_row([pointer], |row| row.get(0))
            .with_context(|| format!("reading whether {pointer} is held whole"))
    }

    /// Whether the index notes any version of `pointer` without its body.
    pub(super) fn is_noted(conn: &Connection, pointer: &str) -> Result<bool> {
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM dropped WHERE pointer = ?1)")
            .context("preparing the noted lookup")?
            .query_row([pointer], |row| row.get(0))
            .with_context(|| format!("reading whether {pointer} is noted"))
    }

    /// The newest version of each of `pointers` the index notes, read from the windows without
    /// writing: the version seen last, the later in a whole replay's order on a tie, as a whole
    /// index's read of its newest row picks it.
    ///
    /// # Errors
    ///
    /// Returns an error naming the window when a version is not in the window that held it, or
    /// that window cannot be read: the answer needs that window, and a read never answers with
    /// part of a message.
    pub(super) fn newest_noted(
        &self,
        pointers: &BTreeSet<String>,
    ) -> Result<BTreeMap<String, Row>> {
        Ok(newest_of(self.noted_rows(pointers)?))
    }

    /// [`Store::newest_noted`], leaving out each message one of whose versions cannot be read:
    /// its version is not in the window that held it, or that window cannot be read. Each one
    /// left out is returned with why, naming the window.
    pub(super) fn newest_noted_readable(
        &self,
        pointers: &BTreeSet<String>,
    ) -> Result<(BTreeMap<String, Row>, BTreeMap<String, String>)> {
        let (rows, unreadable) = self.readable_rows(pointers)?;
        Ok((newest_of(rows), unreadable))
    }

    /// The newest version of `pointer` the index notes, read from its window, as
    /// [`Store::newest_noted`] reads it, or `None` when the index notes none.
    pub(super) fn newest_one(&self, pointer: &str) -> Result<Option<Row>> {
        Ok(self
            .newest_noted(&BTreeSet::from([pointer.to_owned()]))?
            .into_values()
            .next())
    }

    /// Every version of `pointers` the index notes, read from the windows without writing, as a
    /// whole index's rows for them, in that index's rowid order.
    ///
    /// # Errors
    ///
    /// Returns an error naming the window when a version cannot be read, as
    /// [`Store::newest_noted`] does.
    pub(super) fn noted_rows(&self, pointers: &BTreeSet<String>) -> Result<Vec<Row>> {
        let (rows, unreadable) = self.readable_rows(pointers)?;
        if let Some((pointer, why)) = unreadable.iter().next() {
            bail!("reading {pointer}, which the index notes without its body: {why}");
        }
        Ok(rows)
    }

    /// Every version of `pointers` the index notes that the windows gave, as a whole index's
    /// rows for them, with each message no window could give whole and why, naming the window:
    /// the one read both [`Store::noted_rows`], which refuses such a message, and
    /// [`Store::newest_noted_readable`], which leaves it out, are built on.
    fn readable_rows(
        &self,
        pointers: &BTreeSet<String>,
    ) -> Result<(Vec<Row>, BTreeMap<String, String>)> {
        #[cfg(test)]
        race_probe::run()?;
        if pointers.is_empty() {
            return Ok((Vec::new(), BTreeMap::new()));
        }
        let notes = noted(&self.conn, pointers)?;
        let mut bodies = read_bodies(&self.windows, &notes)?;
        let unreadable: BTreeMap<String, String> = pointers
            .iter()
            .filter_map(|pointer| {
                bodies
                    .missing_of(pointer)
                    .map(|why| (pointer.clone(), why.to_owned()))
            })
            .collect();
        let readable: Notes = notes
            .into_iter()
            .filter(|(key, _)| !unreadable.contains_key(&key.0))
            .collect();
        Ok((rows_of(&readable, &mut bodies), unreadable))
    }

    /// The pointers of the noted messages that are `thread` or name it as their thread.
    pub(super) fn noted_in_thread(&self, thread: &str) -> Result<BTreeSet<String>> {
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT pointer FROM dropped WHERE pointer = ?1 OR thread = ?1",
            )
            .context("preparing the noted messages of a thread")?;
        pointers_of(&mut statement, params![thread])
            .with_context(|| format!("reading the noted messages of thread {thread}"))
    }

    /// The pointers of the noted messages of the thread `key` one of whose versions an
    /// eligibility rule other than the reader's noted.
    fn noted_by_other_rules(&self, key: &str) -> Result<BTreeSet<String>> {
        let mut statement = self
            .conn
            .prepare_cached(
                "SELECT DISTINCT pointer FROM dropped AS noted
                 WHERE thread_key = ?1 AND EXISTS (
                     SELECT 1 FROM dropped AS other
                     WHERE other.pointer = noted.pointer AND other.rule != ?2)",
            )
            .context("preparing the lookup of other rules' notes")?;
        pointers_of(&mut statement, params![key, self.rule])
            .with_context(|| format!("reading other rules' notes in thread {key}"))
    }

    /// The newest version of each message of the thread `key` that an eligibility rule other
    /// than the reader's noted, read from the windows for the reader's rule to judge, with the
    /// source that stored it and the window that last delivered it: a note the reader's rule
    /// made is a message that rule drops, and a note another rule made is not known to be one.
    pub(super) fn judged_in_thread(&self, key: &str) -> Result<Vec<Stored>> {
        let pointers = self.noted_by_other_rules(key)?;
        Ok(self
            .newest_noted(&pointers)?
            .into_values()
            .filter(|row| row.record.thread_key() == key)
            .map(Row::into_stored)
            .collect())
    }

    /// The thread `key`'s messages: the newest version of each one the index holds whole, or
    /// that another eligibility rule than the reader's noted, in source-time order, with the
    /// source that stored it, and how many messages the reader's rule noted, each counted under
    /// the thread of its newest noted version as a held message is listed under its newest
    /// version's. Together they are every message of the thread the store holds.
    ///
    /// A message another rule noted is read from its window for the reader's rule to judge, and
    /// nothing is written. The list and the count are read in one transaction, so a message a
    /// writer brings in between them is in one of them, not neither.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored record cannot be decoded, or the
    /// windows directory or a window cannot be read.
    pub fn thread_messages(&self, key: &str) -> Result<ThreadMessages> {
        let thread = self.thread_held(key)?;
        Ok(ThreadMessages {
            held: thread
                .held
                .into_iter()
                .map(|stored| (stored.source, stored.record))
                .collect(),
            dropped: thread.dropped,
        })
    }

    /// The thread `key`'s messages as [`Store::thread_messages`] reads them, each one listed
    /// with the window that last delivered it, and the newest window that last delivered one of
    /// the messages the reader's rule noted, read from their notes alone: no window is read for
    /// a message the reader's rule drops.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read, a stored record cannot be decoded, or the
    /// windows directory or a window cannot be read.
    pub fn thread_held(&self, key: &str) -> Result<ThreadHeld> {
        self.reading(|| {
            let held = self.thread_rows(key)?;
            let (count, dropped_window): (i64, Option<String>) = self
                .conn
                .prepare_cached(
                    "SELECT COUNT(*), MAX((
                         SELECT MAX(COALESCE(delivered_window, window)) FROM dropped
                         WHERE pointer = newest.pointer))
                     FROM dropped AS newest
                     WHERE thread_key = ?1
                       AND rowid = (
                           SELECT rowid FROM dropped
                           WHERE pointer = newest.pointer
                           ORDER BY last_seen DESC, rowid DESC
                           LIMIT 1)
                       AND NOT EXISTS (
                           SELECT 1 FROM dropped AS other
                           WHERE other.pointer = newest.pointer AND other.rule != ?2)",
                )
                .context("preparing the noted messages count")?
                .query_row(params![key, self.rule], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })
                .with_context(|| format!("counting the noted messages of thread {key}"))?;
            Ok(ThreadHeld {
                held,
                dropped: usize::try_from(count)
                    .context("a count of noted messages is never negative")?,
                dropped_window,
            })
        })
    }

    /// The thread key of the newest noted version of `pointer`, when the index notes it.
    pub(super) fn noted_thread_key(&self, pointer: &str) -> Result<Option<String>> {
        self.conn
            .prepare_cached(
                "SELECT thread_key FROM dropped WHERE pointer = ?1
                 ORDER BY last_seen DESC, rowid DESC LIMIT 1",
            )
            .context("preparing the noted thread-key lookup")?
            .query_row([pointer], |row| row.get(0))
            .optional()
            .context("reading a noted message's thread key")
    }
}

/// A noted version as a whole index's row for it would hold it.
pub(super) struct Row {
    pub(super) source: String,
    pub(super) record: Record,
    /// The version's digest.
    pub(super) version: String,
    /// When a replay first met it: its note's first fetch.
    pub(super) fetched_at: String,
    pub(super) last_seen: String,
    /// The window that last delivered it.
    pub(super) window: String,
    /// Counts this row as a body still alive until the row is dropped.
    #[cfg(test)]
    _alive: memory_probe::Alive,
}

impl Row {
    pub(super) fn into_stored(self) -> Stored {
        Stored {
            source: self.source,
            window: Some(self.window),
            record: self.record,
        }
    }

    /// The row a whole index holds for the version `key` that `note` notes, with its `body`.
    fn of(key: &Key, note: &Note, body: Body) -> Self {
        Self {
            source: body.source,
            record: body.record,
            version: key.1.clone(),
            fetched_at: note.fetched_at.clone(),
            last_seen: note.last_seen.clone(),
            window: note.delivered_window.clone(),
            #[cfg(test)]
            _alive: body.alive,
        }
    }
}

/// Where a whole replay meets a noted version: its first fetch, the window that first held it,
/// and its place there, its source's records in window order.
type Order = (String, WindowId, String, usize);

/// The noted versions of `notes` that `bodies` found, as a whole index's rows for them, in the
/// order a whole replay stores them: by first fetch time, then window, then place in the window,
/// so their order within each message is that index's rowid order. A caller first checks that
/// no version of a message it reads or holds whole is missing ([`Bodies::missing_of`]), since a
/// version `bodies` lacks has no row. The bodies used are taken out of `bodies`.
fn rows_of(notes: &Notes, bodies: &mut Bodies) -> Vec<Row> {
    let mut rows: Vec<(Order, Row)> = notes
        .iter()
        .filter_map(|(key, note)| bodies.found.remove(key).map(|body| (key, note, body)))
        .map(|(key, note, body)| {
            let order = (
                note.fetched_at.clone(),
                note.window.clone(),
                body.source.clone(),
                body.place,
            );
            (order, Row::of(key, note, body))
        })
        .collect();
    rows.sort_by(|left, right| left.0.cmp(&right.0));
    rows.into_iter().map(|(_, row)| row).collect()
}

/// Brings into the record table, on `conn`, every version of each of `pointers` noted now, with
/// the bodies `bodies` holds and any body they lack read now, and removes their notes: what a
/// writer does before it holds whole a version of a noted message. A caller that read `bodies`
/// before it took the write lock passes them in, so the share is read under the lock only for a
/// version noted since; `bodies` keeps the ones it does not use. The versions go in as
/// [`rows_of`] gives them, so their rowid order within each message is a whole replay's.
///
/// A message is brought in whole or not at all: one of whose versions is not in the window that
/// held it, or in a window that cannot be read, keeps every note it has. The messages kept noted
/// so are returned, each with why, naming the window.
pub(super) fn read_back(
    conn: &Connection,
    windows: &Path,
    pointers: &BTreeSet<String>,
    bodies: &mut Bodies,
) -> Result<BTreeMap<String, String>> {
    let notes = noted(conn, pointers)?;
    #[cfg(test)]
    scan_probe::observe(notes.len());
    // A version of a message another version of which is missing is not read: the message
    // cannot be held whole, so it is kept noted below either way.
    let unread: Vec<(&Key, &Note)> = notes
        .iter()
        .filter(|(key, _)| {
            !bodies.found.contains_key(*key)
                && !bodies.missing.contains_key(*key)
                && bodies.missing_of(&key.0).is_none()
        })
        .collect();
    if !unread.is_empty() {
        let read = read_bodies(windows, unread)?;
        bodies.found.extend(read.found);
        bodies.missing.extend(read.missing);
    }
    let kept: BTreeMap<String, String> = pointers
        .iter()
        .filter_map(|pointer| {
            bodies
                .missing_of(pointer)
                .map(|why| (pointer.clone(), why.to_owned()))
        })
        .collect();
    let whole: Notes = notes
        .into_iter()
        .filter(|(key, _)| !kept.contains_key(&key.0))
        .collect();
    for row in rows_of(&whole, bodies) {
        insert_row(conn, &row)?;
    }
    for pointer in pointers
        .iter()
        .filter(|pointer| !kept.contains_key(*pointer))
    {
        forget(conn, pointer)?;
    }
    Ok(kept)
}

/// Removes the notes of `pointer`, which the record table now holds whole with every version,
/// and its `stuck` rows, in the caller's transaction.
fn forget(conn: &Connection, pointer: &str) -> Result<()> {
    for statement in [
        "DELETE FROM dropped WHERE pointer = ?1",
        "DELETE FROM stuck WHERE pointer = ?1",
    ] {
        conn.prepare_cached(statement)
            .context("preparing the removal of read-back notes")?
            .execute([pointer])
            .with_context(|| format!("removing the notes of {pointer}"))?;
    }
    Ok(())
}

/// Inserts one read-back version with the metadata of the original replay.
fn insert_row(conn: &Connection, row: &Row) -> Result<()> {
    #[cfg(test)]
    insert_probe::count()?;
    let record = &row.record;
    let scheme = record
        .pointer
        .split_once(':')
        .map(|(scheme, _)| scheme)
        .ok_or_else(|| anyhow!("noted record pointer {} is not canonical", record.pointer))?;
    let json = serde_json::to_string(record)
        .with_context(|| format!("serializing record {}", record.pointer))?;
    conn.prepare_cached(
        "INSERT INTO record(
             pointer, version, scheme, source, stream, thread, thread_key, ts, fetched_at,
             last_seen, window, json)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )?
    .execute(params![
        record.pointer,
        row.version,
        scheme,
        row.source,
        record.stream,
        record.thread,
        record.thread_key(),
        record.ts.to_rfc3339(),
        row.fetched_at,
        row.last_seen,
        row.window,
        json,
    ])
    .with_context(|| format!("reading back record {}", record.pointer))?;
    Ok(())
}

/// The noted versions of `pointers`, read [`LOOKUP`] pointers at a time: a load that holds whole
/// a window's messages reads the notes twice, once before the write lock and once under it, so
/// the cost of a statement per pointer tells on a window that sights many noted messages again.
fn noted(conn: &Connection, pointers: &BTreeSet<String>) -> Result<Notes> {
    /// How many pointers one statement asks for. Each lookup of this many is one prepared
    /// statement, which SQLite's cache keeps, and every lookup but the last asks for this many.
    const LOOKUP: usize = 512;
    let mut notes = Notes::new();
    let all: Vec<&String> = pointers.iter().collect();
    for chunk in all.chunks(LOOKUP) {
        let places = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(",");
        let mut lookup = conn
            .prepare_cached(&format!(
                "SELECT pointer, version, fetched_at, last_seen, window,
                     COALESCE(delivered_window, window), source
                 FROM dropped WHERE pointer IN ({places})"
            ))
            .context("preparing the noted versions lookup")?;
        let rows = lookup
            .query_map(rusqlite::params_from_iter(chunk), |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                ))
            })
            .context("reading the noted versions")?;
        for row in rows {
            let (pointer, version, fetched_at, last_seen, window, delivered_window, source) =
                row.context("reading a noted version")?;
            let window = WindowId::parse(&window)
                .with_context(|| format!("reading the window of a noted version of {pointer}"))?;
            notes.insert(
                (pointer, version),
                Note {
                    window,
                    delivered_window,
                    source,
                    fetched_at,
                    last_seen,
                },
            );
        }
    }
    Ok(notes)
}

/// The body of each version in `notes`, read once per window from the window that held it, which
/// a completed window never stops doing: only an edit of the share by hand removes a window or a
/// line, and then the version is missing as gone, with what restores the index. A version whose
/// window cannot be read is missing as unreadable, naming the window. The windows directory
/// itself missing is an error, not every window gone: a share that is not mounted holds no
/// answer.
///
/// Every window's completion is checked first, which costs a look at its files and reads none of
/// them: a message one of whose windows is gone or cannot be read cannot be read whole, so no
/// window is read for it. Its versions in the other windows are then neither found nor missing,
/// and [`Bodies::missing_of`] names the one that is missing.
fn read_bodies<'n>(
    windows: &Path,
    notes: impl IntoIterator<Item = (&'n Key, &'n Note)>,
) -> Result<Bodies> {
    let notes: BTreeMap<&Key, &Note> = notes.into_iter().collect();
    let mut by_window = BTreeMap::<&WindowId, BTreeSet<&Key>>::new();
    for (key, note) in &notes {
        by_window.entry(&note.window).or_default().insert(*key);
    }
    let mut bodies = Bodies::default();
    let lost = |bodies: &mut Bodies, keys: BTreeSet<&Key>| {
        for key in keys {
            if let Some(note) = notes.get(key) {
                bodies.missing.insert(key.clone(), gone(key, note));
            }
        }
    };
    let mut readable = Vec::new();
    for (window, keys) in by_window {
        let dir = windows.join(window.as_str());
        match complete(windows, &dir)? {
            Completion::Complete => readable.push((window, dir, keys)),
            Completion::Incomplete => lost(&mut bodies, keys),
            Completion::Unreadable(why) => bodies.unreadable(keys, &why),
        }
    }
    for (window, dir, keys) in readable {
        let mut keys: BTreeSet<&Key> = keys
            .into_iter()
            .filter(|key| bodies.missing_of(&key.0).is_none())
            .collect();
        if keys.is_empty() {
            continue;
        }
        let window = Window {
            id: window.clone(),
            dir,
        };
        match read_from(&window, &mut keys, &mut bodies) {
            Ok(()) => lost(&mut bodies, keys),
            Err(error) => bodies.unreadable(keys, &format!("{error:#}")),
        }
    }
    Ok(bodies)
}

/// The pointers `statement`, a query whose first column is a pointer, gives for `parameters`.
fn pointers_of(
    statement: &mut rusqlite::Statement<'_>,
    parameters: impl rusqlite::Params,
) -> Result<BTreeSet<String>> {
    statement
        .query_map(parameters, |row| row.get(0))?
        .collect::<rusqlite::Result<BTreeSet<String>>>()
        .map_err(Into::into)
}

/// What a window's completion files say of it.
enum Completion {
    /// It holds every file that marks a window complete.
    Complete,
    /// A file is not there: the window is not complete, or was removed.
    Incomplete,
    /// A file could not be read, which tells nothing of what the window holds; why, naming it.
    Unreadable(String),
}

/// Whether the window at `dir`, under `windows`, holds every file that marks a window complete
/// ([`crate::windows::COMPLETE_FILES`]). A file that is not there makes the window incomplete,
/// and one that cannot be read makes it unreadable. A windows directory that cannot be read or
/// holds no window at all, as a share that is not mounted does, is an error: neither tells that
/// the window was removed.
fn complete(windows: &Path, dir: &Path) -> Result<Completion> {
    for name in crate::windows::COMPLETE_FILES {
        let path = dir.join(name);
        match std::fs::metadata(&path) {
            Ok(found) if found.is_file() => {}
            Ok(_) => return Ok(Completion::Incomplete),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut entries = std::fs::read_dir(windows).with_context(|| {
                    format!(
                        "reading noted messages: the windows directory {} cannot be read",
                        windows.display()
                    )
                })?;
                if entries
                    .next()
                    .transpose()
                    .with_context(|| format!("reading entries in {}", windows.display()))?
                    .is_none()
                {
                    bail!(
                        "reading noted messages: the windows directory {} holds no window",
                        windows.display()
                    );
                }
                return Ok(Completion::Incomplete);
            }
            Err(error) => {
                return Ok(Completion::Unreadable(format!(
                    "reading {}: {error}",
                    path.display()
                )));
            }
        }
    }
    Ok(Completion::Complete)
}

/// Reads from `window` the body of each version `keys` names that it holds into `bodies`, and
/// leaves in `keys` the versions it does not hold, or, when the window cannot be read, the ones
/// it had not found yet.
fn read_from(window: &Window, keys: &mut BTreeSet<&Key>, bodies: &mut Bodies) -> Result<()> {
    let pointers: BTreeSet<&str> = keys.iter().map(|(pointer, _)| pointer.as_str()).collect();
    window.visit_selected(&pointers, |place, sourced| {
        let record = sourced.record;
        let key = (record.pointer.clone(), version(&record)?);
        if keys.remove(&key) {
            bodies
                .found
                .insert(key, Body::new(place, sourced.source, record));
        }
        Ok(())
    })
}
