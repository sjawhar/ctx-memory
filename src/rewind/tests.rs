//! Unit tests for the rewinds a fetch applies.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};

use super::{apply, keep_moved, load, spend, Record, Rewind, Spent};
use crate::config::SourceConfig;
use crate::cursor::{AdvanceOutcome, Advanced, Cursor, Cursors};
use crate::windows::WindowId;

const DRIVE_STREAM: &str = "shared-drive:0AEXAMPLEDRIVE01";
const TOKEN: &str = "4021@2026-11-30T23:45:00Z";
const BEFORE: &str = "20261130T234500Z-0000";
const AT: &str = "20261201T000000Z-0001";
const AFTER: &str = "20261201T001500Z-0000";

/// Every source runs in the fetch, with a backfill that starts 24 hours before the window of
/// [`AT`], so no earlier than the `from` of any test whose stream has no cursor.
fn everywhere(_: &str) -> Option<DateTime<Utc>> {
    "2026-11-30T00:00:00Z".parse().ok()
}

/// One source of each kind a test rewinds.
fn sources() -> Result<Vec<SourceConfig>> {
    [
        "id = \"drive\"\nkind = \"drive\"\nshared_drives = [\"0AEXAMPLEDRIVE01\"]",
        "id = \"gmail\"\nkind = \"gmail\"",
        "id = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]",
        "id = \"slack\"\nkind = \"slack\"\nworkspace = \"example\"",
        "id = \"matrix\"\nkind = \"matrix\"\nhomeserver = \"https://matrix.example.org\"",
        "id = \"github\"\nkind = \"github\"",
    ]
    .iter()
    .map(|text| Ok(toml::from_str(text)?))
    .collect()
}

fn entry(source: &str, stream: &str, from: &str, at: &str) -> Rewind {
    Rewind {
        source: source.to_owned(),
        stream: stream.to_owned(),
        from: toml::Value::String(from.to_owned()),
        at: toml::Value::String(at.to_owned()),
    }
}

/// A rewind of the example drive's stream from 2026-11-01, at 2026-12-01T00:00:00Z.
fn rewind() -> Rewind {
    entry(
        "drive",
        DRIVE_STREAM,
        "2026-11-01T00:00:00Z",
        "2026-12-01T00:00:00Z",
    )
}

/// The record of `rewind` applied by `window`.
fn spent_by(rewind: &Rewind, window: &str) -> Result<Record> {
    Ok(Record {
        version: 1,
        applied: vec![Spent {
            source: rewind.source.clone(),
            stream: rewind.stream.clone(),
            from: rewind.from_time()?,
            at: rewind.at_time()?,
            window: window.to_owned(),
        }],
    })
}

fn spent(window: &str) -> Result<Record> {
    spent_by(&rewind(), window)
}

/// `stream` of `source`, at `cursor`, set by `window`.
fn stored_in(source: &str, stream: &str, cursor: &str, window: &str) -> Cursors {
    Cursors {
        version: 1,
        sources: BTreeMap::from([(
            source.to_owned(),
            BTreeMap::from([(
                stream.to_owned(),
                Cursor {
                    cursor: cursor.to_owned(),
                    window: window.to_owned(),
                },
            )]),
        )]),
    }
}

fn stored(cursor: &str, window: &str) -> Cursors {
    stored_in("drive", DRIVE_STREAM, cursor, window)
}

fn cursor_in<'c>(cursors: &'c Cursors, source: &str, stream: &str) -> Option<(&'c str, &'c str)> {
    cursors
        .sources
        .get(source)
        .and_then(|streams| streams.get(stream))
        .map(|cursor| (cursor.cursor.as_str(), cursor.window.as_str()))
}

fn cursor_of(cursors: &Cursors) -> Option<(&str, &str)> {
    cursor_in(cursors, "drive", DRIVE_STREAM)
}

/// The fetch whose window ends at `at` hands the stream a cursor that reads it from `from`,
/// keeping the changes token its stored cursor carries, and says which window set the cursor it
/// replaces. Control: a stream no rewind names keeps its cursor.
#[test]
fn the_first_window_at_or_after_at_reads_the_stream_from_its_time() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = stored(TOKEN, BEFORE);
    cursors
        .sources
        .entry("drive".to_owned())
        .or_default()
        .insert(
            "drive".to_owned(),
            Cursor {
                cursor: TOKEN.to_owned(),
                window: BEFORE.to_owned(),
            },
        );
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert_eq!(
        cursor_of(&cursors),
        Some(("2026-11-01T00:00:00Z/2026-11-01T00:00:00Z#4021", AT))
    );
    assert_eq!(cursor_in(&cursors, "drive", "drive"), Some((TOKEN, BEFORE)));
    let lines = rewound
        .applied
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        [format!(
            "source drive stream {DRIVE_STREAM} reads from 2026-11-01T00:00:00Z in place of the cursor window {BEFORE} set (ingest.rewind, at 2026-12-01T00:00:00Z)"
        )]
    );
    assert!(rewound.skipped.is_empty(), "{:?}", rewound.skipped);
    Ok(())
}

