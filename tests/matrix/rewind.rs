//! `[[ingest.rewind]]` through the `ctx` binary, on a built-in source. The first fetch whose
//! window ends at or after an entry's `at` reads that entry's room from its `from` in place of
//! the stored cursor, says so in one line, and stores nothing the room delivered before; every
//! other room reads on from its own cursor, and so does that room in every later fetch. A
//! malformed entry stops the fetch before it reads anything, and a fetch that cannot take the
//! fetch lease rewinds nothing.

use std::path::Path;
use std::process::{Command, Output};
use std::sync::Arc;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, SubsecRound as _, Utc};
use ctx_memory::lease::Lease;
use serde_json::{json, Value};

use crate::cli::{ctx, tree_with};
use crate::fixtures::{homeserver, remove, scratch, ALICE, BANK, BOB, FAMILY};
use crate::support::fake_gcs::FakeGcs;
use crate::support::fake_http::FakeHttp;
use crate::support::fake_matrix::FakeMatrix;
use crate::support::windows::published_manifests;

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// The cursor a rewind from `from` hands a room whose stored cursor was `replaced`: the time, and
/// the event that cursor names, which the read keeps; the bare time for a room with no cursor.
fn handed(from: DateTime<Utc>, replaced: Option<&str>) -> String {
    let time = rfc3339(from);
    replaced
        .and_then(|cursor| cursor.rsplit_once('@'))
        .map_or_else(
            || time.clone(),
            |(event, _)| format!("{time}/{time}#{event}"),
        )
}

/// Asserts that `used` reads the room from `from` and keeps an event.
fn assert_kept_event(used: Option<&str>, from: DateTime<Utc>) {
    let time = rfc3339(from);
    assert!(
        used.is_some_and(|used| used.starts_with(&format!("{time}/{time}#$"))),
        "{used:?} does not read from {time} keeping an event"
    );
}

/// An `[[ingest.rewind]]` entry for the room `stream`.
fn entry(stream: &str, from: DateTime<Utc>, at: DateTime<Utc>) -> String {
    format!(
        "\n[[ingest.rewind]]\nsource = \"matrix\"\nstream = \"{stream}\"\nfrom = \"{}\"\nat = \"{}\"\n",
        rfc3339(from),
        rfc3339(at)
    )
}

/// A homeserver with the family room and the bank room, each holding one message an hour or
/// more before `first_end`.
fn two_rooms(first_end: DateTime<Utc>) -> Result<FakeMatrix> {
    let server = homeserver()?;
    server.room(BANK, Some("Bank"))?;
    server.member(BANK, ALICE, "Alice")?;
    server.text(
        FAMILY,
        ALICE,
        (first_end - Duration::minutes(60)).timestamp_millis(),
        "Family news",
    )?;
    server.text(
        BANK,
        ALICE,
        (first_end - Duration::minutes(50)).timestamp_millis(),
        "Statement ready",
    )?;
    Ok(server)
}

fn fetch(root: &Path, tree: &Path, end: DateTime<Utc>) -> Result<Output> {
    ctx(root, tree, &["fetch", "--window-end", &rfc3339(end)])
}

/// One room's entry in a window's manifest: the cursor the fetch gave it (`cursor_used`), the
/// one it stored (`cursor_next`), and how many records the window holds of it.
#[derive(Debug, PartialEq)]
struct Room {
    used: Option<String>,
    next: Option<String>,
    records: u64,
}

fn room(manifest: &Value, id: &str) -> Result<Room> {
    let stream = manifest
        .pointer("/sources/matrix/streams")
        .and_then(|streams| streams.get(id))
        .with_context(|| format!("no stream {id} in {manifest}"))?;
    let field = |name: &str| stream.get(name).and_then(Value::as_str).map(str::to_owned);
    Ok(Room {
        used: field("cursor_used"),
        next: field("cursor_next"),
        records: stream
            .get("records")
            .and_then(Value::as_u64)
            .with_context(|| format!("no record count for {id} in {manifest}"))?,
    })
}

fn manifests(data: &Path) -> Result<Vec<Value>> {
    published_manifests(data)?
        .iter()
        .map(|path| -> Result<Value> { Ok(serde_json::from_slice(&std::fs::read(path)?)?) })
        .collect()
}

/// The fetch's `ctx fetch: rewind:` lines.
fn rewind_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("ctx fetch: rewind:"))
        .map(str::to_owned)
        .collect()
}

