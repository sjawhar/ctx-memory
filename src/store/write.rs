//! How the index stores a window's records: each held whole or noted, as [`Keep`] decides, a
//! noted message held whole with every version or not at all, and a window marked read once it
//! is stored.

use std::collections::BTreeSet;

use anyhow::{anyhow, Context as _, Result};
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, Transaction, TransactionBehavior};

use super::dropped::{self, RuleName};
use super::{version, Keep, Store};
use crate::config::DataDir;
use crate::record::Record;
use crate::windows::{self, Window, WindowId};

impl Store {
    /// Inserts the versions of `records` the store does not hold yet, and notes that this fetch
    /// saw the ones it does. Every record is held whole: these are records a caller has in hand
    /// and asks to keep, such as a live resolution's.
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
        self.put(source, records, fetched_at, None)
    }

    /// Stores a window using the all-records policy.
    #[cfg(test)]
    pub(super) fn put_delivered(
        &self,
        source: &str,
        records: &[Record],
        fetched_at: DateTime<Utc>,
        window: Option<&WindowId>,
    ) -> Result<usize> {
        let keep = Keep::everything();
        self.put(source, records, fetched_at, window.map(|id| (id, &keep)))
    }

    /// Moves existing notes into the staging replay one message at a time. Only a staging
    /// connection calls this; no other connection can be delayed while it streams the share.
    /// It returns the messages it left noted, as a window one of their versions was in is gone
    /// or cannot be read ([`dropped::read_back_bounded`]).
    pub(super) fn promote_rebuild(
        &self,
        records: &[Record],
        held: &[bool],
    ) -> Result<BTreeSet<String>> {
        let pointers = self.noted_and_held(records, held)?;
        let mut kept = BTreeSet::new();
        if pointers.is_empty() {
            return Ok(kept);
        }
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("starting replay promotion")?;
        for pointer in pointers {
            if let Some(why) = dropped::read_back_bounded(&transaction, &self.windows, &pointer)? {
                self.say_kept_noted(&pointer, &why);
                kept.insert(pointer);
            }
        }
        transaction
            .commit()
            .context("committing replay promotion")?;
        Ok(kept)
    }

    /// Stores one source group during a staging replay without accumulating the bodies of
    /// several noted messages beside the current parsed window: a message the index noted
    /// before this group is held whole one message at a time ([`Store::promote_rebuild`]), and
    /// one this group notes and later holds whole has the group's own record as its body
    /// ([`Store::put_decided`]). A message one of whose versions is in a window that is gone or
    /// cannot be read stays noted, with this sighting noted too, and is recorded as stuck in
    /// the same transaction, so each later load retries it alone ([`Store::retry_stuck`]).
    pub(super) fn put_rebuild(
        &self,
        source: &str,
        records: &[Record],
        fetched_at: DateTime<Utc>,
        window: &WindowId,
        keep: &Keep<'_>,
    ) -> Result<()> {
        let held: Vec<bool> = records.iter().map(|record| keep.keeps(record)).collect();
        let kept = self.promote_rebuild(records, &held)?;
        self.put_decided(
            source,
            records,
            fetched_at,
            Some((window, keep)),
            &held,
            &kept,
        )?;
        Ok(())
    }

    /// Returns a record's canonical pointer scheme, refusing empty schemes and locators.
    fn record_scheme(record: &Record) -> Result<&str> {
        record
            .pointer
            .split_once(':')
            .filter(|(scheme, locator)| !scheme.is_empty() && !locator.is_empty())
            .map(|(scheme, _)| scheme)
            .ok_or_else(|| anyhow!("record pointer {} is not canonical", record.pointer))
    }

    /// The pointers of `records` that `held` holds whole and that the index notes now.
    fn noted_and_held(&self, records: &[Record], held: &[bool]) -> Result<BTreeSet<String>> {
        let mut pointers = BTreeSet::new();
        for (record, is_held) in records.iter().zip(held) {
            if *is_held && Self::is_noted(&self.conn, &record.pointer)? {
                pointers.insert(record.pointer.clone());
            }
        }
        Ok(pointers)
    }

    /// Stores a window under its retention policy. Existing noted versions are read back before
    /// a message is held whole. A context copy is not a delivery: the version it holds takes the
    /// newest window that delivered any version of the message as new, or none when no window
    /// did. The count is the versions added.
    fn put(
        &self,
        source: &str,
        records: &[Record],
        fetched_at: DateTime<Utc>,
        from: Option<(&WindowId, &Keep<'_>)>,
    ) -> Result<usize> {
        let held: Vec<bool> = records
            .iter()
            .map(|record| from.is_none_or(|(_, keep)| keep.keeps(record)))
            .collect();
        let kept = self.promote_noted(records, &held)?;
        #[cfg(test)]
        dropped::write_race_probe::run()?;
        self.put_decided(source, records, fetched_at, from, &held, &kept)
    }

    /// Reads the noted bodies once per window before taking the write lock, then holds the
    /// messages whole in batches. The selected bodies of this window's re-sighted messages
    /// stay in memory until their batches commit.
    fn promote_noted(&self, records: &[Record], held: &[bool]) -> Result<BTreeSet<String>> {
        let noted = self.noted_and_held(records, held)?;
        let mut bodies = dropped::Bodies::of(&self.conn, &self.windows, &noted)?;
        let pointers: Vec<&String> = noted.iter().collect();
        let mut kept = BTreeSet::new();
        for batch in pointers.chunks(super::cited::hold_batch()) {
            let batch: BTreeSet<String> = batch.iter().map(|pointer| (*pointer).clone()).collect();
            kept.extend(self.promote_prepared(&batch, &mut bodies)?);
        }
        Ok(kept)
    }

    /// Writes records after their retention decisions have been made, and returns the versions
    /// it added.
    ///
    /// A message the index notes is held whole with every version or not at all: when a window
    /// one of its versions is in is gone or cannot be read, every note stays, and a record of a
    /// window that holds it whole is noted too and recorded as stuck, in the same transaction,
    /// so each later load retries that message alone ([`Store::retry_stuck`]); a record a caller
    /// has in hand, such as a live resolution's, is not stored, and the next rebuild replays it
    /// from the resolved records.
    ///
    /// The messages it holds whole that the index noted before this batch are held whole before
    /// it takes the write lock ([`Store::promote_noted`]), and `kept` names the ones that left
    /// noted. The only bodies it reads under the lock are those of the notes this batch itself
    /// makes for a message a later record of the batch holds whole, which are the batch's own
    /// records.
    #[allow(
        clippy::too_many_lines,
        reason = "one write transaction; splitting it would hide which statements it holds the \
                  lock for"
    )]
    fn put_decided(
        &self,
        source: &str,
        records: &[Record],
        fetched_at: DateTime<Utc>,
        from: Option<(&WindowId, &Keep<'_>)>,
        held: &[bool],
        kept: &BTreeSet<String>,
    ) -> Result<usize> {
        let window = from.map(|(window, _)| window.as_str());
        let mut bodies = dropped::Bodies::default();
        let noted_first = noted_then_held(records, held);
        let transaction = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
            .context("starting record store transaction")?;
        let fetched = fetched_at.to_rfc3339();
        let noting = from.map(|(window, keep)| (window, RuleName::of(keep.rule_fingerprint())));
        let inserted = {
            let mut insert = transaction
                .prepare(
                    "INSERT OR IGNORE INTO record(
                         pointer, version, scheme, source, stream, thread, thread_key, ts,
                         fetched_at, last_seen, window, json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9, ?10, ?11)",
                )
                .context("preparing record insertion")?;
            let mut touch = transaction
                .prepare(
                    "UPDATE record SET last_seen = ?3, window = COALESCE(?4, window)
                     WHERE pointer = ?1 AND version = ?2 AND last_seen < ?3",
                )
                .context("preparing record refresh")?;
            let mut delivering = transaction
                .prepare("SELECT MAX(window) FROM record WHERE pointer = ?1")
                .context("preparing the delivering window lookup")?;
            let mut inserted = 0;
            for (place, (record, held)) in records.iter().zip(held).enumerate() {
                let scheme = Self::record_scheme(record)?;
                let version = version(record)?;
                let noted = if *held {
                    // Another load can promote the message before this transaction takes the
                    // lock. Do not recreate a note for a message now held whole.
                    (kept.contains(&record.pointer)
                        && Self::is_noted(&transaction, &record.pointer)?)
                        || self.stays_noted(&transaction, &record.pointer, &mut bodies)?
                } else {
                    !Self::holds_whole(&transaction, &record.pointer)?
                };
                if noted {
                    let Some((window, rule)) = &noting else {
                        // A record in hand has no window to note it by.
                        continue;
                    };
                    if *held {
                        dropped::note_stuck(&transaction, &record.pointer, window.as_str())?;
                    }
                    let added = Self::note(
                        &transaction,
                        record,
                        &version,
                        dropped::NoteDelivery {
                            source,
                            fetched_at: &fetched,
                            window,
                            rule,
                        },
                    )?;
                    if added != 0 && noted_first.contains(record.pointer.as_str()) {
                        bodies.noted_here(record, version, source, place);
                    }
                    inserted += added;
                    continue;
                }
                let json = serde_json::to_string(record)
                    .with_context(|| format!("serializing record {}", record.pointer))?;
                // A window that holds a message only as context did not deliver it: the version
                // takes the newest window that delivered any version of the message, or none when
                // no window did, whether this stores the version or refreshes it.
                let delivered_in: Option<String> = if record.context {
                    delivering
                        .query_row(params![record.pointer], |row| row.get(0))
                        .with_context(|| {
                            format!("reading the window that delivered {}", record.pointer)
                        })?
                } else {
                    window.map(str::to_owned)
                };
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
                        fetched,
                        delivered_in,
                        json,
                    ])
                    .with_context(|| format!("storing record {}", record.pointer))?;
                if added == 0 {
                    touch
                        .execute(params![record.pointer, version, fetched, delivered_in])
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

    /// Brings every noted version of `pointer`, which a record about to be held whole names, into
    /// the record table on `conn`, and says whether the message stays noted instead, because one
    /// of its versions is in no window or in one that cannot be read; that is said on standard
    /// error ([`dropped::read_back`]). A caller holds whole before the lock each message the
    /// index noted before its batch, so what this reads back is a note the same batch made.
    fn stays_noted(
        &self,
        conn: &Connection,
        pointer: &str,
        bodies: &mut dropped::Bodies,
    ) -> Result<bool> {
        if !Self::is_noted(conn, pointer)? {
            return Ok(false);
        }
        let kept = dropped::read_back(
            conn,
            &self.windows,
            &BTreeSet::from([pointer.to_owned()]),
            bodies,
        )?;
        let Some(why) = kept.get(pointer) else {
            return Ok(false);
        };
        self.say_kept_noted(pointer, why);
        Ok(true)
    }

    /// Says on standard error that `pointer` stays noted without its body, and why, unless this
    /// load said so already: a message a window meets again is met by the stuck retry too, and a
    /// reader needs the line once ([`dropped::kept_noted`]).
    pub(super) fn say_kept_noted(&self, pointer: &str, why: &str) {
        let first = self
            .said
            .lock()
            .map_or(true, |mut said| said.insert(pointer.to_owned()));
        if first {
            dropped::kept_noted(pointer, why);
        }
    }

    /// Reads into the store every completed window it has not read yet, oldest first, holding
    /// whole what `keep` keeps. A window that cannot be read is said on standard error and left
    /// unread, so the next load reads it again, and the other windows are read now. A window
    /// with a message it could not hold whole is read, and that message recorded as stuck
    /// ([`Store::put_decided`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the windows directory cannot be listed or SQLite cannot write.
    pub(super) fn read_share(&self, data: &DataDir, keep: &Keep<'_>) -> Result<()> {
        for window in self.unread(data)? {
            let (fetched_at, by_source) = match window.records_by_source() {
                Ok(read) => read,
                Err(error) => {
                    left_unread(&window.id, &error);
                    continue;
                }
            };
            for (source, records) in &by_source {
                self.put(source, records, fetched_at, Some((&window.id, keep)))?;
            }
            self.mark_indexed(&window.id)?;
        }
        Ok(())
    }

    /// The completed windows whose identifiers have not been recorded, oldest first.
    pub(super) fn unread(&self, data: &DataDir) -> Result<Vec<Window>> {
        let mut statement = self
            .conn
            .prepare("SELECT window FROM indexed")
            .context("preparing the indexed windows lookup")?;
        let indexed = statement
            .query_map([], |row| row.get(0))
            .context("reading the indexed windows")?
            .collect::<rusqlite::Result<BTreeSet<String>>>()
            .context("collecting the indexed windows")?;
        windows::unindexed(&data.windows(), &indexed)
    }

    /// Notes `window` as read. Two readers can note the same window without losing either
    /// reader's progress or skipping another window.
    pub(super) fn mark_indexed(&self, window: &WindowId) -> Result<()> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO indexed(window) VALUES (?1)",
                params![window.as_str()],
            )
            .with_context(|| format!("noting window {window} as indexed"))?;
        Ok(())
    }
}

/// Says on standard error that the window `id` cannot be read and is left unread, so the next
/// load reads it again; the rest of the share is read now.
pub(super) fn left_unread(id: &WindowId, error: &anyhow::Error) {
    eprintln!("ctx: window {id} is left unread, for the next load to read: {error:#}");
}

/// The pointers of `records` that a record the batch does not hold whole names before a later
/// record of the batch holds the message whole, by `held`: the notes the batch makes for them are
/// read back within the same batch.
fn noted_then_held<'r>(records: &'r [Record], held: &[bool]) -> BTreeSet<&'r str> {
    let mut held_later = BTreeSet::new();
    let mut noted_first = BTreeSet::new();
    for (record, is_held) in records.iter().zip(held).rev() {
        if *is_held {
            held_later.insert(record.pointer.as_str());
        } else if held_later.contains(record.pointer.as_str()) {
            noted_first.insert(record.pointer.as_str());
        }
    }
    noted_first
}