/// A Drive, Gmail or Calendar stream keeps the token its cursor carries, and a GitHub stream the
/// head it held, so what changed since the last fetch that no listing by time names is still
/// read. A stream rewound in the middle of a catch-up keeps that catch-up's start when it is
/// earlier than `from`, for a token that expires to list again from. Control: a Slack channel,
/// whose cursor is a time, is handed the bare time.
#[test]
fn a_rewind_keeps_the_token_of_a_stream_whose_cursor_carries_one() -> Result<()> {
    let cases = [
        (
            "drive",
            DRIVE_STREAM,
            "token-9@2026-11-30T23:45:00Z",
            "2026-11-01T00:00:00Z/2026-11-01T00:00:00Z#token-9",
        ),
        (
            "gmail",
            "me",
            "9001@2026-11-30T23:45:00Z",
            "2026-11-01T00:00:00Z/2026-11-01T00:00:00Z#9001",
        ),
        (
            "calendar",
            "primary",
            "sync-2@2026-11-30T23:45:00Z",
            "2026-11-01T00:00:00Z/2026-11-01T00:00:00Z#sync-2",
        ),
        (
            "gmail",
            "me",
            "2026-10-25T00:00:00Z/2026-11-28T00:00:00Z#9001",
            "2026-10-25T00:00:00Z/2026-11-01T00:00:00Z#9001",
        ),
        (
            "github",
            "github:example-org/example",
            "feed=2026-11-30T23:45:00Z,head=abc1234@2026-11-30T23:45:00Z",
            "feed=2026-11-01T00:00:00Z,head=abc1234,rewound@2026-11-01T00:00:00Z",
        ),
        (
            "slack",
            "C0EXAMPLE01",
            "2026-11-30T23:45:00Z",
            "2026-11-01T00:00:00Z",
        ),
    ];
    for (source, stream, cursor, handed) in cases {
        let rewinds = [entry(
            source,
            stream,
            "2026-11-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
        )];
        let mut cursors = stored_in(source, stream, cursor, BEFORE);
        let window = WindowId::parse(AT)?;
        let rewound = apply(
            &rewinds,
            &sources()?,
            &Record::default(),
            &mut cursors,
            &window,
            everywhere,
        )?;
        assert_eq!(rewound.applied.len(), 1, "{source}: {rewound:?}");
        assert_eq!(
            cursor_in(&cursors, source, stream),
            Some((handed, AT)),
            "{source}"
        );
    }
    Ok(())
}

/// A fetch never rewinds a Matrix room, should an entry for one reach it past the load's check:
/// it leaves the entry alone, says why, and the room keeps its cursor.
#[test]
fn a_fetch_never_rewinds_a_matrix_room() -> Result<()> {
    let rewinds = [entry(
        "matrix",
        "!family:example.org",
        "2026-11-01T00:00:00Z",
        "2026-12-01T00:00:00Z",
    )];
    let kept = "$ev0001@2026-11-30T23:45:00Z";
    let mut cursors = stored_in("matrix", "!family:example.org", kept, BEFORE);
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert!(rewound.applied.is_empty(), "{rewound:?}");
    let [line] = rewound.skipped.as_slice() else {
        anyhow::bail!("{:?} is not one line", rewound.skipped);
    };
    assert!(
        line.starts_with(
            "source matrix stream !family:example.org is not rewound: source matrix is a Matrix source: a Matrix room's timeline order"
        ),
        "{line}"
    );
    assert_eq!(
        cursor_in(&cursors, "matrix", "!family:example.org"),
        Some((kept, BEFORE))
    );
    Ok(())
}

/// A fetch whose window ends before `at` leaves the stream's cursor as it is.
#[test]
fn a_window_before_at_leaves_the_cursor() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = stored(TOKEN, BEFORE);
    let window = WindowId::parse("20261130T235959Z-0000")?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert!(rewound.applied.is_empty(), "{rewound:?}");
    assert!(rewound.skipped.is_empty(), "{rewound:?}");
    assert_eq!(cursor_of(&cursors), Some((TOKEN, BEFORE)));
    Ok(())
}

