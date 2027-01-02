//! The items whose facts a read left unread, which the source marks so that a later read reads
//! them though the stream's cursor moved past the delivery that named them, and when a mark goes
//! away: only once the records of the read that finished the item are known to be stored.
//!
//! A fetch stores its window, and moves its cursors, after the source has ended. So a read that
//! finishes a marked item cannot know that its records will be stored. It keeps the mark, with
//! the cursor its stream proposed, and the item's watch entry. The next run is handed the cursor
//! of the last window the fetch stored: when that is the proposed one, the window was stored and
//! the mark goes without a read; when it is another, the item is read again. The calendar source
//! keeps the events it recorded the same way (`emitted.json`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::watch::Watch;

/// One stream's marked items, as the source's state keeps them between runs
/// ([`super::cursor_state::State::unread_items`]). An earlier build ignores them.
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub(super) struct Marks {
    /// Each item whose facts a read left unread: the stream's next read reads it.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unread: BTreeSet<u64>,
    /// The marked items the last run that read the stream read in full.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<ReadInFull>,
}

/// Marked items a run read in full, whose records went out with the stream's end at `cursor`.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct ReadInFull {
    cursor: String,
    items: BTreeSet<u64>,
    /// The items among them that the read found no longer watched. The watch list keeps them
    /// until the run that knows the read's window was stored, which forgets them.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    unwatched: BTreeSet<u64>,
}

impl Marks {
    fn is_empty(&self) -> bool {
        self.unread.is_empty() && self.read.is_none()
    }
}

/// One run's marks, each stream's apart ([`StreamMarks`]).
#[derive(Default)]
pub(super) struct RunMarks(BTreeMap<String, StreamMarks>);

/// One stream's marks during a run.
#[derive(Default)]
struct StreamMarks {
    /// Each item whose facts a read left unread: the stream's next read reads it.
    unread: BTreeSet<u64>,
    /// Each marked item this run's read of the stream finished, by whether the read still
    /// watches it, until the stream ends ([`RunMarks::end`]).
    reading: BTreeMap<u64, bool>,
    /// The marked items this run's read finished, once the stream ended with a moved cursor.
    read: Option<ReadInFull>,
    /// The unread items the state file holds, so that a stream whose cursor moves saves its
    /// marks first ([`RunMarks::unsaved`]).
    saved: BTreeSet<u64>,
}

impl StreamMarks {
    fn is_empty(&self) -> bool {
        self.unread.is_empty()
            && self.reading.is_empty()
            && self.read.is_none()
            && self.saved.is_empty()
    }
}

impl RunMarks {
    /// The marks the state file holds (`saved`), as a run handed `cursors` finds them. A read
    /// whose stream is handed the cursor it ended at was stored: its marks go, and the watch
    /// list forgets each item the read found no longer watched. A read whose stream is handed
    /// another cursor may never have been stored, so each item it read is unread again. Each
    /// unread item is kept on the watch list, where a served repository reads its marks: a run
    /// whose state save failed after it saved the watch list can have let the entry go.
    pub(super) fn resume(
        saved: BTreeMap<String, Marks>,
        cursors: &BTreeMap<String, String>,
        watch: &mut Watch,
    ) -> Self {
        let mut run = Self::default();
        for (stream, Marks { mut unread, read }) in saved {
            let on_disk = unread.clone();
            if let Some(read) = read {
                if cursors.get(&stream) == Some(&read.cursor) {
                    for number in read.unwatched.difference(&unread) {
                        watch.forget(&stream, *number);
                    }
                } else {
                    unread.extend(read.items);
                }
            }
            for number in &unread {
                watch.keep(&stream, *number);
            }
            let marks = StreamMarks {
                unread,
                saved: on_disk,
                ..StreamMarks::default()
            };
            if !marks.is_empty() {
                run.0.insert(stream, marks);
            }
        }
        run
    }

