//! Tests of the record index rebuild: what its replay writes with and publishes, how it reads
//! the share ahead within its limits, and that the index it makes is the one that storing each
//! window in fetch order makes.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};

use super::tests::{at, pointer, record, remove_scratch, scratch, staging_files, window};
use super::{claim_staging, companion, publish, Keep, Store};
use crate::config::{DataDir, StateDir};
use crate::record::Record;
use crate::windows::SourcedRecord;

/// A rebuild claims a staging name no other rebuild holds. A pid is not unique across PID
/// namespaces, so two containers whose `ctx` runs as pid 1 draw the same names: here a file
/// under the first name this process would draw stands for another rebuild's live replay. The
/// claimed name must differ, and the other file must keep its bytes.
#[test]
fn a_staging_name_another_rebuild_holds_is_not_taken() -> Result<()> {
    let root = scratch("claim-staging")?;
    let state = StateDir::new(root.join("state"));
    std::fs::create_dir_all(state.root())?;
    let store = state.store();
    let others = store.with_extension(format!("rebuilding-{}-0", std::process::id()));
    std::fs::write(&others, b"another rebuild's live replay")?;

    let claimed = claim_staging(&store, &AtomicUsize::new(0))?;
    let claimed_path = claimed.path().to_path_buf();
    let others_bytes = std::fs::read(&others).ok();
    drop(claimed);
    remove_scratch(&root)?;

    assert_ne!(
        claimed_path, others,
        "the claimed name is one another rebuild holds"
    );
    assert_eq!(
        others_bytes.as_deref(),
        Some(&b"another rebuild's live replay"[..]),
        "claiming a staging name removed another rebuild's file"
    );
    Ok(())
}

/// A staging guard released after its link removed the name removes nothing when it is
/// dropped: by then another rebuild, in another PID namespace with the same pid, may have
/// claimed the freed name, and its live replay must keep its bytes.
#[test]
fn a_released_staging_guard_leaves_a_later_claim_of_its_name_alone() -> Result<()> {
    let root = scratch("release-staging")?;
    let state = StateDir::new(root.join("state"));
    let mut claimed = claim_staging(&state.store(), &AtomicUsize::new(0))?;
    let name = claimed.path().to_path_buf();
    // What a link does: the store takes the file, and the staging name is removed.
    std::fs::remove_file(&name)?;
    claimed.release();
    std::fs::write(&name, b"another rebuild's live replay")?;

    drop(claimed);
    let left = std::fs::read(&name).ok();
    remove_scratch(&root)?;

    assert_eq!(
        left.as_deref(),
        Some(&b"another rebuild's live replay"[..]),
        "a released staging guard removed a file another rebuild claimed under its name"
    );
    Ok(())
}

/// A replay written with no journal is a write-ahead-log file again before anything reads
/// it as a store: the file a link would give the store says so in its header once the
/// replay is checkpointed and closed, with nothing left beside it, and a store a copy
/// creates from it is in that mode with no later open to switch it. Control: the same
/// replay copied before it is journaled again makes a store in no write-ahead-log mode.
#[cfg(unix)]
#[test]
fn a_replay_written_with_no_journal_is_a_write_ahead_log_file_once_journaled() -> Result<()> {
    let root = scratch("journaled-replay")?;
    let sources = DataDir::new(root.clone());
    let resolved = root.join("resolved");
    let replay = |name: &str| -> Result<(PathBuf, Store)> {
        let path = root.join(name);
        let store = Store::open(&path, &sources, &resolved)?;
        store.replay_unjournaled()?;
        store.put_all(
            "slack",
            &[record("slack:C0EXAMPLE01/1", "the window text")],
            at(12),
        )?;
        Ok((path, store))
    };
    let mode = |path: &Path| -> Result<String> {
        Ok(rusqlite::Connection::open(path)?
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?)
    };

    let (linked, store) = replay("linked.sqlite3")?;
    store.replay_journaled()?;
    store.checkpoint(&linked)?;
    store.close(&linked)?;
    let linked_header = file_format_bytes(&linked)?;
    let beside = companions_beside(&linked);

    let (_, store) = replay("copied-replay.sqlite3")?;
    store.replay_journaled()?;
    let copied = root.join("copied.sqlite3");
    publish(&store.conn, &copied)?;
    drop(store);
    let copied_mode = mode(&copied)?;

    let (_, store) = replay("unjournaled-replay.sqlite3")?;
    let control = root.join("control.sqlite3");
    publish(&store.conn, &control)?;
    drop(store);
    let control_mode = mode(&control)?;
    remove_scratch(&root)?;

    assert_eq!(
        linked_header,
        Some((2, 2)),
        "the closed replay is not a write-ahead-log file"
    );
    assert_eq!(
        beside,
        [false, false, false],
        "a file was left beside the closed replay"
    );
    assert_eq!(
        copied_mode, "wal",
        "a store copied from the replay is not in write-ahead-log mode"
    );
    assert_ne!(
        control_mode, "wal",
        "control: a replay copied with no journal made a write-ahead-log store"
    );
    Ok(())
}

