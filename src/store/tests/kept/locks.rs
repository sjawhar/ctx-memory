use super::*;

/// A reader's snapshot keeps seeing the note when another connection promotes it mid-read.
#[test]
fn ledger_reads_keep_one_snapshot_during_promotion() -> Result<()> {
    let root = scratch("kept-ledger-snapshot")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let store = built(&root, "ruled", &kept(&[])?)?;
    assert!(tables(&store)?.1.contains(&BOT.to_owned()));
    store.reading(|| {
        assert_eq!(
            store.stored(BOT)?.context("missing note")?.record.text,
            "lint passed on every target"
        );
        let writer_data = root.join("data");
        let writer_state = root.join("ruled");
        std::thread::spawn(move || -> Result<()> {
            let data = DataDir::new(writer_data);
            let state = StateDir::new(writer_state);
            let writer = Store::open(&state.store(), &data, &state.resolved())?;
            writer.put_all(
                "slack",
                &[comment(BOT, "new author", "new version")],
                at(14),
            )?;
            Ok(())
        })
        .join()
        .map_err(|_| anyhow::anyhow!("writer panicked"))??;
        assert_eq!(
            store.stored(BOT)?.context("missing note")?.record.text,
            "lint passed on every target"
        );
        assert_eq!(
            store
                .authorship(BOT)?
                .context("missing author")?
                .author
                .as_deref(),
            Some("ci[bot]")
        );
        assert_eq!(
            store.thread_held(ITEM)?.dropped,
            1,
            "the thread read lost the note it began with"
        );
        assert!(store
            .delivered_between(&["slack".to_owned()], at(12), at(12))?
            .iter()
            .any(|s| s.record.pointer == BOT && s.record.text == "lint passed on every target"));
        Ok(())
    })?;
    assert_eq!(
        store
            .stored(BOT)?
            .context("missing promoted record")?
            .record
            .text,
        "new version"
    );
    drop(store);
    remove_scratch(&root)
}

/// Ledger reads must not wait for an unrelated writer or silently promote noted messages. The
/// writer holds the lock until the test lets it go ([`hold_write_lock_until_released`]), so the
/// reads must answer while it still holds the lock, however slowly a loaded machine runs them.
/// They run with [`READ_BUSY_TIMEOUT`], so a read that waited for the write lock would wait the
/// writer out.
#[test]
fn ledger_reads_of_notes_do_not_take_the_write_lock() -> Result<()> {
    let root = scratch("kept-ledger-lock")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let store = built(&root, "ruled", &kept(&[])?)?;
    let before = tables(&store)?;
    assert!(
        before.1.contains(&BOT.to_owned()),
        "control: the bot's comment is noted: {before:?}"
    );
    store.conn.busy_timeout(READ_BUSY_TIMEOUT)?;
    let (holder, release) =
        hold_write_lock_until_released(&StateDir::new(root.join("ruled")).store())?;
    let stored = store.stored(BOT);
    let author = store.authorship(BOT);
    let thread = whole_thread(&store, ITEM);
    let delivered = store.delivered_between(&["slack".to_owned()], at(12), at(12));
    let _ = release.send(());
    let held_through_reads = holder
        .join()
        .map_err(|_| anyhow::anyhow!("holder panicked"))??;
    assert!(stored?.is_some() && author?.is_some());
    assert!(thread?.iter().any(|s| s.record.pointer == BOT));
    assert!(delivered?.iter().any(|s| s.record.pointer == BOT));
    assert!(
        held_through_reads,
        "the reads answered only once the writer let go"
    );
    assert_eq!(tables(&store)?, before);
    drop(store);
    remove_scratch(&root)
}