/// Once the window the record names, or a later one, set the stream's cursor, no later fetch
/// rewinds it again: it reads on from that cursor, and says nothing of the spent entry.
#[test]
fn a_rewind_already_applied_does_nothing_on_later_runs() -> Result<()> {
    let rewinds = [rewind()];
    let next = "2026-11-08T00:00:00Z#4021";
    for set_by in [AT, AFTER] {
        let mut cursors = stored(next, set_by);
        let window = WindowId::parse("20261201T003000Z-0000")?;
        let rewound = apply(
            &rewinds,
            &sources()?,
            &spent(AT)?,
            &mut cursors,
            &window,
            everywhere,
        )?;
        assert!(rewound.applied.is_empty(), "{set_by}: {rewound:?}");
        assert!(rewound.skipped.is_empty(), "{set_by}: {rewound:?}");
        assert_eq!(cursor_of(&cursors), Some((next, set_by)));
    }
    Ok(())
}

/// A fetch that stopped after it wrote the record and before it moved the cursor leaves a
/// record whose window is later than the one that set the cursor: the rewind did not take, so
/// the next fetch applies it again. Control: with the cursor move stored, it does not.
#[test]
fn a_record_whose_cursor_move_was_not_stored_applies_again() -> Result<()> {
    let rewinds = [rewind()];
    let window = WindowId::parse("20261201T003000Z-0000")?;
    let mut lost = stored(TOKEN, BEFORE);
    let again = apply(
        &rewinds,
        &sources()?,
        &spent(AT)?,
        &mut lost,
        &window,
        everywhere,
    )?;
    assert_eq!(again.applied.len(), 1, "{again:?}");
    let mut kept = stored("2026-11-08T00:00:00Z#4021", AT);
    let none = apply(
        &rewinds,
        &sources()?,
        &spent(AT)?,
        &mut kept,
        &window,
        everywhere,
    )?;
    assert!(none.applied.is_empty(), "{none:?}");
    Ok(())
}

/// An entry that reaches the fetch after its `at`, by which time later windows moved the
/// stream's cursor, still applies once: only the record says a rewind was applied.
#[test]
fn a_rewind_first_seen_after_its_at_applies() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = stored("4021@2026-12-05T00:00:00Z", "20261205T000000Z-0000");
    let window = WindowId::parse("20261205T001500Z-0000")?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert_eq!(rewound.applied.len(), 1, "{rewound:?}");
    Ok(())
}

/// An entry changed in its `from` or its `at` is another rewind, which applies once, and the
/// record the fetch writes holds it in place of the earlier one. Control: the same entry does not
/// apply again.
#[test]
fn a_changed_entry_applies_again_once() -> Result<()> {
    let window = WindowId::parse("20261201T003000Z-0000")?;
    let applied_before = || stored("2026-11-08T00:00:00Z#4021", AT);
    let cases = [
        (rewind(), 0),
        (
            entry(
                "drive",
                DRIVE_STREAM,
                "2026-10-01T00:00:00Z",
                "2026-12-01T00:00:00Z",
            ),
            1,
        ),
        (
            entry(
                "drive",
                DRIVE_STREAM,
                "2026-11-01T00:00:00Z",
                "2026-12-01T00:20:00Z",
            ),
            1,
        ),
    ];
    for (changed, times) in cases {
        let rewinds = [changed];
        let mut cursors = applied_before();
        let rewound = apply(
            &rewinds,
            &sources()?,
            &spent(AT)?,
            &mut cursors,
            &window,
            everywhere,
        )?;
        assert_eq!(rewound.applied.len(), times, "{rewinds:?}");
        if times == 1 {
            let record = spend(&rewinds, &spent(AT)?, &rewound.applied, &window)?
                .context("the record changed")?;
            assert_eq!(record, spent_by(&rewinds[0], "20261201T003000Z-0000")?);
        }
    }
    Ok(())
}