fn assert_ok(output: &Output) {
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Asserts that `lines` is one rewind line, of `stream` from `from`.
fn assert_rewound(lines: &[String], stream: &str, from: DateTime<Utc>) -> Result<()> {
    let [line] = lines else {
        bail!("{lines:?} is not one rewind line");
    };
    let start = format!(
        "ctx fetch: rewind: source matrix stream {stream} reads from {} in place of the cursor window ",
        rfc3339(from)
    );
    assert!(line.starts_with(&start), "{line}");
    Ok(())
}

/// Two entries, added one at a time as a backfill adds its slices: each moves only its own
/// room's cursor, once, and stores nothing its room delivered before; the first stays spent once
/// the second is added. Control: the room no entry names yet reads on from its own cursor in the
/// same fetch.
#[test]
fn each_rewind_reads_its_own_room_from_its_time_once() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let ends = [40, 30, 20, 10].map(|minutes| now - Duration::minutes(minutes));
    let [first_end, second_end, third_end, fourth_end] = ends;
    let from = first_end - Duration::minutes(90);
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind")?;
    let tree = tree_with(&root, &server, "")?;

    let first = fetch(&root, &tree, first_end)?;
    tree_with(&root, &server, &entry(FAMILY, from, second_end))?;
    let second = fetch(&root, &tree, second_end)?;
    // A later slice adds the bank room; the family room's entry stays, spent.
    tree_with(
        &root,
        &server,
        &format!(
            "{}{}",
            entry(FAMILY, from, second_end),
            entry(BANK, from, third_end)
        ),
    )?;
    let third = fetch(&root, &tree, third_end)?;
    let fourth = fetch(&root, &tree, fourth_end)?;
    let windows = manifests(&root.join("data"));
    remove(&root)?;

    for output in [&first, &second, &third, &fourth] {
        assert_ok(output);
    }
    let windows = windows?;
    let [w1, w2, w3, w4] = windows.as_slice() else {
        bail!("{} windows were published, not four", windows.len());
    };
    let (family1, bank1) = (room(w1, FAMILY)?, room(w1, BANK)?);
    assert_eq!((family1.used.as_deref(), family1.records), (None, 1));
    assert_eq!((bank1.used.as_deref(), bank1.records), (None, 1));

    // The second fetch reads the family room from the rewind's time: it reads its message
    // again, which is not new, so the window holds no record of it.
    let (family2, bank2) = (room(w2, FAMILY)?, room(w2, BANK)?);
    assert_eq!(family2.used, Some(handed(from, family1.next.as_deref())));
    assert_eq!(
        family2.records, 0,
        "the family room's message was stored twice"
    );
    assert_eq!(
        bank2.used, bank1.next,
        "the bank room was moved by another room's entry"
    );
    let repeated = w2.get("warnings").map(Value::to_string).unwrap_or_default();
    assert!(
        repeated.contains(&format!(
            "source matrix stream {FAMILY}: 1 message(s) were delivered again unchanged"
        )),
        "the family room was not read again: {repeated}"
    );
    assert_rewound(&rewind_lines(&second), FAMILY, from)?;

    let (family3, bank3) = (room(w3, FAMILY)?, room(w3, BANK)?);
    assert_eq!(
        family3.used, family2.next,
        "the spent entry rewound the family room again"
    );
    assert_eq!(bank3.used, Some(handed(from, bank2.next.as_deref())));
    assert_eq!(bank3.records, 0, "the bank room's message was stored twice");
    assert_rewound(&rewind_lines(&third), BANK, from)?;

    // Both entries are spent: each room reads on from the cursor the fetch before stored.
    assert_eq!(room(w4, FAMILY)?.used, family3.next);
    assert_eq!(room(w4, BANK)?.used, bank3.next);
    assert_eq!(rewind_lines(&first), Vec::<String>::new());
    assert_eq!(rewind_lines(&fourth), Vec::<String>::new());
    Ok(())
}

/// What happens to the family room's rewind over four fetches, with `between` run on the data
/// directory after the second fetch, the one that applies it: each fetch's output, the family
/// room's entry in each window, and the record the second fetch wrote.
struct Run {
    outputs: [Output; 4],
    family: [Room; 4],
    record: Value,
    second_window: String,
    from: DateTime<Utc>,
}