/// Takes the write lock of the index at `path` from another connection, holds it until `hold`
/// returns, and commits a write, which a transaction that read before the commit could not write
/// past. The holder answers what `hold` returned.
fn hold_write_lock<T: Send + 'static>(
    path: &Path,
    hold: impl FnOnce() -> T + Send + 'static,
) -> Result<std::thread::JoinHandle<Result<T>>> {
    let (taken, wait) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    let holder = std::thread::spawn(move || -> Result<T> {
        let conn = rusqlite::Connection::open(&path)?;
        conn.execute_batch("BEGIN IMMEDIATE")?;
        taken
            .send(())
            .context("telling the test the lock is held")?;
        let answer = hold();
        conn.execute_batch(
            "INSERT OR REPLACE INTO source_metadata(source, verbatim) VALUES ('held', 0); COMMIT",
        )?;
        Ok(answer)
    });
    wait.recv().context("the holder took no lock")?;
    Ok(holder)
}

/// [`hold_write_lock`], holding the lock until the test sends on the returned sender, or for
/// [`HOLD_CAP`], whichever comes first. The holder answers whether the test let it go (`true`)
/// or the cap ran out with the lock still held (`false`): a step that ends while the holder
/// answers `true` ended while the writer held the lock, whatever a loaded machine did to time.
fn hold_write_lock_until_released(
    path: &Path,
) -> Result<(
    std::thread::JoinHandle<Result<bool>>,
    std::sync::mpsc::Sender<()>,
)> {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = hold_write_lock(path, move || released.recv_timeout(HOLD_CAP).is_ok())?;
    Ok((holder, release))
}

/// The longest [`hold_write_lock_until_released`] holds the lock: far past the store's five
/// seconds, so a store that waited for the writer instead of giving up is told apart.
const HOLD_CAP: std::time::Duration = std::time::Duration::from_secs(60);

/// The busy timeout the read tests give the connection that reads, past [`HOLD_CAP`]: a read
/// that waited for the write lock, even one that ignored the busy error after the store's own
/// 5,000 ms, would wait until the holder's cap ran out, and the holder would then say so.
const READ_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// The store `label` under `root`, holding the share's windows, with one more window it has not
/// read yet, so loading it again writes.
fn with_unread_window(root: &Path, label: &str) -> Result<Store> {
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let store = built(root, label, &kept(&[])?)?;
    window(
        &data,
        "20261025T130000Z-0000",
        at(13),
        &[comment(
            "github:example-org/tasks#7/comment/15",
            "ada",
            "one more",
        )],
    )?;
    Ok(store)
}

/// A load that reads a new window in waits for a writer that holds the index's write lock
/// rather than fail at once, and goes on once the writer lets go.
#[test]
fn a_load_waits_for_another_writer_that_lets_go() -> Result<()> {
    let root = scratch("kept-locked-briefly")?;
    let store = with_unread_window(&root, "ruled")?;
    let data = DataDir::new(root.join("data"));
    let held_for = std::time::Duration::from_secs(1);

    let holder = hold_write_lock(&root.join("ruled").join("store.sqlite3"), move || {
        std::thread::sleep(held_for);
    })?;
    let started = std::time::Instant::now();
    let loaded = store.read_share(&data, &kept(&[])?);
    let waited = started.elapsed();
    let held = holder
        .join()
        .map_err(|_| anyhow::anyhow!("the holder panicked"))?;
    let whole = tables(&store)?.0;
    drop(store);
    remove_scratch(&root)?;

    held?;
    assert!(loaded.is_ok(), "{loaded:?}");
    assert!(
        waited >= std::time::Duration::from_millis(900),
        "control: the load did not wait for the writer, {waited:?}"
    );
    assert!(
        whole.contains(&"github:example-org/tasks#7/comment/15".to_owned()),
        "the load did not read the new window in: {whole:?}"
    );
    Ok(())
}