/// A `from` later than where the stream stands would step over what lies between: later than
/// the end of the window that set its cursor, or than the time the cursor itself names. The
/// fetch leaves the entry alone and says why. Control: a `from` at that time applies.
#[test]
fn a_from_later_than_the_streams_position_is_not_applied() -> Result<()> {
    let cases = [
        // Later than the end of the window that set the cursor.
        (
            "4021@2026-11-30T23:45:00Z",
            "2026-11-30T23:50:00Z",
            "2026-11-30T23:45:00Z",
            false,
        ),
        // Later than the time the cursor names, though not than its window's end.
        (
            "4021@2026-11-20T00:00:00Z",
            "2026-11-25T00:00:00Z",
            "2026-11-20T00:00:00Z",
            false,
        ),
        // A sliced cursor names where its slices reach.
        (
            "2026-11-20T00:00:00Z#4021",
            "2026-11-25T00:00:00Z",
            "2026-11-20T00:00:00Z",
            false,
        ),
        // Control: at the position itself.
        (
            "4021@2026-11-20T00:00:00Z",
            "2026-11-20T00:00:00Z",
            "",
            true,
        ),
    ];
    for (cursor, from, position, applies) in cases {
        let rewinds = [entry("drive", DRIVE_STREAM, from, "2026-12-01T00:00:00Z")];
        let mut cursors = stored(cursor, BEFORE);
        let window = WindowId::parse(AT)?;
        let rewound = apply(
            &rewinds,
            &sources()?,
            &Record::default(),
            &mut cursors,
            &window,
            everywhere,
        )?;
        assert_eq!(
            rewound.applied.len(),
            usize::from(applies),
            "{cursor}: {rewound:?}"
        );
        if !applies {
            assert_eq!(cursor_of(&cursors), Some((cursor, BEFORE)));
            let [line] = rewound.skipped.as_slice() else {
                anyhow::bail!("{cursor}: {:?} is not one line", rewound.skipped);
            };
            assert!(
                line.starts_with(&format!(
                    "source drive stream {DRIVE_STREAM} is not rewound: from {from} is later than where it stands, {position} (its cursor, set by window {BEFORE})"
                )),
                "{line}"
            );
        }
    }
    Ok(())
}

/// A fetch whose window is older than the one that set the stream's cursor would read one run
/// from `from`, and then the cursor move would be refused, so the rest of the gap would never be
/// read. It leaves the entry waiting, unrecorded, and says so.
#[test]
fn a_fetch_older_than_the_cursors_window_leaves_the_entry_waiting() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = stored("4021@2026-12-01T00:15:00Z", AFTER);
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert!(rewound.applied.is_empty(), "{rewound:?}");
    assert_eq!(
        rewound.skipped,
        [format!(
            "source drive stream {DRIVE_STREAM} waits: the window that set its cursor, {AFTER}, is later than this fetch's window, {AT}; a later fetch applies it"
        )]
    );
    assert_eq!(
        cursor_of(&cursors),
        Some(("4021@2026-12-01T00:15:00Z", AFTER))
    );
    Ok(())
}

/// A stream the source's configuration no longer reads — a shared drive taken out of it after
/// the entry was written — is left alone with a line, rather than refused when the tree loads.
#[test]
fn a_stream_the_source_no_longer_reads_is_left_alone() -> Result<()> {
    let rewinds = [entry(
        "drive",
        "shared-drive:0AOTHERDRIVE02",
        "2026-11-01T00:00:00Z",
        "2026-12-01T00:00:00Z",
    )];
    let mut cursors = stored_in("drive", "shared-drive:0AOTHERDRIVE02", TOKEN, BEFORE);
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert!(rewound.applied.is_empty(), "{rewound:?}");
    let [line] = rewound.skipped.as_slice() else {
        anyhow::bail!("{:?} is not one line", rewound.skipped);
    };
    assert!(
        line.starts_with(
            "source drive stream shared-drive:0AOTHERDRIVE02 is not rewound: a drive source with this configuration reads the streams drive, meet, shared-drive:0AEXAMPLEDRIVE01"
        ),
        "{line}"
    );
    Ok(())
}

/// A stream with no cursor reads from the rewind's time rather than the backfill.
#[test]
fn a_stream_with_no_cursor_reads_from_the_rewinds_time() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = Cursors::default();
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert_eq!(cursor_of(&cursors), Some(("2026-11-01T00:00:00Z", AT)));
    assert_eq!(
        rewound.applied.iter().map(ToString::to_string).collect::<Vec<_>>(),
        [format!("source drive stream {DRIVE_STREAM} reads from 2026-11-01T00:00:00Z; it had no cursor (ingest.rewind, at 2026-12-01T00:00:00Z)")]
    );
    Ok(())
}