/// A record with a thread, an author id and a raw payload, so the replay fills every column
/// and every index the record table has.
fn message(pointer: &str, text: &str, thread: Option<&str>, author: &str) -> Record {
    Record {
        pointer: pointer.to_owned(),
        stream: "C0EXAMPLE01".to_owned(),
        ts: at(12),
        label: None,
        author: Some(author.to_owned()),
        author_id: Some(format!("U-{author}")),
        thread: thread.map(str::to_owned),
        title: None,
        url: None,
        text: text.to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: serde_json::json!({ "text": text, "author": author }),
    }
}

/// Writes a completed window whose records come from the sources named beside them.
fn window_of_sources(
    data: &DataDir,
    id: &str,
    generated_at: DateTime<Utc>,
    records: &[(&str, Record)],
) -> Result<()> {
    window(data, id, generated_at, &[])?;
    let mut jsonl = Vec::new();
    for (source, record) in records {
        serde_json::to_writer(
            &mut jsonl,
            &SourcedRecord {
                source: (*source).to_owned(),
                record: record.clone(),
            },
        )?;
        jsonl.push(b'\n');
    }
    std::fs::write(data.windows().join(id).join("records.jsonl"), jsonl)?;
    Ok(())
}

/// Stores the window `id` the way a replay stores one window: each source's records, delivered
/// by that window, then the window noted as read.
fn store_window(store: &Store, data: &DataDir, id: &str) -> Result<()> {
    let window = crate::windows::Window {
        id: crate::windows::WindowId::parse(id)?,
        dir: data.windows().join(id),
    };
    let (fetched_at, by_source) = window.records_by_source()?;
    for (source, records) in by_source {
        store.put_delivered(&source, &records, fetched_at, Some(&window.id))?;
    }
    store.mark_indexed(&window.id)
}

/// Everything that makes two indexes the same index: the schema version, the schema, and
/// every row of every table in rowid order, each value as SQLite holds it.
fn index_rows(path: &Path) -> Result<Vec<String>> {
    let conn = rusqlite::Connection::open(path)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
    let mut rows = vec![format!("user_version {version}")];
    let mut schema = conn.prepare("SELECT type, name, sql FROM sqlite_master ORDER BY name")?;
    for entry in schema.query_map([], |row| {
        Ok(format!(
            "schema {} {} {:?}",
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?
        ))
    })? {
        rows.push(entry?);
    }
    for table in [
        "record",
        "dropped",
        "cited_record",
        "indexed",
        "source_metadata",
    ] {
        let mut statement =
            conn.prepare(&format!("SELECT rowid, * FROM {table} ORDER BY rowid"))?;
        let columns = statement.column_count();
        let mut found = statement.query([])?;
        while let Some(row) = found.next()? {
            let mut fields = vec![table.to_owned()];
            for column in 0..columns {
                let value: rusqlite::types::Value = row.get(column)?;
                fields.push(format!("{value:?}"));
            }
            rows.push(fields.join(" | "));
        }
    }
    Ok(rows)
}

