//! Tests of how a rebuild holds whole a message the index noted: within the read-ahead byte
//! limit, without parsing an older window whole, and one older body at a time.

use std::path::Path;

use anyhow::Result;

use super::{at, pointer, record, remove_scratch, scratch, window};
use crate::config::{DataDir, StateDir};
use crate::record::Record;
use crate::store::{Keep, Store};

/// Whether an index built under `keep` from one window holding only `records` notes `pointer`:
/// the premise of a promotion test, that the window notes the message a later record holds
/// whole. It is built under `root` beside the test's own share, which it does not touch.
fn noted_in_a_window_alone(
    root: &Path,
    records: &[Record],
    keep: &Keep<'_>,
    pointer: &str,
) -> Result<bool> {
    let data = DataDir::new(root.join("alone"));
    window(&data, "20261025T090000Z-0000", at(9), records)?;
    let store = Store::load(&data, &StateDir::new(root.join("alone-state")), keep)?;
    Ok(store.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM dropped WHERE pointer = ?1)",
        [pointer],
        |row| row.get(0),
    )?)
}

/// Promoting a noted message through a context copy must not parse the older window whole while
/// the current window is parsed. The control performs a grouped parse and verifies the probe.
#[test]
fn ruled_rebuild_promotes_a_note_without_parsing_its_large_old_window() -> Result<()> {
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::windows::read_probe::{reads_of, FULL_RECORDS};

    let root = scratch("ruled-promotion-window")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    let pointer_text = "github:example-org/tasks#7/comment/13";
    let mut bot = record(pointer_text, "the original bot message");
    bot.author = Some("ci[bot]".to_owned());
    bot.label = Some("comment".to_owned());
    bot.stream = "github:example-org/tasks".to_owned();

    let mut backfill = vec![bot.clone()];
    for number in 0..1_200 {
        let mut filler = record(
            &format!("slack:C0EXAMPLE01/{number}"),
            &"a larger backfill record ".repeat(100),
        );
        filler.raw = serde_json::json!({ "blocks": vec!["word"; 30] });
        backfill.push(filler);
    }
    let old_id = "20261025T100000Z-0000";
    let new_id = "20261025T110000Z-0000";
    window(&data, old_id, at(10), &backfill)?;
    drop(backfill);
    let old_bot = bot.clone();
    bot.context = true;
    window(&data, new_id, at(11), std::slice::from_ref(&bot))?;

    let old = crate::windows::Window {
        id: crate::windows::WindowId::parse(old_id)?,
        dir: data.windows().join(old_id),
    };
    let old_bytes = std::fs::metadata(old.dir.join("records.jsonl"))?.len();
    drop(old.records()?);
    let before = reads_of(&old.dir, FULL_RECORDS);
    assert_eq!(
        before, 1,
        "control: the probe must see a whole-window parse"
    );
    let config: TreeConfig = toml::from_str(
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
    )?;
    let keep = Keep::with(
        Eligibility::configured(&config)?,
        std::collections::BTreeSet::new(),
    );
    let noted_first =
        noted_in_a_window_alone(&root, std::slice::from_ref(&old_bot), &keep, pointer_text)?;
    let store = Store::rebuild(&data, &state, &keep)?;
    let text = store
        .get(&pointer(pointer_text)?)?
        .map(|record| record.text);
    let grouped = reads_of(&old.dir, FULL_RECORDS) - before;
    drop(store);
    remove_scratch(&root)?;

    assert!(
        old_bytes > 1_000_000,
        "control: the backfill is large ({old_bytes} bytes)"
    );
    assert!(
        noted_first,
        "control: the old window notes the bot's message"
    );
    assert_eq!(text.as_deref(), Some("the original bot message"));
    assert_eq!(grouped, 0, "promotion parsed the old window whole");
    Ok(())
}