/// A stream with no cursor reads from its backfill start, so a `from` later than that start
/// would step over what lies between. The fetch leaves the entry alone and says why. Control: a
/// `from` at the backfill start applies.
#[test]
fn a_from_later_than_a_new_streams_backfill_start_is_not_applied() -> Result<()> {
    let start = DateTime::parse_from_rfc3339("2026-11-30T00:00:00Z")?.with_timezone(&Utc);
    let window = WindowId::parse(AT)?;
    for (from, applies) in [
        ("2026-11-30T00:00:01Z", false),
        ("2026-11-30T00:00:00Z", true),
    ] {
        let rewinds = [entry("drive", DRIVE_STREAM, from, "2026-12-01T00:00:00Z")];
        let mut cursors = Cursors::default();
        let rewound = apply(
            &rewinds,
            &sources()?,
            &Record::default(),
            &mut cursors,
            &window,
            |_| Some(start),
        )?;
        assert_eq!(
            rewound.applied.len(),
            usize::from(applies),
            "{from}: {rewound:?}"
        );
        if !applies {
            assert_eq!(cursor_of(&cursors), None);
            assert_eq!(
                rewound.skipped,
                [format!(
                    "source drive stream {DRIVE_STREAM} is not rewound: from {from} is later than where it stands, 2026-11-30T00:00:00Z (the start of its backfill, as it has no cursor); reading from it would step over what lies between, so give a time no later than that"
                )]
            );
        }
    }
    Ok(())
}

/// A fetch that does not run the source (`ctx fetch --only` another) leaves its stream for a
/// fetch that does.
#[test]
fn a_fetch_that_does_not_run_the_source_leaves_its_cursor() -> Result<()> {
    let rewinds = [rewind()];
    let mut cursors = stored(TOKEN, BEFORE);
    let window = WindowId::parse(AT)?;
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        |source| everywhere(source).filter(|_| source == "gmail"),
    )?;
    assert!(rewound.applied.is_empty(), "{rewound:?}");
    assert_eq!(cursor_of(&cursors), Some((TOKEN, BEFORE)));
    Ok(())
}

/// The record a fetch writes names each rewind it applied with its window, keeps the earlier
/// entries of rewinds `ctx.toml` still names, and drops the rest; a fetch that applied nothing
/// and drops nothing writes none.
#[test]
fn the_record_keeps_the_applied_rewinds_ctx_toml_still_names() -> Result<()> {
    let rewinds = [rewind()];
    let window = WindowId::parse(AT)?;
    let mut cursors = stored(TOKEN, BEFORE);
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    assert_eq!(
        spend(&rewinds, &Record::default(), &rewound.applied, &window)?,
        Some(spent(AT)?)
    );
    assert_eq!(spend(&rewinds, &spent(AT)?, &[], &window)?, None);
    assert_eq!(
        spend(&[], &spent(AT)?, &[], &window)?,
        Some(Record::default())
    );
    Ok(())
}

/// Once the cursors moved, the record keeps only the rewinds whose stream moved its cursor, so
/// none stands for a move that did not happen. Control: when every stream moved, nothing changes.
#[test]
fn the_record_drops_a_rewind_whose_stream_did_not_move() -> Result<()> {
    let rewinds = [rewind()];
    let window = WindowId::parse(AT)?;
    let mut cursors = stored(TOKEN, BEFORE);
    let rewound = apply(
        &rewinds,
        &sources()?,
        &Record::default(),
        &mut cursors,
        &window,
        everywhere,
    )?;
    let record = spend(&rewinds, &Record::default(), &rewound.applied, &window)?
        .context("the record changed")?;
    let none_moved = AdvanceOutcome::default();
    assert_eq!(
        keep_moved(&record, &rewound.applied, &none_moved),
        Some(Record::default())
    );
    let moved = AdvanceOutcome {
        advanced: vec![Advanced {
            source: "drive".to_owned(),
            stream: DRIVE_STREAM.to_owned(),
            cursor: "2026-11-08T00:00:00Z#4021".to_owned(),
        }],
        skipped: Vec::new(),
    };
    assert_eq!(keep_moved(&record, &rewound.applied, &moved), None);
    Ok(())
}

/// A record entry whose window is no window id — a hand edit — is dropped as the record is
/// read, so its rewind applies again rather than stopping the fetch. Control: a readable entry
/// beside it is kept.
#[test]
fn a_record_entry_whose_window_is_no_window_id_is_dropped() -> Result<()> {
    let dir = std::env::temp_dir().join(format!("ctx-rewind-record-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("rewinds.json");
    let mut record = spent(AT)?;
    let mut garbled = record.applied.first().context("one entry")?.clone();
    garbled.stream = "drive".to_owned();
    garbled.window = "garbage".to_owned();
    record.applied.push(garbled);
    std::fs::write(&path, serde_json::to_vec(&record)?)?;
    let read = load(&path);
    std::fs::remove_dir_all(&dir)?;
    assert_eq!(read, spent(AT)?);
    Ok(())
}
