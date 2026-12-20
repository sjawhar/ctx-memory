//! What the notes module's tests observe of its reads: a pause between two queries of one read,
//! the bodies held at once, and the bodies a promotion looks at.

/// A test can pause a public read between its held-row and noted-row queries.
pub(in crate::store) mod race_probe {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce() -> anyhow::Result<()>>;

    thread_local! {
        static BEFORE_NOTED: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(in crate::store) fn install(hook: Hook) {
        BEFORE_NOTED.with(|slot| *slot.borrow_mut() = Some(hook));
    }

    pub(in crate::store) fn run() -> anyhow::Result<()> {
        let hook = BEFORE_NOTED.with(|slot| slot.borrow_mut().take());
        hook.map_or(Ok(()), |run| run())
    }
}

/// Pauses a load after it decides which promotions stayed noted and before its window write.
pub(in crate::store) mod write_race_probe {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce() -> anyhow::Result<()>>;
    thread_local! {
        static BEFORE_WRITE: RefCell<Option<Hook>> = const { RefCell::new(None) };
    }

    pub(in crate::store) fn install(hook: Hook) {
        BEFORE_WRITE.with(|slot| *slot.borrow_mut() = Some(hook));
    }

    pub(in crate::store) fn run() -> anyhow::Result<()> {
        let hook = BEFORE_WRITE.with(|slot| slot.borrow_mut().take());
        hook.map_or(Ok(()), |run| run())
    }
}

/// Counts the noted bodies held at once, read from windows or kept from a batch, over every read
/// since the last reset: the largest number alive together, as a body counts from when it is read
/// until the row made from it is dropped.
pub(in crate::store) mod memory_probe {
    use std::cell::Cell;

    thread_local! {
        static ALIVE: Cell<usize> = const { Cell::new(0) };
        static PEAK: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::store) fn reset() {
        PEAK.with(|peak| peak.set(ALIVE.with(Cell::get)));
    }

    pub(in crate::store) fn peak() -> usize {
        PEAK.with(Cell::get)
    }

    /// One body alive, from its creation until it is dropped.
    pub(in crate::store) struct Alive(());

    impl Alive {
        pub(in crate::store) fn new() -> Self {
            let alive = ALIVE.with(|alive| {
                alive.set(alive.get() + 1);
                alive.get()
            });
            PEAK.with(|peak| peak.set(peak.get().max(alive)));
            Self(())
        }
    }

    impl Drop for Alive {
        fn drop(&mut self) {
            ALIVE.with(|alive| alive.set(alive.get().saturating_sub(1)));
        }
    }
}

/// Counts the bodies a promotion looks at among those read before the write lock, over every
/// promotion since the last reset: promoting n messages must look at O(n) of them.
pub(in crate::store) mod scan_probe {
    use std::cell::Cell;

    thread_local! {
        static SCANNED: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::store) fn reset() {
        SCANNED.with(|scanned| scanned.set(0));
    }

    pub(in crate::store) fn scanned() -> usize {
        SCANNED.with(Cell::get)
    }

    pub(in crate::store) fn observe(count: usize) {
        SCANNED.with(|scanned| scanned.set(scanned.get() + count));
    }
}

/// Makes the read-back of a noted message fail at a chosen insert, so a test sees that a
/// promotion that stops part way, as a kill does, leaves nothing of itself.
pub(in crate::store) mod insert_probe {
    use std::cell::Cell;

    thread_local! {
        static FAIL_AT: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Makes the `nth` insert from now fail, counting from 1; `None` makes none fail.
    pub(in crate::store) fn fail_at(nth: Option<usize>) {
        FAIL_AT.with(|at| at.set(nth));
    }

    pub(in crate::store) fn count() -> anyhow::Result<()> {
        FAIL_AT.with(|at| match at.get() {
            Some(1) => {
                at.set(None);
                anyhow::bail!("the insert probe stopped this read-back")
            }
            Some(n) => {
                at.set(Some(n - 1));
                Ok(())
            }
            None => Ok(()),
        })
    }
}

/// Records each message noted, with the file of the index that noted it, across every thread, so
/// a test sees what a rebuild notes before any later step could hold it whole, also when the
/// rebuild runs on another thread, as a server's start build does. A test reads only the notes
/// of the indexes under its own directory, so tests running at once do not see each other's.
pub(crate) mod note_probe {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    static NOTED: Mutex<Vec<(PathBuf, String)>> = Mutex::new(Vec::new());

    /// The pointers noted by an index whose file is under `root`. SQLite reports an index's file
    /// as a full path with symbolic links resolved, so `root` is compared the same way.
    pub(crate) fn noted_under(root: &Path) -> BTreeSet<String> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        NOTED
            .lock()
            .map(|noted| {
                noted
                    .iter()
                    .filter(|(index, _)| index.starts_with(&root))
                    .map(|(_, pointer)| pointer.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub(in crate::store) fn saw(index: Option<&str>, pointer: &str) {
        if let (Some(index), Ok(mut noted)) = (index, NOTED.lock()) {
            noted.push((PathBuf::from(index), pointer.to_owned()));
        }
    }
}

/// Counts the write transactions a load takes to hold noted messages whole, so a test sees that
/// one window's promotions are split into batches rather than held in one transaction.
#[cfg(test)]
pub(in crate::store) mod batch_probe {
    use std::cell::Cell;

    thread_local! {
        static BATCHES: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::store) fn reset() {
        BATCHES.with(|batches| batches.set(0));
    }

    pub(in crate::store) fn taken() -> usize {
        BATCHES.with(Cell::get)
    }

    pub(in crate::store) fn observe() {
        BATCHES.with(|batches| batches.set(batches.get() + 1));
    }
}

/// Counts the lines a load says about messages that stay noted, so a test sees that each is
/// said once however many steps of the load meet the message.
#[cfg(test)]
pub(in crate::store) mod say_probe {
    use std::cell::Cell;

    thread_local! {
        static SAID: Cell<usize> = const { Cell::new(0) };
    }

    pub(in crate::store) fn reset() {
        SAID.with(|said| said.set(0));
    }

    pub(in crate::store) fn said() -> usize {
        SAID.with(Cell::get)
    }

    pub(in crate::store) fn observe() {
        SAID.with(|said| said.set(said.get() + 1));
    }
}