fn run(label: &str, at_offset: Duration, between: impl Fn(&Path) -> Result<()>) -> Result<Run> {
    let now = Utc::now().trunc_subsecs(0);
    let [first_end, second_end, third_end, fourth_end] =
        [50, 40, 30, 20].map(|minutes| now - Duration::minutes(minutes));
    let from = first_end - Duration::minutes(90);
    let server = two_rooms(first_end)?;
    let root = scratch(label)?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    tree_with(&root, &server, &entry(FAMILY, from, second_end + at_offset))?;
    let before = std::fs::read(data.join("cursors.json"))?;
    let second = fetch(&root, &tree, second_end)?;
    let record = std::fs::read(data.join("rewinds.json"));
    // The cursors as they were before the second fetch, for `between` to put back.
    std::fs::write(root.join("cursors-before.json"), &before)?;
    between(&root)?;
    let third = fetch(&root, &tree, third_end)?;
    let fourth = fetch(&root, &tree, fourth_end)?;
    let windows = manifests(&data);
    let names = published_manifests(&data);
    remove(&root)?;

    let outputs = [first, second, third, fourth];
    for output in &outputs {
        assert_ok(output);
    }
    let windows = windows?;
    let [w1, w2, w3, w4] = windows.as_slice() else {
        bail!("{} windows were published, not four", windows.len());
    };
    let family = [
        room(w1, FAMILY)?,
        room(w2, FAMILY)?,
        room(w3, FAMILY)?,
        room(w4, FAMILY)?,
    ];
    let second_window = names?
        .get(1)
        .and_then(|manifest| manifest.parent())
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .context("no second window")?;
    Ok(Run {
        outputs,
        family,
        record: serde_json::from_slice(&record?)?,
        second_window,
        from,
    })
}

impl Run {
    /// Asserts that the second fetch applied the rewind and recorded it with its own window.
    fn assert_applied_by_the_second(&self) -> Result<()> {
        assert_rewound(&rewind_lines(&self.outputs[1]), FAMILY, self.from)?;
        assert_eq!(
            self.family[1].used,
            Some(handed(self.from, self.family[0].next.as_deref()))
        );
        assert_eq!(
            self.record
                .pointer("/applied/0/window")
                .and_then(Value::as_str),
            Some(self.second_window.as_str()),
            "the record does not name the window that applied the rewind: {}",
            self.record
        );
        assert_eq!(
            self.record
                .pointer("/applied/0/stream")
                .and_then(Value::as_str),
            Some(FAMILY)
        );
        Ok(())
    }

    /// Asserts that the third fetch applied the rewind again and stored nothing twice, and the
    /// fourth read on from the cursor the third stored.
    fn assert_applied_again_by_the_third(&self) -> Result<()> {
        assert_rewound(&rewind_lines(&self.outputs[2]), FAMILY, self.from)?;
        assert_kept_event(self.family[2].used.as_deref(), self.from);
        assert_eq!(
            self.family[2].records, 0,
            "the family room's message was stored twice"
        );
        assert_eq!(rewind_lines(&self.outputs[3]), Vec::<String>::new());
        assert_eq!(self.family[3].used, self.family[2].next);
        Ok(())
    }
}

/// Control for the two below: with nothing between them, the third fetch reads on from the
/// cursor the second stored.
#[test]
fn a_recorded_rewind_whose_cursor_move_is_stored_applies_once() -> Result<()> {
    let run = run("cli-rewind-control", Duration::zero(), |_| Ok(()))?;
    run.assert_applied_by_the_second()?;
    assert_eq!(rewind_lines(&run.outputs[2]), Vec::<String>::new());
    assert_eq!(run.family[2].used, run.family[1].next);
    assert_eq!(rewind_lines(&run.outputs[3]), Vec::<String>::new());
    Ok(())
}

/// A fetch that stops after it wrote the record and before it moved the cursors leaves the
/// record and the cursors as they were before it: the third fetch here finds them so. The
/// record names a later window than the one that set the room's cursor, so the rewind did not
/// take and applies again, once, and the store keeps nothing twice.
#[test]
fn a_fetch_stopped_between_the_record_and_the_cursor_move_applies_the_rewind_again() -> Result<()> {
    let run = run("cli-rewind-stopped", Duration::zero(), |root| {
        std::fs::copy(
            root.join("cursors-before.json"),
            root.join("data/cursors.json"),
        )?;
        Ok(())
    })?;
    run.assert_applied_by_the_second()?;
    run.assert_applied_again_by_the_third()
}