/// The five windows of the share a rebuild test replays, in the order a fetch wrote them:
/// two sources, threads, an edit, a record that comes again unchanged, a context record, and
/// a backfilled window, `20261025T090000Z-0000`, whose identifier is the oldest and whose
/// fetch time is the fourth.
fn share_of_five(data: &DataDir) -> Result<Vec<&'static str>> {
    window_of_sources(
        data,
        "20261025T100000Z-0000",
        at(10),
        &[
            (
                "slack",
                message("slack:C0EXAMPLE01/1", "first text", None, "alice"),
            ),
            (
                "github",
                message(
                    "github:example/repo#1",
                    "an issue",
                    Some("github:example/repo#1"),
                    "bob",
                ),
            ),
        ],
    )?;
    window_of_sources(
        data,
        "20261025T110000Z-0000",
        at(11),
        &[
            (
                "slack",
                message("slack:C0EXAMPLE01/1", "edited text", None, "alice"),
            ),
            (
                "slack",
                message(
                    "slack:C0EXAMPLE01/2",
                    "a reply",
                    Some("slack:C0EXAMPLE01/1"),
                    "bob",
                ),
            ),
            (
                "github",
                message(
                    "github:example/repo#1/comment/5",
                    "a comment",
                    Some("github:example/repo#1"),
                    "carol",
                ),
            ),
        ],
    )?;
    let mut context = message("github:example/repo#2", "context only", None, "dave");
    context.context = true;
    window_of_sources(
        data,
        "20261025T120000Z-0000",
        at(12),
        &[
            (
                "github",
                message(
                    "github:example/repo#1",
                    "an edited issue",
                    Some("github:example/repo#1"),
                    "bob",
                ),
            ),
            ("github", context),
        ],
    )?;
    window_of_sources(
        data,
        "20261025T090000Z-0000",
        at(13),
        &[
            (
                "slack",
                message("slack:C0EXAMPLE01/0", "an older message", None, "carol"),
            ),
            (
                "slack",
                message("slack:C0EXAMPLE01/1", "first text", None, "alice"),
            ),
        ],
    )?;
    window_of_sources(
        data,
        "20261025T140000Z-0001",
        at(14),
        &[(
            "slack",
            message("slack:C0EXAMPLE01/3", "the last message", None, "alice"),
        )],
    )?;
    Ok(vec![
        "20261025T100000Z-0000",
        "20261025T110000Z-0000",
        "20261025T120000Z-0000",
        "20261025T090000Z-0000",
        "20261025T140000Z-0001",
    ])
}

/// A rebuild makes the index that storing the share's windows one at a time, in fetch
/// order, on a store opened as every live store is, makes: the same schema and the same
/// rows in the same rowid order, a live resolution's record and the share's declarations
/// included. The windows are read slowly and unevenly, so a rebuild that reads ahead has
/// several reads under way. Controls: an index missing one window, and one that stored two
/// windows the other way round, both compare unequal.
#[test]
fn a_rebuild_makes_the_index_that_storing_each_window_in_fetch_order_makes() -> Result<()> {
    let root = scratch("same-index")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    let fetch_order = share_of_five(&data)?;
    super::write_source_verbatim(&data.sources(), "slack", true)?;
    // A live resolution's record, fetched between the second and the third windows.
    let resolved_at = at(11) + chrono::Duration::minutes(30);
    let resolver = Store::open(&root.join("resolver.sqlite3"), &data, &state.resolved())?;
    resolver.put_resolved(
        "echo",
        Some(true),
        &[message("echo:x", "resolved", None, "eve")],
        resolved_at,
    )?;
    drop(resolver);
    for (id, millis) in fetch_order.iter().zip([120, 10, 60, 5, 30]) {
        crate::windows::read_probe::slow_down(
            &data.windows().join(id),
            std::time::Duration::from_millis(millis),
        );
    }

    let stored = |path: &Path, order: &[&str]| {
        stored_in_order(
            path,
            &data,
            &state,
            order,
            |store| store.cache_source_verbatim("echo", true),
            |store, id| {
                if id == "20261025T120000Z-0000" {
                    store.put_all(
                        "echo",
                        &[message("echo:x", "resolved", None, "eve")],
                        resolved_at,
                    )?;
                }
                Ok(())
            },
        )
    };
    let expected = stored(&root.join("one-at-a-time.sqlite3"), &fetch_order)?;
    let missing = stored(
        &root.join("missing.sqlite3"),
        fetch_order.get(..4).unwrap_or_default(),
    )?;
    let mut swapped_order = fetch_order.clone();
    swapped_order.swap(2, 3);
    let swapped = stored(&root.join("swapped.sqlite3"), &swapped_order)?;

    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    let rebuilt = index_rows(&state.store())?;
    remove_scratch(&root)?;

    assert!(
        expected
            .iter()
            .filter(|row| row.starts_with("record |"))
            .count()
            >= 9,
        "the fixture fills the record table: {expected:#?}"
    );
    assert_ne!(
        missing, expected,
        "control: an index missing one window compares equal"
    );
    assert_ne!(
        swapped, expected,
        "control: an index in another rowid order compares equal"
    );
    assert_eq!(
        rebuilt, expected,
        "the rebuilt index is not the one-at-a-time index"
    );
    Ok(())
}

