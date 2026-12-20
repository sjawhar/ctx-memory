//! `Store::rebuild` must keep a bounded number of records in memory.
//!
//! The rebuild reads every completed window of a share. A share grows one window at a time and
//! never discards one, so a rebuild that holds all of the windows at the same time grows with
//! the age of the share. This test measures the memory of two rebuilds of the same shape. The
//! second share holds four times the windows of the first. Each window holds the same number
//! of records. If the rebuild holds a fixed number of windows at a time, as its read-ahead
//! does (at most eight windows, or 64 MiB of records.jsonl, read at one time, the one it stores
//! included, and only that one parsed), the two peaks are near each other. If the rebuild holds
//! all of the windows, the second peak is near four times the first.
//!
//! # How the measurement works
//!
//! This file declares its own `#[global_allocator]`. The allocator counts the live bytes of
//! Rust's heap and keeps the highest count it saw. A `#[global_allocator]` applies to one test
//! binary, so this counter reaches no other test and no part of the shipped program. Each test
//! in this file holds [`ONE_AT_A_TIME`] while it runs, so no other test thread adds to the count.
//!
//! The index is a SQLite database, and the bundled SQLite allocates through C and not through
//! Rust's allocator. The counter therefore does not see the pages of the index. It sees the
//! records that the rebuild holds in Rust memory, which is the quantity this test is about.
//!
//! # The numbers
//!
//! The counts are 20 windows against 80 windows, and 50 records in each window. The larger
//! share holds 4000 records, enough that a rebuild which keeps every window of it stands
//! megabytes above the smaller share's rebuild, and the whole test writes the windows and
//! rebuilds three times in about 2 seconds. The allowance is 262144 bytes (256 KiB).
//!
//! Measured on 2026-11-10, the rebuild that read one window at a time gave peaks of 58759 and
//! 79218 bytes. The rebuild that held every window at the same time gave 641211 and 2503992
//! bytes on the same day. That difference is 1862781 bytes, which is 7.1 times the allowance,
//! so this test fails for that rebuild by a wide margin.
//!
//! Measured on 2026-12-19, the rebuild that reads at most eight windows ahead as their files'
//! bytes, and parses one at a time, gave 251363 and 271342 bytes: a difference of 19979 bytes,
//! 8 percent of the allowance. Earlier that day, a rebuild that read windows ahead parsed, with
//! no limit on how far, gave 666779 and 2522447 bytes, 7.1 times the allowance apart, and this
//! test failed for it.
//!
//! # Large windows
//!
//! A second test rebuilds a share of windows over 8 MiB each, so the read-ahead's byte limit,
//! 64 MiB of `records.jsonl`, binds before its limit of eight windows. A window's records
//! parsed take several times the bytes of its file, so the rebuild must hold the windows it
//! reads ahead as their files' bytes, and parse one at a time: its peak must stay within the
//! byte limit and two parsed windows, measured on the same share.

use std::alloc::{GlobalAlloc, Layout, System};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use anyhow::{Context as _, Result};
use chrono::{DateTime, TimeZone as _, Utc};
use ctx_memory::config::{DataDir, StateDir};
use ctx_memory::record::Record;
use ctx_memory::store::Store;
use ctx_memory::windows::{self, Manifest, SourcedRecord, Status};

/// Taken by each test for as long as it measures.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The live bytes of Rust's heap now.
static LIVE: AtomicUsize = AtomicUsize::new(0);
/// The highest value of `LIVE` since the last write to this counter.
static PEAK: AtomicUsize = AtomicUsize::new(0);

