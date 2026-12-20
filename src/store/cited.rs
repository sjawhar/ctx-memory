//! What a load holds whole after it reads new windows in: the messages the tree cites that the
//! index notes, as a record written after the index was built can cite one, and the messages a
//! window should have held whole but could not, recorded in `stuck`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use anyhow::{Context as _, Result};
use rusqlite::{params, Transaction, TransactionBehavior};

use super::dropped::{read_back, Bodies};
use super::keep::Citations;
use super::{Keep, Store};
use crate::context::Context;
use crate::pointer::Schemes;

/// How many messages a load holds whole in one write transaction ([`Store::hold_cited`],
/// [`Store::retry_stuck`], and a window's promotions). For the cited and the stuck messages,
/// each batch's bodies are read before its transaction, each window that holds any of them once.
/// A window's promotions read the bodies of every message the window sights again once, before
/// the first batch, so the whole window's bodies are in memory until its batches have taken
/// them. Each transaction costs a sync of the index, which takes tens of milliseconds on a busy
/// disk, so a batch this size keeps the syncs few. One full batch held the lock for 0.62 to
/// 1.49 s in the measurement of the pull request that set this size, far inside the five
/// seconds another writer waits ([`super::BUSY_TIMEOUT`]); no test times it.
const HOLD_BATCH: usize = 8192;