/// What the rebuild of the store at `store` ran with as it stored windows, and as it was
/// about to be published ([`super::REPLAY_SETTINGS`]).
fn replay_settings(store: &Path) -> [Option<(String, i64, i64)>; 2] {
    let noted = super::REPLAY_SETTINGS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    ["replaying", "publishing"].map(|point| noted.get(&(store.to_path_buf(), point)).cloned())
}

/// What a replay runs with as it stores windows (no journal, no sync, a 64 MiB cache), and
/// as it is published (write-ahead logging, sync still off).
fn replayed_settings() -> [Option<(String, i64, i64)>; 2] {
    [
        Some(("off".to_owned(), 0, -65_536)),
        Some(("wal".to_owned(), 0, -65_536)),
    ]
}

/// The index that storing the windows `ids` one at a time, in that order, makes in a store at
/// `path` opened as every live store is: `ready` runs once after the store opens, and `before`
/// before each window, with its identifier.
fn stored_in_order(
    path: &Path,
    data: &DataDir,
    state: &StateDir,
    ids: &[&str],
    ready: impl FnOnce(&Store) -> Result<()>,
    mut before: impl FnMut(&Store, &str) -> Result<()>,
) -> Result<Vec<String>> {
    let store = Store::open(path, data, &state.resolved())?;
    ready(&store)?;
    for id in ids {
        before(&store, id)?;
        store_window(&store, data, id)?;
    }
    drop(store);
    index_rows(path)
}

/// A store connection's synchronous level and page cache setting.
fn live_settings(store: &Store) -> Result<(i64, i64)> {
    let synchronous = store
        .conn
        .pragma_query_value(None, "synchronous", |row| row.get(0))?;
    let cache = store
        .conn
        .pragma_query_value(None, "cache_size", |row| row.get(0))?;
    Ok((synchronous, cache))
}

/// Bytes 18 and 19 of a database file, which are 2 and 2 in write-ahead-log mode.
fn file_format_bytes(path: &Path) -> Result<Option<(u8, u8)>> {
    let bytes = std::fs::read(path)?;
    Ok(bytes.get(18).copied().zip(bytes.get(19).copied()))
}

/// Which of a write-ahead log, its index and a rollback journal are beside `path`.
fn companions_beside(path: &Path) -> [bool; 3] {
    ["-wal", "-shm", "-journal"].map(|suffix| companion(path, suffix).exists())
}