/// The system allocator, with a counter of the live bytes and of the highest live bytes.
struct Counting;

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// Adds one allocation to the live bytes and lifts the peak to the new total.
fn added(size: usize) {
    let live = LIVE.fetch_add(size, Ordering::Relaxed).saturating_add(size);
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every method gives the pointer, the layout and the size to the system allocator
// unchanged, and only adds counters around it. The counters allocate nothing themselves.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc(layout);
        if !pointer.is_null() {
            added(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let pointer = System.alloc_zeroed(layout);
        if !pointer.is_null() {
            added(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(pointer, layout);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = System.realloc(pointer, layout, new_size);
        if !moved.is_null() {
            LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
            added(new_size);
        }
        moved
    }
}

/// How many more bytes than the smaller share's rebuild the larger share's rebuild may hold.
const ALLOWANCE: usize = 262_144;

/// The number of windows of the smaller share.
const FEW_WINDOWS: usize = 20;

/// The number of windows of the larger share.
const MANY_WINDOWS: usize = 80;

/// The number of records in each window of both shares.
const RECORDS_PER_WINDOW: usize = 50;

/// The text of each record. A message of this length makes the difference between the two
/// peaks large enough to read, and keeps the files small enough to write in a moment.
const TEXT: &str = "The fetch job read this message from the channel and wrote it into the \
     window, with the author, the time and the thread it belongs to. The index keeps one row \
     for each version of it that a fetch returned.";

fn scratch(label: &str) -> Result<PathBuf> {
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-rebuild-bounded-{label}-{}",
        std::process::id()
    ));
    if root.exists() {
        fs::remove_dir_all(&root).with_context(|| format!("removing {}", root.display()))?;
    }
    fs::create_dir_all(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(root: &Path) -> Result<()> {
    fs::remove_dir_all(root).with_context(|| format!("removing {}", root.display()))
}

/// The time of window `index`, which is also the time of every record in it.
fn at(index: usize) -> Result<DateTime<Utc>> {
    let minute = u32::try_from(index / 60).context("the window index fits in a minute")?;
    let second = u32::try_from(index % 60).context("the window index fits in a second")?;
    Utc.with_ymd_and_hms(2026, 10, 25, 12, minute, second)
        .single()
        .context("the window time is a real time")
}

/// Writes `windows` completed windows under `data`, each with `records` records.
fn share(data: &DataDir, windows: usize, records: usize) -> Result<()> {
    for index in 0..windows {
        let generated_at = at(index)?;
        let id = format!("{}-0000", generated_at.format("%Y%m%dT%H%M%SZ"));
        let dir = data.windows().join(&id);
        fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
        let manifest = Manifest {
            version: 1,
            window: id.clone(),
            generated_at,
            window_end: generated_at,
            sources: BTreeMap::new(),
            warnings: Vec::new(),
            exit_status: Status::Ok,
            replay_of: None,
            replay_cohort: None,
        };
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&manifest).context("serializing the test manifest")?,
        )
        .with_context(|| format!("writing the manifest of {id}"))?;
        let mut jsonl = String::new();
        for number in 0..records {
            let sourced = SourcedRecord {
                source: "slack".to_owned(),
                record: Record {
                    pointer: format!("slack:C0EXAMPLE01/{index}.{number}"),
                    stream: "C0EXAMPLE01".to_owned(),
                    ts: generated_at,
                    label: None,
                    author: Some("Bob".to_owned()),
                    author_id: None,
                    thread: None,
                    title: None,
                    url: None,
                    text: format!("{TEXT} ({index}.{number})"),
                    aliases: Vec::new(),
                    context: false,
                    raw: serde_json::Value::Null,
                },
            };
            jsonl.push_str(&serde_json::to_string(&sourced).context("serializing a test record")?);
            jsonl.push('\n');
        }
        fs::write(dir.join("records.jsonl"), jsonl)
            .with_context(|| format!("writing the records of {id}"))?;
        fs::write(dir.join("rendered.md"), "# window\n")
            .with_context(|| format!("writing the rendering of {id}"))?;
    }
    Ok(())
}

/// Rebuilds the index of a share of `windows` windows, and returns the highest live bytes of
/// Rust's heap during that rebuild, above the live bytes it started from.
fn peak_of_rebuild(label: &str, windows: usize, records: usize) -> Result<usize> {
    let root = scratch(label)?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    share(&data, windows, records)?;

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let store = Store::rebuild(&data, &state, &ctx_memory::store::Keep::everything())
        .context("rebuilding the index")?;
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(store);

    remove_scratch(&root)?;
    Ok(peak)
}

/// The memory of a rebuild must not grow with the number of windows on the share.
#[test]
fn rebuild_holds_a_bounded_number_of_records() -> Result<()> {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let started = Instant::now();
    // One small rebuild first, so that the one-time allocations of SQLite and of the JSON
    // reader belong to neither of the two measurements.
    peak_of_rebuild("warm-up", 1, 1)?;

    let few = peak_of_rebuild("few", FEW_WINDOWS, RECORDS_PER_WINDOW)?;
    let many = peak_of_rebuild("many", MANY_WINDOWS, RECORDS_PER_WINDOW)?;
    let hundredths = many.saturating_mul(100) / few.max(1);
    println!(
        "{FEW_WINDOWS} windows: {few} bytes; {MANY_WINDOWS} windows: {many} bytes; \
         ratio {}.{:02}; {RECORDS_PER_WINDOW} records in each window; \
         allowance {ALLOWANCE} bytes; {:.1} s",
        hundredths / 100,
        hundredths % 100,
        started.elapsed().as_secs_f64()
    );

    assert!(
        many <= few.saturating_add(ALLOWANCE),
        "a rebuild of {MANY_WINDOWS} windows held {many} bytes, and one of {FEW_WINDOWS} \
         windows of the same shape held {few} bytes: {}.{:02} times as much, over the \
         allowance of {ALLOWANCE} bytes. Each window holds {RECORDS_PER_WINDOW} records. \
         The rebuild holds every window of the share at the same time, so its memory grows \
         with the share.",
        hundredths / 100,
        hundredths % 100,
    );
    Ok(())
}

/// The byte limit of the rebuild's read-ahead, `REPLAY_AHEAD_BYTES` in `src/store.rs`.
const AHEAD_BYTES: usize = 64 << 20;

/// The least size of each window's `records.jsonl` in the large share: over an eighth of
/// [`AHEAD_BYTES`], so seven windows fill the byte limit before eight windows fill the other.
const LARGE_WINDOW_BYTES: usize = 9 << 20;

/// The number of windows of the large share: more than the read-ahead holds.
const LARGE_WINDOWS: usize = 9;

/// Writes `windows` completed windows under `data`, each with records shaped like Slack
/// messages, whose raw payloads hold many small values, until its `records.jsonl` holds at
/// least `bytes` bytes.
fn large_share(data: &DataDir, windows: usize, bytes: usize) -> Result<()> {
    share(data, windows, 0)?;
    let words = (0..24)
        .map(|word| serde_json::json!({ "type": "text", "text": format!("word{word}") }))
        .collect::<Vec<_>>();
    for index in 0..windows {
        let generated_at = at(index)?;
        let id = format!("{}-0000", generated_at.format("%Y%m%dT%H%M%SZ"));
        let mut jsonl = String::new();
        let mut number = 0;
        while jsonl.len() < bytes {
            let raw = serde_json::json!({
                "type": "message",
                "user": "U0EXAMPLE1",
                "ts": format!("1761393600.{number:06}"),
                "text": TEXT,
                "blocks": [{
                    "type": "rich_text",
                    "elements": [{ "type": "rich_text_section", "elements": words }],
                }],
                "reactions": [{ "name": "eyes", "users": ["U0EXAMPLE2", "U0EXAMPLE3"], "count": 2 }],
            });
            let sourced = SourcedRecord {
                source: "slack".to_owned(),
                record: Record {
                    pointer: format!("slack:C0EXAMPLE01/{index}.{number}"),
                    stream: "C0EXAMPLE01".to_owned(),
                    ts: generated_at,
                    label: None,
                    author: Some("Bob".to_owned()),
                    author_id: Some("U0EXAMPLE1".to_owned()),
                    thread: None,
                    title: None,
                    url: None,
                    text: TEXT.to_owned(),
                    aliases: Vec::new(),
                    context: false,
                    raw,
                },
            };
            jsonl.push_str(&serde_json::to_string(&sourced).context("serializing a test record")?);
            jsonl.push('\n');
            number += 1;
        }
        let dir = data.windows().join(&id);
        fs::write(dir.join("records.jsonl"), jsonl)
            .with_context(|| format!("writing the records of {id}"))?;
    }
    Ok(())
}

/// A rebuild of windows over 8 MiB each holds at most the read-ahead's byte limit of files
/// read ahead, beside the window it stores parsed: its peak stays within the byte limit and two
/// parsed windows, where a parsed window is what reading one window's records holds.
#[test]
fn a_rebuild_of_large_windows_holds_its_byte_limit_and_one_parsed_window() -> Result<()> {
    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let started = Instant::now();
    peak_of_rebuild("large-warm-up", 1, 1)?;
    let root = scratch("large")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    large_share(&data, LARGE_WINDOWS, LARGE_WINDOW_BYTES)?;
    let first = windows::after(&data.windows(), None)?
        .into_iter()
        .next()
        .context("the large share has a window")?;

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let parsed = first.records_by_source()?;
    let one_parsed = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(parsed);

    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let store = Store::rebuild(&data, &state, &ctx_memory::store::Keep::everything())
        .context("rebuilding the large share")?;
    let rebuild = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(store);
    remove_scratch(&root)?;

    let bound = AHEAD_BYTES.saturating_add(one_parsed.saturating_mul(2));
    println!(
        "{LARGE_WINDOWS} windows of {LARGE_WINDOW_BYTES} bytes or more: one window parsed \
         {one_parsed} bytes; the rebuild {rebuild} bytes; bound {bound} bytes; {:.1} s",
        started.elapsed().as_secs_f64()
    );
    assert!(
        one_parsed > LARGE_WINDOW_BYTES,
        "one window parsed held {one_parsed} bytes, no more than its file"
    );
    assert!(
        rebuild <= bound,
        "a rebuild of {LARGE_WINDOWS} windows of {LARGE_WINDOW_BYTES} bytes or more held \
         {rebuild} bytes, over the byte limit of {AHEAD_BYTES} bytes and two parsed windows of \
         {one_parsed} bytes each: it holds the windows it reads ahead parsed."
    );
    Ok(())
}

/// Writes one large, unrelated JSONL record without retaining its raw payload in the fixture.
fn large_unrelated_record(file: &mut impl std::io::Write, pointer: &str) -> Result<()> {
    write!(
        file,
        "{{\"source\":\"slack\",\"record\":{{\"pointer\":\"{pointer}\",\"stream\":\"C0EXAMPLE01\",\"ts\":\"2026-10-25T12:00:00Z\",\"text\":\"unrelated\",\"raw\":{{\"items\":["
    )?;
    for number in 0..70_000 {
        if number != 0 {
            write!(file, ",")?;
        }
        write!(
            file,
            "{{\"kind\":\"word\",\"text\":\"payload\",\"nested\":{{\"index\":{number},\"flag\":true}}}}"
        )?;
    }
    writeln!(file, "]}}}}}}")?;
    Ok(())
}

/// How many versions of `pointer` the index in `state` holds in `table`, `record` or `dropped`.
fn versions_in(state: &StateDir, table: &str, pointer: &str) -> Result<i64> {
    Ok(rusqlite::Connection::open(state.store())?.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE pointer = ?1"),
        [pointer],
        |row| row.get(0),
    )?)
}