/// A load waits for another writer for the store's busy timeout and then fails, rather than wait
/// for as long as the writer holds the lock: in the server, a command that loads the index holds
/// the tree lock while it waits, and every request behind it would wait too. A read of a noted
/// message takes no write lock, and answers while the writer holds it.
///
/// The writer holds the lock until the test lets it go ([`hold_write_lock_until_released`]), so
/// the test has no tight upper bound on wall time: the load must fail as locked while the writer
/// still holds the lock, after at least 4.5 s, a lower bound that a loaded machine only exceeds,
/// on a connection whose busy timeout is the store's 5,000 ms; and the read must answer while
/// the writer still holds it. The only upper bound is the holder's [`HOLD_CAP`] of 60 s, so a
/// load that waited through two busy timeouts and then failed would pass; none does today, since
/// `read_share` returns the first busy error it meets. The read runs with
/// [`READ_BUSY_TIMEOUT`], so a read that waited for the write lock would wait the writer out.
#[test]
fn a_load_gives_up_on_a_long_writer_after_its_busy_timeout_and_a_read_does_not_wait() -> Result<()>
{
    let root = scratch("kept-locked")?;
    let store = with_unread_window(&root, "ruled")?;
    let data = DataDir::new(root.join("data"));
    let path = root.join("ruled").join("store.sqlite3");

    let (holder, release) = hold_write_lock_until_released(&path)?;
    let started = std::time::Instant::now();
    let loaded = store.read_share(&data, &kept(&[])?);
    let load_waited = started.elapsed();
    let _ = release.send(());
    let held_through_load = holder
        .join()
        .map_err(|_| anyhow::anyhow!("the holder panicked"))?;
    let busy_timeout: i64 = store
        .conn
        .query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;

    let noted = tables(&store)?.1;
    store.conn.busy_timeout(READ_BUSY_TIMEOUT)?;
    let (holder, release) = hold_write_lock_until_released(&path)?;
    let read = store
        .get(&pointer(BOT)?)
        .map(|found| found.map(|found| found.text));
    let _ = release.send(());
    let held_through_read = holder
        .join()
        .map_err(|_| anyhow::anyhow!("the holder panicked"))?;
    drop(store);
    remove_scratch(&root)?;

    let refused = loaded.err().map(|error| format!("{error:#}"));
    assert!(
        refused
            .as_deref()
            .is_some_and(|error| error.contains("database is locked")),
        "the load did not give up on the writer: {refused:?} after {load_waited:?}"
    );
    assert!(
        held_through_load?,
        "the load ended only once the writer let go, after {load_waited:?}"
    );
    assert!(
        load_waited >= std::time::Duration::from_millis(4_500),
        "the load gave up after {load_waited:?}, before about five seconds"
    );
    assert_eq!(
        busy_timeout,
        i64::try_from(crate::store::BUSY_TIMEOUT.as_millis())?,
        "the store's connection waits {busy_timeout} ms for another writer"
    );
    assert_eq!(
        crate::store::BUSY_TIMEOUT,
        std::time::Duration::from_secs(5)
    );
    assert!(
        noted.contains(&BOT.to_owned()),
        "control: the bot's comment is noted before the read, {noted:?}"
    );
    assert_eq!(read?.as_deref(), Some("lint passed on every target"));
    assert!(
        held_through_read?,
        "the read answered only once the writer let go"
    );
    Ok(())
}