/// A window can first note a dropped message and then keep its context copy in the same source
/// group. That promotion must not parse the current window whole a second time.
#[test]
fn ruled_rebuild_promotes_a_note_created_in_the_same_window_without_grouped_reparse() -> Result<()>
{
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::windows::read_probe::{reads_of, FULL_RECORDS};

    let root = scratch("ruled-promotion-same-window")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    let pointer_text = "github:example-org/tasks#7/comment/13";
    let mut bot = record(pointer_text, "the original bot message");
    bot.author = Some("ci[bot]".to_owned());
    bot.label = Some("comment".to_owned());
    bot.stream = "github:example-org/tasks".to_owned();
    let mut context = bot.clone();
    context.context = true;
    let id = "20261025T100000Z-0000";
    window(&data, id, at(10), &[bot.clone(), context])?;
    let dir = data.windows().join(id);
    let config: TreeConfig = toml::from_str(
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
    )?;
    let keep = Keep::with(
        Eligibility::configured(&config)?,
        std::collections::BTreeSet::new(),
    );
    let noted_first = noted_in_a_window_alone(&root, &[bot], &keep, pointer_text)?;
    let store = Store::rebuild(&data, &state, &keep)?;
    let text = store
        .get(&pointer(pointer_text)?)?
        .map(|record| record.text);
    let grouped = reads_of(&dir, FULL_RECORDS);
    drop(store);
    remove_scratch(&root)?;

    assert!(
        noted_first,
        "control: the window notes the bot's message first"
    );
    assert_eq!(
        text.as_deref(),
        Some("the original bot message"),
        "control: promotion succeeded"
    );
    assert_eq!(
        grouped, 0,
        "promotion parsed its current window whole again"
    );
    Ok(())
}