/// The state of an index built under `keep` from a copy of `window` alone, under `root`: the
/// premise of a promotion test, what that window notes before a later one holds it whole.
fn built_from_alone(
    root: &Path,
    window: &Path,
    keep: &ctx_memory::store::Keep<'_>,
) -> Result<StateDir> {
    let alone = DataDir::new(root.join("alone"));
    let copy = alone
        .windows()
        .join(window.file_name().context("the window's name")?);
    fs::create_dir_all(&copy)?;
    for name in ["manifest.json", "records.jsonl", "rendered.md"] {
        fs::copy(window.join(name), copy.join(name))?;
    }
    let state = StateDir::new(root.join("alone-state"));
    drop(Store::rebuild(&alone, &state, keep)?);
    Ok(state)
}

/// A large unrelated record in an older window is not materialized beside the current parsed
/// window just to promote one small noted message. The two windows themselves are real files.
#[test]
fn promotion_does_not_materialize_an_unrelated_large_record() -> Result<()> {
    use ctx_memory::config::TreeConfig;
    use ctx_memory::eligibility::Eligibility;
    use ctx_memory::store::Keep;
    use std::io::Write as _;

    let _one_at_a_time = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    peak_of_rebuild("promotion-warm-up", 1, 1)?;
    let root = scratch("promotion-unrelated-large")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    share(&data, 2, 0)?;
    let windows = windows::after(&data.windows(), None)?;
    let first = windows.first().context("first window")?;
    let second = windows.get(1).context("second window")?;
    let mut bot = Record {
        pointer: "github:example-org/tasks#7/comment/13".to_owned(),
        stream: "github:example-org/tasks".to_owned(),
        ts: at(0)?,
        label: Some("comment".to_owned()),
        author: Some("ci[bot]".to_owned()),
        author_id: None,
        thread: None,
        title: None,
        url: None,
        text: "the bot message".to_owned(),
        aliases: Vec::new(),
        context: false,
        raw: serde_json::Value::Null,
    };
    for (window, context) in [(first, false), (second, true)] {
        let path = window.dir.join("records.jsonl");
        let mut file = std::io::BufWriter::new(fs::File::create(&path)?);
        large_unrelated_record(&mut file, &format!("slack:C0EXAMPLE01/{context}"))?;
        bot.context = context;
        serde_json::to_writer(
            &mut file,
            &SourcedRecord {
                source: "slack".to_owned(),
                record: bot.clone(),
            },
        )?;
        writeln!(file)?;
        file.flush()?;
    }

    let raw_bytes = fs::metadata(first.dir.join("records.jsonl"))?.len()
        + fs::metadata(second.dir.join("records.jsonl"))?.len();
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let parsed = first.records_by_source()?;
    let one_parsed = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(parsed);
    let config: TreeConfig = toml::from_str(
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
    )?;
    let keep = Keep::with(
        Eligibility::configured(&config)?,
        std::collections::BTreeSet::new(),
    );
    // The first window alone, built under the same rule, notes the bot's message: the premise
    // of the promotion the second window's context copy makes.
    let noted_first = versions_in(
        &built_from_alone(&root, &first.dir, &keep)?,
        "dropped",
        &bot.pointer,
    )?;
    let before = LIVE.load(Ordering::Relaxed);
    PEAK.store(before, Ordering::Relaxed);
    let rebuilt = Store::rebuild(&data, &state, &keep)?;
    let peak = PEAK.load(Ordering::Relaxed).saturating_sub(before);
    drop(rebuilt);
    let promoted = (
        versions_in(&state, "dropped", &bot.pointer)?,
        versions_in(&state, "record", &bot.pointer)? > 0,
    );
    remove_scratch(&root)?;

    assert_eq!(
        noted_first, 1,
        "control: the first window notes the bot's message"
    );
    assert_eq!(
        promoted,
        (0, true),
        "the second window holds the message whole"
    );

    let raw = usize::try_from(raw_bytes)?;
    let bound = one_parsed + raw + one_parsed / 2 + (4 << 20);
    println!("one parsed={one_parsed} bytes, two raw={raw} bytes, promotion peak={peak} bytes, bound={bound} bytes");
    assert!(
        one_parsed / 2 > raw + (4 << 20),
        "control: the slack in the bound, {} bytes, must be smaller than the {one_parsed} bytes \
         a second parsed copy of the record would add",
        raw + one_parsed / 2 + (4 << 20)
    );
    assert!(
        peak <= bound,
        "promotion materialized the unrelated older record"
    );
    Ok(())
}