/// Two connections that open the index and read one noted message while a writer holds the
/// index's write lock both answer before the writer lets go: neither opening nor reading takes
/// the write lock, and neither writes the message into the index. The writer holds the lock until
/// the test lets it go ([`hold_write_lock_until_released`]), after both readers have answered.
/// Each reader reads with [`READ_BUSY_TIMEOUT`], so a read that waited for the write lock would
/// wait the writer out. Opening runs with the store's own 5,000 ms, which `Store::open` sets, so
/// an open that waited for the write lock is caught only if it fails or outlasts the writer.
#[test]
fn two_connections_open_and_read_a_noted_message_while_a_writer_holds_the_lock() -> Result<()> {
    let root = scratch("kept-two-readers")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let state = StateDir::new(root.join("ruled"));
    let (holder, release) = hold_write_lock_until_released(&state.store())?;
    let readers = (0..2)
        .map(|_| {
            let (data, state) = (
                DataDir::new(root.join("data")),
                StateDir::new(root.join("ruled")),
            );
            std::thread::spawn(move || -> Result<Option<String>> {
                let store = Store::open(&state.store(), &data, &state.resolved())?;
                store.conn.busy_timeout(READ_BUSY_TIMEOUT)?;
                Ok(store.get(&pointer(BOT)?)?.map(|found| found.text))
            })
        })
        .collect::<Vec<_>>();
    let answers = readers
        .into_iter()
        .map(|reader| {
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("a reader panicked"))?
        })
        .collect::<Result<Vec<_>>>();
    let _ = release.send(());
    let held_through_reads = holder
        .join()
        .map_err(|_| anyhow::anyhow!("the holder panicked"))?;
    let store = Store::open(&state.store(), &data, &state.resolved())?;
    let (whole, noted) = tables(&store)?;
    drop(store);
    remove_scratch(&root)?;

    let text = Some("lint passed on every target".to_owned());
    assert_eq!(answers?, vec![text.clone(), text]);
    assert!(
        held_through_reads?,
        "the readers answered only once the writer let go"
    );
    assert_eq!(whole, owned(&[PERSON]));
    assert_eq!(noted, owned(&[BOT, COMMIT]));
    Ok(())
}

/// Promotes the noted message after the read's held-row query but before its noted-row query.
/// Without the public read's own snapshot the message disappears between those two queries.
fn snapshot_during_promotion(label: &str, read: impl FnOnce(&Store) -> Result<()>) -> Result<()> {
    let root = scratch(label)?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let store = built(&root, "ruled", &kept(&[])?)?;
    assert!(
        tables(&store)?.1.contains(&BOT.to_owned()),
        "control: bot is noted"
    );
    let writer_data = root.join("data");
    let writer_state = root.join("ruled");
    crate::store::dropped::race_probe::install(Box::new(move || {
        std::thread::spawn(move || -> Result<()> {
            let data = DataDir::new(writer_data);
            let state = StateDir::new(writer_state);
            let writer = Store::open(&state.store(), &data, &state.resolved())?;
            writer.put_all(
                "slack",
                &[comment(BOT, "new author", "new version")],
                at(14),
            )?;
            Ok(())
        })
        .join()
        .map_err(|_| anyhow::anyhow!("writer panicked"))?
    }));
    let result = read(&store);
    let promoted = store.stored(BOT)?.map(|found| found.record.text);
    drop(store);
    remove_scratch(&root)?;
    assert_eq!(
        promoted.as_deref(),
        Some("new version"),
        "control: promotion committed"
    );
    result
}

#[test]
fn stored_uses_its_own_snapshot_during_promotion() -> Result<()> {
    snapshot_during_promotion("stored-snapshot", |store| {
        let message = store.stored(BOT)?.context("snapshot lost bot")?;
        assert_eq!(message.record.text, "lint passed on every target");
        Ok(())
    })
}

#[test]
fn thread_held_uses_its_own_snapshot_during_promotion() -> Result<()> {
    snapshot_during_promotion("thread-stored-snapshot", |store| {
        let thread = store.thread_held(ITEM)?;
        assert_eq!(thread.dropped, 1, "snapshot lost bot: {thread:?}");
        Ok(())
    })
}

#[test]
fn authorship_uses_its_own_snapshot_during_promotion() -> Result<()> {
    snapshot_during_promotion("authorship-snapshot", |store| {
        let author = store.authorship(BOT)?.context("snapshot lost author")?;
        assert_eq!(author.author.as_deref(), Some("ci[bot]"));
        Ok(())
    })
}

#[test]
fn delivered_between_uses_its_own_snapshot_during_promotion() -> Result<()> {
    snapshot_during_promotion("delivered-snapshot", |store| {
        let messages = store.delivered_between(&["slack".to_owned()], at(12), at(12))?;
        assert!(
            messages.iter().any(|message| message.record.pointer == BOT
                && message.record.text == "lint passed on every target"),
            "snapshot lost bot: {messages:?}"
        );
        Ok(())
    })
}