/// A cold rebuild's replay writes its private staging file with no journal, no sync and a
/// large page cache. It becomes the store's own file only once it is a write-ahead-log
/// database synced to the disk, with nothing left beside it, and the store's connection
/// runs with full sync and SQLite's default cache. The link keeps the staging file's inode,
/// so the store's inode names the file that was synced.
#[cfg(unix)]
#[test]
fn a_cold_replay_with_no_journal_is_synced_and_linked_as_a_write_ahead_log_store() -> Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let root = scratch("no-journal-cold")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    window(
        &data,
        "20261025T120000Z-0000",
        at(12),
        &[record("slack:C0EXAMPLE01/1", "the window text")],
    )?;

    let store = Store::rebuild(&data, &state, &Keep::everything())?;
    let linked = store.rebuilt().map(|rebuilt| rebuilt.linked);
    let live = live_settings(&store)?;
    drop(store);
    let settings = replay_settings(&state.store());
    let format = file_format_bytes(&state.store())?;
    let inode = std::fs::metadata(state.store())?.ino();
    let synced = super::SYNCED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&inode);
    let beside = companions_beside(&state.store());
    let staging = staging_files(&state)?;
    remove_scratch(&root)?;

    assert_eq!(settings, replayed_settings(), "the replay's settings");
    assert_eq!(linked, Some(true), "the replay became the store's own file");
    assert!(
        synced,
        "the replay was linked into place without being synced"
    );
    assert_eq!(
        format,
        Some((2, 2)),
        "the linked store is in write-ahead-log mode"
    );
    assert_eq!(
        beside, [false; 3],
        "a file was left beside the linked store"
    );
    assert_eq!(staging, Vec::<String>::new());
    assert_eq!(
        live,
        (2, -2000),
        "the store's connection kept the replay's settings"
    );
    Ok(())
}

/// A warm rebuild's replay, written with no journal, is copied into a store that exists and
/// is held open: the store stays a write-ahead-log database, the connection holding it sees
/// the copy, no staging file is left, and the store's connection runs with full sync and
/// SQLite's default cache.
#[test]
fn a_warm_replay_with_no_journal_is_copied_into_a_write_ahead_log_store() -> Result<()> {
    let root = scratch("no-journal-warm")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    window(
        &data,
        "20261025T120000Z-0000",
        at(12),
        &[record("slack:C0EXAMPLE01/1", "the window text")],
    )?;
    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    window(
        &data,
        "20261025T130000Z-0000",
        at(13),
        &[record("slack:C0EXAMPLE01/2", "a later text")],
    )?;

    let held = Store::open(&state.store(), &data, &state.resolved())?;
    let store = Store::rebuild(&data, &state, &Keep::everything())?;
    let linked = store.rebuilt().map(|rebuilt| rebuilt.linked);
    let live = live_settings(&store)?;
    drop(store);
    let settings = replay_settings(&state.store());
    let seen_by_held = held
        .get(&pointer("slack:C0EXAMPLE01/2")?)?
        .map(|found| found.text);
    drop(held);
    let mode: String = rusqlite::Connection::open(state.store())?.pragma_query_value(
        None,
        "journal_mode",
        |row| row.get(0),
    )?;
    let staging = staging_files(&state)?;
    remove_scratch(&root)?;

    assert_eq!(settings, replayed_settings(), "the replay's settings");
    assert_eq!(linked, Some(false), "the replay was copied into the store");
    assert_eq!(
        mode, "wal",
        "the copied-into store left write-ahead-log mode"
    );
    assert_eq!(seen_by_held.as_deref(), Some("a later text"));
    assert_eq!(staging, Vec::<String>::new());
    assert_eq!(
        live,
        (2, -2000),
        "the store's connection kept the replay's settings"
    );
    Ok(())
}

/// A rebuild reads windows ahead of the one it stores, several at a time, as it must over a
/// network file system where each read waits on the server, and no more at a time than its
/// readers ([`super::REPLAY_READERS`]): the manifests in its first pass and the records in
/// its second. Each read here is slowed by 40 ms. It still reads each window's manifest and
/// records once.
#[test]
fn a_rebuild_reads_several_windows_at_a_time_and_each_once() -> Result<()> {
    use crate::windows::read_probe::{reads, reads_of, MANIFEST, RECORDS};

    let root = scratch("read-ahead")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    let mut dirs = Vec::new();
    for hour in 0..12 {
        let id = format!("20261025T{hour:02}0000Z-0000");
        window(
            &data,
            &id,
            at(hour),
            &[record(&format!("slack:C0EXAMPLE01/{hour}"), "text")],
        )?;
        dirs.push(data.windows().join(&id));
    }
    for dir in &dirs {
        crate::windows::read_probe::slow_down(dir, std::time::Duration::from_millis(40));
    }

    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    let passes = [MANIFEST, RECORDS].map(|file| {
        let each = dirs
            .iter()
            .map(|dir| reads_of(dir, file))
            .collect::<Vec<_>>();
        (file, reads(&data.windows(), file).most_at_once, each)
    });
    remove_scratch(&root)?;

    for (file, most_at_once, each) in passes {
        assert_eq!(each, vec![1; 12], "each window's {file} is read once");
        assert!(
            most_at_once >= 2,
            "the rebuild read one {file} at a time ({most_at_once} at most)"
        );
        assert!(
            most_at_once <= super::REPLAY_READERS,
            "the rebuild had {most_at_once} reads of {file} under way, more than its {} readers",
            super::REPLAY_READERS
        );
    }
    Ok(())
}