/// A lost record — the data directory rebuilt from its windows and cursors, say — applies the
/// rewind once more: the stream is read again from `from`, and the store keeps nothing twice.
#[test]
fn a_lost_record_applies_the_rewind_once_more_and_stores_nothing_twice() -> Result<()> {
    let run = run("cli-rewind-lost", Duration::zero(), |root| {
        std::fs::remove_file(root.join("data/rewinds.json"))?;
        Ok(())
    })?;
    run.assert_applied_by_the_second()?;
    run.assert_applied_again_by_the_third()
}

/// A fetch given a window older than the one that set the room's cursor (`ctx fetch
/// --window-end <earlier>`) would read one run's worth from `from`, and then the cursor would
/// stay where the newer window left it, so the rest of the gap would never be read. Such a fetch
/// leaves the rewind waiting, unrecorded, and says so; the next fetch whose window is later
/// applies it. Control: that fetch rewinds the room from `from`.
#[test]
fn a_fetch_older_than_the_cursors_window_leaves_the_rewind_for_a_later_one() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let [older_end, first_end, last_end] =
        [30, 10, 5].map(|minutes| now - Duration::minutes(minutes));
    let from = first_end - Duration::hours(3);
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-older")?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    tree_with(
        &root,
        &server,
        &entry(FAMILY, from, older_end - Duration::minutes(10)),
    )?;
    let older = fetch(&root, &tree, older_end)?;
    let record_after_older = std::fs::read(data.join("rewinds.json")).ok();
    let last = fetch(&root, &tree, last_end)?;
    let windows = manifests(&data);
    remove(&root)?;

    for output in [&first, &older, &last] {
        assert_ok(output);
    }
    let said = rewind_lines(&older);
    let [line] = said.as_slice() else {
        bail!("the older fetch said {said:?}, not one rewind line");
    };
    assert!(
        line.starts_with(&format!(
            "ctx fetch: rewind: source matrix stream {FAMILY} waits: the window that set its cursor"
        )),
        "{line}"
    );
    assert!(
        record_after_older.is_none(),
        "the older fetch recorded a rewind it did not apply"
    );
    assert_rewound(&rewind_lines(&last), FAMILY, from)?;
    let windows = windows?;
    let newest = windows.last().context("no window")?;
    assert_kept_event(room(newest, FAMILY)?.used.as_deref(), from);
    Ok(())
}

/// A `from` later than where the room stands would step over the messages between: the fetch
/// does not rewind, says why, records nothing, and reads on from the room's cursor, so the
/// message sent between the stored cursor and `from` is stored. Control: so is the one after.
#[test]
fn a_from_later_than_the_rooms_position_is_not_applied() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(40), now - Duration::minutes(10));
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-later-from")?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    server.text(
        FAMILY,
        ALICE,
        (first_end + Duration::minutes(5)).timestamp_millis(),
        "Between",
    )?;
    server.text(
        FAMILY,
        ALICE,
        (first_end + Duration::minutes(15)).timestamp_millis(),
        "After",
    )?;
    let from = first_end + Duration::minutes(10);
    tree_with(
        &root,
        &server,
        &entry(FAMILY, from, first_end + Duration::minutes(12)),
    )?;
    let second = fetch(&root, &tree, second_end)?;
    let record = std::fs::read(data.join("rewinds.json")).ok();
    let windows = manifests(&data);
    remove(&root)?;

    assert_ok(&first);
    assert_ok(&second);
    let said = rewind_lines(&second);
    let [line] = said.as_slice() else {
        bail!("the second fetch said {said:?}, not one rewind line");
    };
    assert!(
        line.starts_with(&format!(
            "ctx fetch: rewind: source matrix stream {FAMILY} is not rewound: from {} is later than where it stands",
            rfc3339(from)
        )),
        "{line}"
    );
    assert!(
        record.is_none(),
        "a rewind that was not applied was recorded"
    );
    let windows = windows?;
    let [_, second_window] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    let family = room(second_window, FAMILY)?;
    assert!(
        !family
            .used
            .as_deref()
            .is_some_and(|used| used.contains(&rfc3339(from))),
        "{:?}",
        family.used
    );
    assert_eq!(family.records, 2, "Between and After were not both stored");
    Ok(())
}