    /// The items of `stream` whose facts a read left unread.
    pub(super) fn unread(&self, stream: &str) -> impl Iterator<Item = u64> + '_ {
        self.0
            .get(stream)
            .into_iter()
            .flat_map(|marks| marks.unread.iter().copied())
    }

    /// Marks item `number` of `stream` as one whose facts a read left unread.
    pub(super) fn mark(&mut self, stream: &str, number: u64) {
        self.0
            .entry(stream.to_owned())
            .or_default()
            .unread
            .insert(number);
    }

    /// Takes the mark of an item GitHub no longer has away: no record of it is to be stored.
    pub(super) fn unmark(&mut self, stream: &str, number: u64) {
        if let Some(marks) = self.0.get_mut(stream) {
            marks.unread.remove(&number);
            if marks.is_empty() {
                self.0.remove(stream);
            }
        }
    }

    /// Notes that a read finished item `number` of `stream`, which it still watches or not
    /// (`watched`). A marked item keeps its mark, and its watch entry, until the stream ends
    /// ([`Self::end`]); the answer is whether it was marked.
    pub(super) fn read_in_full(&mut self, stream: &str, number: u64, watched: bool) -> bool {
        let Some(marks) = self.0.get_mut(stream) else {
            return false;
        };
        if !marks.unread.remove(&number) {
            return false;
        }
        marks.reading.insert(number, watched);
        true
    }

    /// Gives `stream` back the marks it had before a read whose records are dropped (`unread`).
    pub(super) fn restore(&mut self, stream: &str, unread: &[u64]) {
        if let Some(marks) = self.0.get_mut(stream) {
            marks.reading.clear();
        }
        for number in unread {
            self.mark(stream, *number);
        }
    }

    /// Whether `stream` has an unread item that the state file does not mark, which must be
    /// saved before the stream ends with a cursor that moves past its delivery.
    pub(super) fn unsaved(&self, stream: &str) -> bool {
        self.0
            .get(stream)
            .is_some_and(|marks| !marks.unread.is_subset(&marks.saved))
    }

    /// The marks to save now: each item a read finished whose stream has not ended counts as
    /// unread, since its records have not gone out.
    pub(super) fn to_save(&self) -> BTreeMap<String, Marks> {
        self.0
            .iter()
            .map(|(stream, marks)| {
                let mut unread = marks.unread.clone();
                unread.extend(marks.reading.keys());
                let read = marks.read.clone();
                (stream.clone(), Marks { unread, read })
            })
            .filter(|(_, marks)| !marks.is_empty())
            .collect()
    }

    /// Notes that the state file now holds `written`.
    pub(super) fn saved(&mut self, written: &BTreeMap<String, Marks>) {
        for (stream, marks) in &mut self.0 {
            marks.saved = written
                .get(stream)
                .map(|written| written.unread.clone())
                .unwrap_or_default();
        }
        self.0.retain(|_, marks| !marks.is_empty());
    }

    /// Ends `stream`'s read: each marked item it finished keeps its mark with `cursor`, the
    /// cursor the stream ended at, when that cursor moved; with none, as for a stream that
    /// failed or holds the cursor it was given, no next run can tell its window was stored, so
    /// the items are unread again.
    pub(super) fn end(&mut self, stream: &str, cursor: Option<&str>) {
        let Some(marks) = self.0.get_mut(stream) else {
            return;
        };
        let reading = std::mem::take(&mut marks.reading);
        if reading.is_empty() {
            return;
        }
        let Some(cursor) = cursor else {
            marks.unread.extend(reading.into_keys());
            return;
        };
        // A stream ends once a run, so no earlier read of it is left; one would be read again.
        if let Some(earlier) = marks.read.take() {
            marks.unread.extend(earlier.items);
        }
        marks.read = Some(ReadInFull {
            cursor: cursor.to_owned(),
            unwatched: reading
                .iter()
                .filter(|(_, watched)| !**watched)
                .map(|(number, _)| *number)
                .collect(),
            items: reading.into_keys().collect(),
        });
    }

    /// Forgets `stream`'s marks, as of a repository retired.
    pub(super) fn forget(&mut self, stream: &str) {
        self.0.remove(stream);
    }

    /// The marks the state file keeps for the next run.
    pub(super) fn finish(&self) -> BTreeMap<String, Marks> {
        self.to_save()
    }
}