/// A replay promoting many notes, including several versions of one pointer, holds at most one
/// selected older body at a time, counted from its read until the row made from it is dropped.
/// The control reads the same notes one pointer at a time and keeps every read, so the probe
/// must count bodies held across separate reads.
#[test]
fn ruled_rebuild_does_not_accumulate_promotion_bodies() -> Result<()> {
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::store::dropped::{memory_probe, Bodies};

    let root = scratch("ruled-promotion-many")?;
    let data = DataDir::new(root.join("data"));
    let config: TreeConfig = toml::from_str(
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
    )?;
    let keep = Keep::with(
        Eligibility::configured(&config)?,
        std::collections::BTreeSet::new(),
    );
    let mut old = Vec::new();
    for number in 0..12 {
        let mut bot = record(
            &format!("github:example-org/tasks#7/comment/{number}"),
            "a bot message",
        );
        bot.author = Some("ci[bot]".to_owned());
        bot.label = Some("comment".to_owned());
        old.push(bot);
    }
    for edit in 0..4 {
        let mut bot = record(
            "github:example-org/tasks#7/comment/99",
            &format!("edit {edit}"),
        );
        bot.author = Some("ci[bot]".to_owned());
        bot.label = Some("comment".to_owned());
        old.push(bot);
    }
    window(&data, "20261025T100000Z-0000", at(10), &old)?;
    let control_state = StateDir::new(root.join("control"));
    let control = Store::load(&data, &control_state, &keep)?;
    let pointers: std::collections::BTreeSet<String> =
        old.iter().map(|record| record.pointer.clone()).collect();
    memory_probe::reset();
    let held_across_reads = pointers
        .iter()
        .map(|pointer| {
            Bodies::of(
                &control.conn,
                &data.windows(),
                &std::collections::BTreeSet::from([pointer.clone()]),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let control_peak = memory_probe::peak();
    drop((held_across_reads, control));

    let mut context = old;
    for record in &mut context {
        record.context = true;
    }
    window(&data, "20261025T110000Z-0000", at(11), &context)?;
    drop(context);
    let state = StateDir::new(root.join("ruled"));
    memory_probe::reset();
    let rebuilt = Store::rebuild(&data, &state, &keep)?;
    let peak = memory_probe::peak();
    let versions = rebuilt.versions(&pointer("github:example-org/tasks#7/comment/99")?)?;
    let remaining: i64 = rebuilt
        .conn
        .query_row("SELECT COUNT(*) FROM dropped", [], |row| row.get(0))?;
    drop(rebuilt);
    remove_scratch(&root)?;

    assert_eq!(
        control_peak, 16,
        "control: the probe must detect a batch of bodies"
    );
    assert!(
        peak <= 1,
        "the replay materialized {peak} older bodies at once"
    );
    assert_eq!(versions.len(), 4, "all four versions must be held");
    assert_eq!(remaining, 0, "all noted messages were promoted");
    Ok(())
}

/// Each raw file counts against the read-ahead limit, and the limit keeps room for the one
/// older line a promotion reads whole, so a given limit reads fewer windows at once than its
/// whole size would allow. Doubling the limit reads more of them at once, which shows both that
/// the probe can see concurrency and that the room is kept: without it, the two limits below
/// would read the same number at once, since both would then hold every window the readers
/// offer.
#[test]
fn sublimit_windows_obey_the_aggregate_byte_limit() -> Result<()> {
    use crate::windows::read_probe::{reads, RECORDS};

    let run = |label: &str, limit| -> Result<(Vec<u64>, usize)> {
        let root = scratch(label)?;
        let data = DataDir::new(root.join("data"));
        let state = StateDir::new(root.join("state"));
        let mut sizes = Vec::new();
        for hour in 0..6 {
            let id = format!("20261025T{hour:02}0000Z-0000");
            window(
                &data,
                &id,
                at(hour),
                &[record(
                    &format!("slack:C0EXAMPLE01/{hour}"),
                    &"x".repeat(500),
                )],
            )?;
            let dir = data.windows().join(&id);
            sizes.push(std::fs::metadata(dir.join("records.jsonl"))?.len());
            crate::windows::read_probe::slow_down(&dir, std::time::Duration::from_millis(40));
        }
        crate::store::REPLAY_AHEAD_BYTES_IN_TEST.with(|bytes| bytes.set(Some(limit)));
        let rebuilt = Store::rebuild(&data, &state, &Keep::everything());
        crate::store::REPLAY_AHEAD_BYTES_IN_TEST.with(|bytes| bytes.set(None));
        drop(rebuilt?);
        let concurrent = reads(&data.windows(), RECORDS).most_at_once;
        remove_scratch(&root)?;
        Ok((sizes, concurrent))
    };

    let (sizes, constrained) = run("aggregate-small", 1_024)?;
    let (reserved_sizes, reserved) = run("aggregate-reserved", 4_096)?;
    let (control_sizes, control) = run("aggregate-control", 8_192)?;
    assert_eq!(sizes, reserved_sizes);
    assert_eq!(sizes, control_sizes);
    assert!(
        sizes.iter().all(|size| *size > 512 && *size <= 1_024),
        "{sizes:?}"
    );
    assert_eq!(
        constrained, 1,
        "two windows exceeded the byte limit together"
    );
    assert!(
        reserved < control,
        "the limit kept no room for a promotion's line: {reserved} windows at 4,096 bytes, \
         {control} at 8,192"
    );
    assert!(
        control >= 2,
        "control: probe did not observe concurrency ({control})"
    );
    Ok(())
}

/// A window that holds whole many messages the index notes reads the window that held them once,
/// and takes the write lock once per batch ([`crate::store::cited::hold_batch`]), not once for
/// the whole window: one window can hold whole as many messages as it has records, and in
/// `ctx serve` a command holds the tree while that write runs. Every message is held whole
/// either way, and the window's own records go in under one more lock. The test sets a batch of
/// 256, so its 600 messages take three.
#[test]
fn one_windows_promotions_take_the_write_lock_a_batch_at_a_time() -> Result<()> {
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::store::cited::HOLD_BATCH_IN_TEST;
    use crate::store::dropped::batch_probe;
    use crate::windows::read_probe::{reads_of, RECORDS};
    let messages: usize = 600;
    let batch: usize = 256;
    let root = scratch("promotion-batches")?;
    let data = DataDir::new(root.join("data"));
    let comments: Vec<Record> = (0..messages)
        .map(|number| {
            let mut comment = record(
                &format!("github:example-org/tasks#7/comment/{}", 100 + number),
                &format!("lint passed on build {number}"),
            );
            comment.stream = "github:example-org/tasks".to_owned();
            comment.label = Some("comment".to_owned());
            comment.author = Some("ci[bot]".to_owned());
            comment
        })
        .collect();
    let ruled = Keep::with(
        Eligibility::configured(&toml::from_str::<TreeConfig>(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
        )?)?,
        std::collections::BTreeSet::new(),
    );
    window(&data, "20261025T100000Z-0000", at(10), &comments)?;
    let state = StateDir::new(root.join("state"));
    drop(Store::load(&data, &state, &ruled)?);
    window(&data, "20261025T110000Z-0000", at(11), &comments)?;
    let old_window = data.windows().join("20261025T100000Z-0000");
    let before = reads_of(&old_window, RECORDS);
    batch_probe::reset();
    HOLD_BATCH_IN_TEST.with(|size| size.set(Some(batch)));
    let loaded = Store::load(&data, &state, &Keep::everything());
    HOLD_BATCH_IN_TEST.with(|size| size.set(None));
    let store = loaded?;
    let batches = batch_probe::taken();
    let scans = reads_of(&old_window, RECORDS) - before;
    let noted: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM dropped", [], |row| row.get(0))?;
    let whole: i64 =
        store
            .conn
            .query_row("SELECT COUNT(DISTINCT pointer) FROM record", [], |row| {
                row.get(0)
            })?;
    drop(store);
    remove_scratch(&root)?;

    assert_eq!(noted, 0, "every message must be held whole");
    assert_eq!(whole, i64::try_from(messages)?, "control: every message");
    assert_eq!(
        batches,
        messages.div_ceil(batch),
        "one window's promotions must take the lock a batch at a time"
    );
    assert_eq!(scans, 1, "the old window must be scanned once per load");
    Ok(())
}

/// A batch that holds whole more messages than one lookup of their notes asks for (512) reads
/// every message's notes, before the lock and again under it: each of 700 bot comments the index
/// noted, sighted again in a later window with new text, ends whole with both its versions. The
/// test sets a batch of 1,024, so the 700 messages are one batch and its lookup under the lock
/// takes two statements.
#[test]
fn a_batch_of_more_messages_than_one_note_lookup_holds_every_version() -> Result<()> {
    use crate::config::TreeConfig;
    use crate::eligibility::Eligibility;
    use crate::store::cited::HOLD_BATCH_IN_TEST;
    use crate::store::dropped::batch_probe;
    let messages: usize = 700;
    let comments = |text: &str| -> Vec<Record> {
        (0..messages)
            .map(|number| {
                let mut comment = record(
                    &format!("github:example-org/tasks#7/comment/{}", 100 + number),
                    &format!("{text} {number}"),
                );
                comment.stream = "github:example-org/tasks".to_owned();
                comment.label = Some("comment".to_owned());
                comment.author = Some("ci[bot]".to_owned());
                comment
            })
            .collect()
    };
    let ruled = Keep::with(
        Eligibility::configured(&toml::from_str::<TreeConfig>(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
        )?)?,
        std::collections::BTreeSet::new(),
    );
    let root = scratch("promotion-wide-batch")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state"));
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &comments("lint passed on build"),
    )?;
    let first = Store::load(&data, &state, &ruled)?;
    let noted_first: i64 =
        first
            .conn
            .query_row("SELECT COUNT(DISTINCT pointer) FROM dropped", [], |row| {
                row.get(0)
            })?;
    drop(first);
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        &comments("lint passed again on build"),
    )?;
    batch_probe::reset();
    HOLD_BATCH_IN_TEST.with(|size| size.set(Some(1024)));
    let loaded = Store::load(&data, &state, &Keep::everything());
    HOLD_BATCH_IN_TEST.with(|size| size.set(None));
    let store = loaded?;
    let batches = batch_probe::taken();
    let noted: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM dropped", [], |row| row.get(0))?;
    let rows: i64 = store
        .conn
        .query_row("SELECT COUNT(*) FROM record", [], |row| row.get(0))?;
    drop(store);
    remove_scratch(&root)?;

    assert_eq!(
        noted_first,
        i64::try_from(messages)?,
        "control: the first window notes every comment"
    );
    assert_eq!(batches, 1, "control: the 700 messages are one batch");
    assert_eq!(noted, 0, "every message must be held whole");
    assert_eq!(
        rows,
        i64::try_from(2 * messages)?,
        "every message must hold both its versions"
    );
    Ok(())
}