/// A room with no cursor reads from its backfill start, so an entry whose `from` is later than
/// that start would step over what lies between: the account joined the room after the last
/// fetch, and the entry reads it from between its two messages. The fetch does not rewind, says
/// why, records nothing, and reads the room's backfill, so both messages are stored.
#[test]
fn a_from_later_than_a_new_rooms_backfill_start_is_not_applied() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(40), now - Duration::minutes(10));
    let server = homeserver()?;
    let root = scratch("cli-rewind-new-room")?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    server.room(BANK, Some("Bank"))?;
    server.member(BANK, ALICE, "Alice")?;
    server.text(
        BANK,
        ALICE,
        (first_end + Duration::minutes(5)).timestamp_millis(),
        "Early",
    )?;
    server.text(
        BANK,
        ALICE,
        (first_end + Duration::minutes(15)).timestamp_millis(),
        "Later",
    )?;
    let from = first_end + Duration::minutes(10);
    tree_with(
        &root,
        &server,
        &entry(BANK, from, first_end + Duration::minutes(12)),
    )?;
    let second = fetch(&root, &tree, second_end)?;
    let record = std::fs::read(data.join("rewinds.json")).ok();
    let windows = manifests(&data);
    remove(&root)?;

    assert_ok(&first);
    assert_ok(&second);
    let said = rewind_lines(&second);
    let [line] = said.as_slice() else {
        bail!("the second fetch said {said:?}, not one rewind line");
    };
    assert!(
        line.starts_with(&format!(
            "ctx fetch: rewind: source matrix stream {BANK} is not rewound: from {} is later than where it stands, {} (the start of its backfill, as it has no cursor)",
            rfc3339(from),
            rfc3339(second_end - Duration::hours(24))
        )),
        "{line}"
    );
    assert!(
        record.is_none(),
        "a rewind that was not applied was recorded"
    );
    let windows = windows?;
    let [_, second_window] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    assert_eq!(
        room(second_window, BANK)?.records,
        2,
        "Early and Later were not both stored"
    );
    Ok(())
}

/// A rewound room keeps the event its cursor named, as a Drive, Gmail or Calendar stream keeps
/// its token: every event placed after that one in the timeline is read, whatever its date. Here
/// a bridge delivers, after the stored event, one event dated before `from` and one dated after
/// it; the homeserver's first event at `from` is the late one placed last, so the read by time
/// alone would leave out the earlier-dated one. Both are stored.
#[test]
fn a_rewound_room_keeps_every_event_placed_after_its_cursors_event() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(20), now - Duration::minutes(10));
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-late-bridged")?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    server.text(
        FAMILY,
        BOB,
        (first_end - Duration::minutes(120)).timestamp_millis(),
        "Bridged late, dated before the rewind",
    )?;
    server.text(
        FAMILY,
        BOB,
        (first_end - Duration::minutes(75)).timestamp_millis(),
        "Bridged late, dated after the rewind",
    )?;
    let from = first_end - Duration::minutes(90);
    tree_with(&root, &server, &entry(FAMILY, from, second_end))?;
    let second = fetch(&root, &tree, second_end)?;
    let windows = manifests(&data);
    remove(&root)?;

    assert_ok(&first);
    assert_ok(&second);
    assert_rewound(&rewind_lines(&second), FAMILY, from)?;
    let windows = windows?;
    let [_, second_window] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    assert_eq!(
        room(second_window, FAMILY)?.records,
        2,
        "both late events were not stored: {second_window}"
    );
    Ok(())
}

/// A bridge batch longer than a page: after the stored event, a bridge delivers 150 events
/// dated before `from`, then one dated after it, which is the room's earliest event dated at or
/// after `from`. The rewound room reads on past the event its cursor kept, as a cursor naming it
/// does, so all 151 are stored.
#[test]
fn a_rewound_room_keeps_a_bridge_batch_longer_than_a_page() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(20), now - Duration::minutes(10));
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-bridge-batch")?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let first = fetch(&root, &tree, first_end)?;
    let old = (first_end - Duration::minutes(180)).timestamp_millis();
    for index in 0..150_i64 {
        server.text(FAMILY, BOB, old + index * 1000, &format!("Bridged {index}"))?;
    }
    server.text(
        FAMILY,
        BOB,
        (first_end - Duration::minutes(75)).timestamp_millis(),
        "Bridged after the rewind's time",
    )?;
    let from = first_end - Duration::minutes(90);
    tree_with(&root, &server, &entry(FAMILY, from, second_end))?;
    let second = fetch(&root, &tree, second_end)?;
    let windows = manifests(&data);
    remove(&root)?;

    assert_ok(&first);
    assert_ok(&second);
    assert_rewound(&rewind_lines(&second), FAMILY, from)?;
    let windows = windows?;
    let [_, second_window] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    assert_eq!(
        room(second_window, FAMILY)?.records,
        151,
        "the bridge batch was not stored whole"
    );
    Ok(())
}