#[cfg(test)]
thread_local! {
    /// A batch size for the loads a test runs on its own thread, in place of [`HOLD_BATCH`], so
    /// a test can see several batches without writing thousands of messages.
    pub(in crate::store) static HOLD_BATCH_IN_TEST: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

/// The batch size of a load's promotions: [`HOLD_BATCH`], or a test's own.
pub(super) fn hold_batch() -> usize {
    #[cfg(test)]
    if let Some(batch) = HOLD_BATCH_IN_TEST.with(std::cell::Cell::get) {
        return batch;
    }
    HOLD_BATCH
}

impl Store {
    /// Holds whole every message `keep` cites that the index notes, as a rebuild under those
    /// citations would hold it: a record written after the index was built can cite a message
    /// the index noted then, and a read of a cited message then reads no window. On an index
    /// that notes nothing it reads nothing, not even the tree's citations.
    ///
    /// It looks only at the citations that changed. The index keeps the SHA-256 digest of each
    /// record of the tree it last held the citations of (`cited_record`), so a load reads the
    /// citations of the records whose text differs from that, and of none other; it then writes
    /// those records' digests. A context whose citations this index was found to hold whole is
    /// not checked again ([`Context::citations_held`]). Citations already read as a set, as the
    /// server's start reads them, are each looked up. A lookup costs two indexed reads, and
    /// windows are read only for a cited message the index still notes, [`hold_batch`] messages
    /// at a time.
    ///
    /// A message one of whose versions is in no window, or in a window that cannot be read,
    /// stays noted: that is said on standard error, the record citing it keeps no digest, and the
    /// next load tries again. The load goes on.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read or write the index, or the windows directory
    /// cannot be read.
    pub(super) fn hold_cited(&self, keep: &Keep<'_>) -> Result<()> {
        if !self.notes_any()? {
            return Ok(());
        }
        match keep.citations() {
            Citations::Read(cited) => self.hold_whole(cited).map(drop),
            Citations::Tree { context, schemes } => self.hold_cited_by(context, schemes),
        }
    }

    /// [`Store::hold_cited`] for the citations of `context`'s records that changed since this
    /// index last held them whole.
    fn hold_cited_by(&self, context: &Context, schemes: &Schemes) -> Result<()> {
        let file = self.conn.path().map(PathBuf::from).unwrap_or_default();
        if context.citations_held(&file) {
            return Ok(());
        }
        let held: BTreeMap<String, Vec<u8>> = self
            .conn
            .prepare_cached("SELECT path, digest FROM cited_record")
            .context("preparing the read of the records whose citations are held")?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .context("reading the records whose citations are held")?
            .collect::<rusqlite::Result<_>>()
            .context("collecting the records whose citations are held")?;
        let records: Vec<(usize, String, &[u8; 32])> = context
            .tree
            .docs
            .iter()
            .zip(context.record_digests())
            .enumerate()
            .map(|(place, (document, digest))| {
                (place, document.rel.to_string_lossy().into_owned(), digest)
            })
            .collect();
        let changed: Vec<&(usize, String, &[u8; 32])> = records
            .iter()
            .filter(|(_, path, digest)| held.get(path).map(Vec::as_slice) != Some(&digest[..]))
            .collect();
        let mut cited = BTreeSet::new();
        for (place, _, _) in &changed {
            cited.extend(context.cited_by_record(*place, schemes).iter().cloned());
        }
        let kept = self.hold_whole(&cited)?;
        let ready: Vec<&(usize, String, &[u8; 32])> = changed
            .into_iter()
            .filter(|(place, _, _)| context.cited_by_record(*place, schemes).is_disjoint(&kept))
            .collect();
        let present: BTreeSet<&str> = records.iter().map(|(_, path, _)| path.as_str()).collect();
        let removed: Vec<&String> = held
            .keys()
            .filter(|path| !present.contains(path.as_str()))
            .collect();
        if !ready.is_empty() || !removed.is_empty() {
            let transaction =
                Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
                    .context("starting to note the records whose citations are held")?;
            {
                let mut note = transaction
                    .prepare_cached(
                        "INSERT OR REPLACE INTO cited_record(path, digest) VALUES (?1, ?2)",
                    )
                    .context("preparing the note of a record whose citations are held")?;
                for (_, path, digest) in ready {
                    note.execute(params![path, &digest[..]])
                        .with_context(|| format!("noting the citations of {path}"))?;
                }
                let mut forget = transaction
                    .prepare_cached("DELETE FROM cited_record WHERE path = ?1")
                    .context("preparing the removal of a record gone from the tree")?;
                for path in removed {
                    forget
                        .execute([path])
                        .with_context(|| format!("forgetting the citations of {path}"))?;
                }
            }
            transaction
                .commit()
                .context("committing the records whose citations are held")?;
        }
        if kept.is_empty() {
            context.note_citations_held(&file);
        }
        Ok(())
    }

    /// Holds whole every message the index notes that `cited` names, by its pointer or its
    /// thread, each whole or not at all ([`read_back`]), and returns the citations that name a
    /// message it left noted, which is said on standard error.
    fn hold_whole(&self, cited: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let mut kept = BTreeSet::new();
        if cited.is_empty() {
            return Ok(kept);
        }
        let noted = self.noted_among(cited)?;
        let pointers: Vec<&String> = noted.keys().collect();
        for batch in pointers.chunks(hold_batch()) {
            let batch: BTreeSet<String> = batch.iter().map(|pointer| (*pointer).clone()).collect();
            for pointer in self.promote(&batch)? {
                if let Some(citations) = noted.get(&pointer) {
                    kept.extend(citations.iter().cloned());
                }
            }
        }
        Ok(kept)
    }

    /// Holds whole each of `pointers` the index notes, reading their bodies before it takes the
    /// write lock, each whole or not at all ([`read_back`]), and returns the ones it left noted;
    /// each is said on standard error with why, naming the window.
    pub(super) fn promote(&self, pointers: &BTreeSet<String>) -> Result<BTreeSet<String>> {
        let mut bodies = Bodies::of(&self.conn, &self.windows, pointers)?;
        self.promote_prepared(pointers, &mut bodies)
    }

    /// Holds whole one batch using bodies read before the write lock. The notes are checked
    /// again inside the transaction because another connection can promote them meanwhile.
    pub(super) fn promote_prepared(
        &self,
        pointers: &BTreeSet<String>,
        bodies: &mut Bodies,
    ) -> Result<BTreeSet<String>> {
        let mut left = BTreeMap::new();
        let ready: BTreeSet<String> = pointers
            .iter()
            .filter(|pointer| match bodies.missing_of(pointer) {
                Some(why) => {
                    left.insert((*pointer).clone(), why.to_owned());
                    false
                }
                None => true,
            })
            .cloned()
            .collect();
        if !ready.is_empty() {
            #[cfg(test)]
            super::dropped::batch_probe::observe();
            let transaction =
                Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)
                    .context("starting to hold noted messages whole")?;
            left.extend(read_back(&transaction, &self.windows, &ready, bodies)?);
            transaction
                .commit()
                .context("committing the noted messages held whole")?;
        }
        for (pointer, why) in &left {
            self.say_kept_noted(pointer, why);
        }
        Ok(left.into_keys().collect())
    }

    /// Retries each message a window should have held whole but could not (the `stuck` table):
    /// it reads only that message's noted versions, from their windows, through the selective
    /// scan, and holds it whole once every version can be read, which drops its `stuck` rows in
    /// the same transaction. The window that sighted it is not read again whole. A message still
    /// missing a version stays noted and stuck, which is said on standard error.
    ///
    /// # Errors
    ///
    /// Returns an error when SQLite cannot read or write the index, or the windows directory
    /// cannot be read.
    pub(super) fn retry_stuck(&self) -> Result<()> {
        let stuck: BTreeSet<String> = self
            .conn
            .prepare_cached("SELECT DISTINCT pointer FROM stuck")
            .context("preparing the read of stuck messages")?
            .query_map([], |row| row.get(0))
            .context("reading the stuck messages")?
            .collect::<rusqlite::Result<_>>()
            .context("collecting the stuck messages")?;
        let pointers: Vec<&String> = stuck.iter().collect();
        for batch in pointers.chunks(hold_batch()) {
            let batch: BTreeSet<String> = batch.iter().map(|pointer| (*pointer).clone()).collect();
            self.promote(&batch)?;
        }
        Ok(())
    }

    /// Whether the index notes any message without its body.
    fn notes_any(&self) -> Result<bool> {
        self.conn
            .prepare_cached("SELECT EXISTS(SELECT 1 FROM dropped)")
            .context("preparing the lookup of any note")?
            .query_row([], |row| row.get(0))
            .context("reading whether the index notes any message")
    }

    /// The messages among `cited` the index notes, each with the citations that name it: a
    /// pointer in `cited` the index notes, and a message the index notes whose thread is in it,
    /// read in one transaction.
    fn noted_among(&self, cited: &BTreeSet<String>) -> Result<BTreeMap<String, BTreeSet<String>>> {
        self.reading(|| {
            let mut by_pointer = self
                .conn
                .prepare_cached("SELECT EXISTS(SELECT 1 FROM dropped WHERE pointer = ?1)")
                .context("preparing the noted lookup")?;
            let mut by_thread = self
                .conn
                .prepare_cached("SELECT DISTINCT pointer FROM dropped WHERE thread = ?1")
                .context("preparing the noted thread lookup")?;
            let mut noted = BTreeMap::<String, BTreeSet<String>>::new();
            for citation in cited {
                if by_pointer
                    .query_row([citation], |row| row.get::<_, bool>(0))
                    .with_context(|| format!("reading whether {citation} is noted"))?
                {
                    noted
                        .entry(citation.clone())
                        .or_default()
                        .insert(citation.clone());
                }
                for pointer in by_thread
                    .query_map([citation], |row| row.get::<_, String>(0))
                    .with_context(|| format!("reading the noted messages of thread {citation}"))?
                {
                    noted.entry(pointer?).or_default().insert(citation.clone());
                }
            }
            Ok(noted)
        })
    }
}