/// Windows each larger than the rebuild's byte limit (here 1 KiB, set for this test's
/// thread) still rebuild, one window's records in memory at a time: the records are read one
/// window at a time, each once, while the manifests, which the limit does not count, are
/// still read several at a time, and the index is the one storing each window in fetch
/// order makes.
#[test]
fn windows_larger_than_the_byte_limit_rebuild_one_at_a_time() -> Result<()> {
    use crate::windows::read_probe::{reads, reads_of, MANIFEST, RECORDS};

    let root = scratch("over-byte-limit")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    let text = "a long message text ".repeat(100);
    let mut ids = Vec::new();
    for hour in 0..10 {
        let id = format!("20261025T{hour:02}0000Z-0000");
        window(
            &data,
            &id,
            at(hour),
            &[record(&format!("slack:C0EXAMPLE01/{hour}"), &text)],
        )?;
        crate::windows::read_probe::slow_down(
            &data.windows().join(&id),
            std::time::Duration::from_millis(30),
        );
        ids.push(id);
    }
    let sizes = ids
        .iter()
        .map(|id| Ok(std::fs::metadata(data.windows().join(id).join("records.jsonl"))?.len()))
        .collect::<Result<Vec<_>>>()?;
    let ids = ids.iter().map(String::as_str).collect::<Vec<_>>();
    let expected = stored_in_order(
        &root.join("one-at-a-time.sqlite3"),
        &data,
        &state,
        &ids,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;

    super::REPLAY_AHEAD_BYTES_IN_TEST.with(|limit| limit.set(Some(1024)));
    let rebuilt = Store::rebuild(&data, &state, &Keep::everything());
    super::REPLAY_AHEAD_BYTES_IN_TEST.with(|limit| limit.set(None));
    drop(rebuilt?);
    let found = index_rows(&state.store())?;
    let records = reads(&data.windows(), RECORDS).most_at_once;
    let manifests = reads(&data.windows(), MANIFEST).most_at_once;
    let each = ids
        .iter()
        .map(|id| reads_of(&data.windows().join(id), RECORDS))
        .collect::<Vec<_>>();
    remove_scratch(&root)?;

    assert!(
        sizes.iter().all(|size| *size > 1024),
        "a fixture window is within the limit: {sizes:?}"
    );
    // The one-at-a-time store above read each window's records once on this thread too.
    assert_eq!(
        each,
        vec![2; 10],
        "each window's records are read once by the rebuild"
    );
    assert_eq!(records, 1, "windows over the byte limit were read together");
    assert!(
        manifests >= 2,
        "the manifests were read one at a time ({manifests})"
    );
    assert_eq!(
        found, expected,
        "the rebuilt index is not the one stored in fetch order"
    );
    Ok(())
}

/// Reads that finish in another order than the fetches ran do not change the order the
/// replay stores in: the windows go in by fetch time, backfills included, with the reads of
/// the earliest fetches slowest so the later ones finish first. One pointer alternates
/// between two texts, and a version keeps the fetch time of the first window stored with
/// it, so a window stored early would show in the versions as well as in the rows.
#[test]
fn backfilled_windows_stay_in_fetch_order_when_reads_finish_out_of_order() -> Result<()> {
    let root = scratch("read-order")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    // Identifiers by hour, fetch times by `fetched`, so identifier order and fetch order
    // differ both ways: window 00 was fetched at 3, after windows 01 and 02, as a backfill
    // is, and window 12 at 2, before windows 03 to 11.
    let fetched = [3, 0, 1, 7, 4, 5, 11, 8, 9, 15, 12, 13, 2, 6, 10, 14];
    let mut fetch_order = Vec::new();
    for (hour, fetch_hour) in fetched.iter().enumerate() {
        let id = format!("20261025T{hour:02}0000Z-0000");
        let text = if fetch_hour % 2 == 0 { "even" } else { "odd" };
        window(
            &data,
            &id,
            at(*fetch_hour),
            &[
                record("slack:C0EXAMPLE01/edited", text),
                record(&format!("slack:C0EXAMPLE01/{hour}"), "once"),
            ],
        )?;
        fetch_order.push((*fetch_hour, id));
    }
    fetch_order.sort();
    for (position, (_, id)) in fetch_order.iter().enumerate() {
        let slower = u64::try_from(fetch_order.len() - position)?;
        crate::windows::read_probe::slow_down(
            &data.windows().join(id),
            std::time::Duration::from_millis(5 * slower),
        );
    }
    let ids = fetch_order
        .iter()
        .map(|(_, id)| id.as_str())
        .collect::<Vec<_>>();
    let expected = stored_in_order(
        &root.join("one-at-a-time.sqlite3"),
        &data,
        &state,
        &ids,
        |_| Ok(()),
        |_, _| Ok(()),
    )?;

    let rebuilt = Store::rebuild(&data, &state, &Keep::everything())?;
    let versions = rebuilt
        .versions(&pointer("slack:C0EXAMPLE01/edited")?)?
        .into_iter()
        .map(|(fetched_at, found)| (fetched_at, found.text))
        .collect::<Vec<_>>();
    drop(rebuilt);
    let found = index_rows(&state.store())?;
    remove_scratch(&root)?;

    assert_eq!(
        versions,
        vec![(at(0), "even".to_owned()), (at(1), "odd".to_owned())],
        "each version keeps the time of the first fetch that saw it"
    );
    assert_eq!(
        found, expected,
        "the rebuilt index is not the one stored in fetch order"
    );
    Ok(())
}

/// A record no index can hold, one whose pointer is not canonical, stops the rebuild part way,
/// while readers are reading the windows after it or waiting for room to read ahead (twenty
/// windows, more than the replay reads ahead): the rebuild fails within a minute with that
/// record's error, publishes nothing, leaves no staging file, and a store that existed keeps
/// every row it had. A window that cannot be read is not such a failure: the rebuild leaves it
/// unread for the next load ([`Store::rebuild`]).
#[test]
fn a_rebuild_that_fails_part_way_publishes_nothing() -> Result<()> {
    let root = scratch("fails-part-way")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    for hour in 0..20 {
        let id = format!("20261025T{hour:02}0000Z-0000");
        window(
            &data,
            &id,
            at(hour),
            &[record(&format!("slack:C0EXAMPLE01/{hour}"), "text")],
        )?;
        if hour > 3 {
            crate::windows::read_probe::slow_down(
                &data.windows().join(&id),
                std::time::Duration::from_millis(50),
            );
        }
    }
    window(
        &data,
        "20261025T030000Z-0000",
        at(3),
        &[record("no-scheme-here", "text")],
    )?;
    // How the rebuild ended: `None` when it succeeded, else its error.
    let rebuild_within_a_minute = || -> Result<Option<String>> {
        let (sent, received) = std::sync::mpsc::channel();
        let data_root = root.join("data");
        let state_root = root.join("state");
        std::thread::spawn(move || {
            let outcome = Store::rebuild(
                &DataDir::new(data_root),
                &StateDir::new(state_root),
                &Keep::everything(),
            );
            let _ = sent.send(outcome.err().map(|error| format!("{error:#}")));
        });
        received
            .recv_timeout(std::time::Duration::from_secs(60))
            .context("the rebuild did not end within a minute")
    };
    let names_the_window = |error: &Option<String>| {
        error
            .as_deref()
            .is_some_and(|text| text.contains("no-scheme-here") && text.contains("not canonical"))
    };

    let cold_error = rebuild_within_a_minute()?;
    let cold_store = state.store().exists();
    let cold_staging = staging_files(&state)?;

    let existing = Store::open(&state.store(), &data, &state.resolved())?;
    existing.put_all(
        "slack",
        &[record("slack:C0EXAMPLE01/kept", "a kept text")],
        at(1),
    )?;
    drop(existing);
    let before = index_rows(&state.store())?;
    let warm_error = rebuild_within_a_minute()?;
    let after = index_rows(&state.store())?;
    let warm_staging = staging_files(&state)?;
    remove_scratch(&root)?;

    assert!(
        names_the_window(&cold_error),
        "the cold rebuild ended with {cold_error:?}"
    );
    assert!(!cold_store, "a failed cold rebuild published a store");
    assert_eq!(cold_staging, Vec::<String>::new());
    assert!(
        names_the_window(&warm_error),
        "the warm rebuild ended with {warm_error:?}"
    );
    assert_eq!(
        after, before,
        "a failed rebuild changed the store that existed"
    );
    assert_eq!(warm_staging, Vec::<String>::new());
    Ok(())
}

/// A window that lacks one of the files that mark it complete is one a fetch is still
/// writing: the rebuild leaves it out and indexes the others, as the share's listing does.
#[test]
fn a_rebuild_leaves_out_a_window_that_is_not_complete() -> Result<()> {
    let root = scratch("incomplete-window")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        &[record("slack:C0EXAMPLE01/1", "kept")],
    )?;
    window(
        &data,
        "20261025T120000Z-0000",
        at(12),
        &[record("slack:C0EXAMPLE01/2", "half written")],
    )?;
    std::fs::remove_file(
        data.windows()
            .join("20261025T120000Z-0000")
            .join("rendered.md"),
    )?;

    let store = Store::rebuild(&data, &state, &Keep::everything())?;
    let kept = store
        .get(&pointer("slack:C0EXAMPLE01/1")?)?
        .map(|found| found.text);
    let half = store.get(&pointer("slack:C0EXAMPLE01/2")?)?;
    drop(store);
    let indexed = index_rows(&state.store())?
        .into_iter()
        .filter(|row| row.starts_with("indexed |"))
        .collect::<Vec<_>>();
    remove_scratch(&root)?;

    assert_eq!(kept.as_deref(), Some("kept"));
    assert!(half.is_none(), "the incomplete window's record was indexed");
    assert_eq!(
        indexed.len(),
        1,
        "only the complete window is noted as read: {indexed:?}"
    );
    Ok(())
}