/// What a rewind stores of a busy room: 2,100 messages dated after `from` and before the first
/// fetch's 24-hour backfill, placed before the event the cursor keeps. Returns how many records
/// of the room the fetches after the rewind stored, and every warning their windows carry.
fn busy_room_rewound(label: &str, timestamp_to_event: bool) -> Result<(u64, Vec<String>)> {
    let now = Utc::now().trunc_subsecs(0);
    let ends = [50, 40, 30, 20, 10].map(|minutes| now - Duration::minutes(minutes));
    let [first_end, ..] = ends;
    let server = homeserver()?;
    if !timestamp_to_event {
        server.without_timestamp_to_event()?;
    }
    let busy = (first_end - Duration::hours(30)).timestamp_millis();
    for index in 0..2100_i64 {
        server.text(FAMILY, ALICE, busy + index * 1000, &format!("Busy {index}"))?;
    }
    server.text(
        FAMILY,
        ALICE,
        (first_end - Duration::minutes(60)).timestamp_millis(),
        "Family news",
    )?;
    let root = scratch(label)?;
    let tree = tree_with(&root, &server, "")?;
    let data = root.join("data");

    let mut outputs = vec![fetch(&root, &tree, first_end)?];
    let from = first_end - Duration::hours(31);
    tree_with(&root, &server, &entry(FAMILY, from, ends[1]))?;
    for end in &ends[1..] {
        outputs.push(fetch(&root, &tree, *end)?);
    }
    let windows = manifests(&data);
    remove(&root)?;

    for output in &outputs {
        assert_ok(output);
    }
    let rewinding = outputs.get(1).context("no fetch after the rewind")?;
    assert_rewound(&rewind_lines(rewinding), FAMILY, from)?;
    let windows = windows?;
    let mut stored = 0;
    let mut warnings = Vec::new();
    for window in windows.iter().skip(1) {
        stored += room(window, FAMILY)?.records;
        if let Some(said) = window.get("warnings").and_then(Value::as_array) {
            warnings.extend(said.iter().map(Value::to_string));
        }
    }
    Ok((stored, warnings))
}

/// A busy room whose gap is longer than the read back from the kept event reaches, on a
/// homeserver with `/timestamp_to_event`: the room is read forward from `from` instead, across
/// runs, so all 2,100 messages are stored and no window says a span was left unread.
#[test]
fn a_rewound_busy_room_is_read_whole_from_its_time() -> Result<()> {
    let (stored, warnings) = busy_room_rewound("cli-rewind-busy", true)?;
    assert_eq!(stored, 2100, "{warnings:?}");
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("pages back from where")),
        "{warnings:?}"
    );
    Ok(())
}

/// Control, and the documented limit of a homeserver without `/timestamp_to_event`: the read
/// back from the kept event stops at 20 pages of 100, so 2,000 of the 2,100 are stored and a
/// window names the span left unread.
#[test]
fn a_rewound_busy_room_without_timestamp_to_event_reads_twenty_pages_back() -> Result<()> {
    let (stored, warnings) = busy_room_rewound("cli-rewind-busy-no-ts", false)?;
    assert_eq!(stored, 2000, "{warnings:?}");
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("20 pages back from where this room's read starts")),
        "{warnings:?}"
    );
    Ok(())
}

/// An entry that reaches the fetch job after its `at` — a held change merged late, after
/// fetches moved the room's cursor past `at` — still applies, once.
#[test]
fn a_rewind_merged_after_its_at_still_applies_once() -> Result<()> {
    // The entry's `at` is before the first fetch's window end, so the first fetch, which ran
    // before the entry existed, moved the room's cursor past it.
    let run = run("cli-rewind-late", Duration::minutes(-15), |_| Ok(()))?;
    run.assert_applied_by_the_second()?;
    assert_eq!(rewind_lines(&run.outputs[2]), Vec::<String>::new());
    assert_eq!(rewind_lines(&run.outputs[3]), Vec::<String>::new());
    Ok(())
}

/// An entry that names a stream its source cannot read stops the fetch as the tree loads,
/// naming the entry, before any source runs: no window is written and no cursor moves.
#[test]
fn a_malformed_rewind_stops_the_fetch_naming_it_and_moves_no_cursor() -> Result<()> {
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(20), now - Duration::minutes(10));
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-malformed")?;
    let tree = tree_with(&root, &server, "")?;

    let first = fetch(&root, &tree, first_end)?;
    let before = std::fs::read(root.join("data/cursors.json"));
    tree_with(
        &root,
        &server,
        &entry(
            "#family:example.org",
            first_end - Duration::hours(2),
            second_end,
        ),
    )?;
    let second = fetch(&root, &tree, second_end)?;
    let after = std::fs::read(root.join("data/cursors.json"));
    let windows = published_manifests(&root.join("data"));
    remove(&root)?;

    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert_eq!(second.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains(
            "ingest.rewind entry 1 (source matrix, stream #family:example.org): a matrix source's streams are room ids"
        ),
        "{stderr}"
    );
    assert_eq!(before?, after?, "the refused fetch moved a cursor");
    assert_eq!(windows?.len(), 1, "the refused fetch wrote a window");
    Ok(())
}

/// A fetch that finds the fetch lease held elsewhere stops before it reads a cursor, so it
/// rewinds nothing and moves nothing. Control: once the lease is free, the same configuration
/// rewinds the room.
#[test]
fn no_rewind_applies_without_the_fetch_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let now = Utc::now().trunc_subsecs(0);
    let (first_end, second_end) = (now - Duration::minutes(20), now - Duration::minutes(10));
    let from = first_end - Duration::minutes(90);
    let server = two_rooms(first_end)?;
    let root = scratch("cli-rewind-lease")?;
    let tree = tree_with(&root, &server, "")?;
    let first = fetch(&root, &tree, first_end)?;
    tree_with(&root, &server, &entry(FAMILY, from, second_end))?;

    let metadata = FakeHttp::start()?;
    metadata.json(
        "/computeMetadata/v1/instance/service-accounts/default/token",
        200,
        &json!({ "access_token": "ya29.lease", "expires_in": 3599 }).to_string(),
    )?;
    let storage = Arc::new(FakeGcs::start()?);
    std::env::set_var("GCE_METADATA_HOST", metadata.address().to_string());
    std::env::set_var("CTX_STORAGE_URL", storage.url());
    let leased = |root: &Path, tree: &Path| -> Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(tree)
            .args(["fetch", "--window-end", &rfc3339(second_end)])
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", root.join("data"))
            .env("CTX_CREDENTIAL_MATRIX", crate::support::fake_matrix::TOKEN)
            .env("CTX_LEASE_BUCKET", "ctx-leases")
            .env("GCE_METADATA_HOST", metadata.address().to_string())
            .env("CTX_STORAGE_URL", storage.url())
            .env_remove("CTX_CREDENTIAL_MATRIX_FILE")
            .env_remove("CTX_SECRET_MATRIX")
            .env_remove("CTX_SERVER")
            .env_remove("CTX_EXCLUDE")
            .output()
            .context("running ctx fetch")
    };
    let holder = Lease::acquire("ctx-leases", "fetch", "fetch@another-machine")?;
    let before = std::fs::read(root.join("data/cursors.json"));
    let refused = leased(&root, &tree)?;
    let after = std::fs::read(root.join("data/cursors.json"));
    holder.release()?;
    let freed = leased(&root, &tree)?;
    let windows = manifests(&root.join("data"));
    remove(&root)?;

    assert_ok(&first);
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        !refused.status.success(),
        "the fetch ran while another held the lease: {stderr}"
    );
    assert!(stderr.contains("fetch@another-machine"), "{stderr}");
    assert_eq!(rewind_lines(&refused), Vec::<String>::new());
    assert_eq!(before?, after?, "the refused fetch moved a cursor");

    assert_ok(&freed);
    assert_rewound(&rewind_lines(&freed), FAMILY, from)?;
    let windows = windows?;
    let [_, second] = windows.as_slice() else {
        bail!("{} windows were published, not two", windows.len());
    };
    assert_kept_event(room(second, FAMILY)?.used.as_deref(), from);
    Ok(())
}