/// A rebuild first removes the staging databases, and the files beside them, left beside the
/// store when no rebuild holds the rebuild lock, as a process killed during its replay leaves
/// them, whatever pid their names carry. While another rebuild holds the lock shared, here an
/// open file standing for it, every staging file stays: that rebuild may still be writing one.
#[test]
fn a_rebuild_removes_the_staging_files_no_running_rebuild_holds() -> Result<()> {
    let root = scratch("orphaned-staging")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    window(
        &data,
        "20261025T120000Z-0000",
        at(12),
        &[record("slack:C0EXAMPLE01/1", "the window text")],
    )?;
    std::fs::create_dir_all(state.root())?;
    let staging = |name: &str| state.store().with_extension(name);
    let orphans = [
        staging("rebuilding-0-0"),
        companion(&staging("rebuilding-0-0"), "-wal"),
        staging(&format!("rebuilding-{}-999", std::process::id())),
    ];
    for path in &orphans {
        std::fs::write(path, b"a replay a killed rebuild left")?;
    }
    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    let orphans_left = orphans.iter().filter(|path| path.exists()).count();

    let running = staging("rebuilding-0-7");
    std::fs::write(&running, b"a running rebuild's replay")?;
    let other_lock = std::fs::File::create(staging("rebuild-lock"))?;
    fs2::FileExt::lock_shared(&other_lock)?;
    drop(Store::rebuild(&data, &state, &Keep::everything())?);
    let running_left = running.exists();
    drop(other_lock);
    remove_scratch(&root)?;

    assert_eq!(
        orphans_left, 0,
        "staging files that no running rebuild holds were kept"
    );
    assert!(
        running_left,
        "a staging file was removed while another rebuild held the lock"
    );
    Ok(())
}
