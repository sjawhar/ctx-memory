use super::*;

/// A noted version whose record or window is gone from the share never stops a load, and is
/// never forgotten: a read of that message fails naming the window, where a rebuild from the
/// files would hold only what they hold now, and a later version the rule keeps is noted beside
/// the others, as the message cannot be held whole.
#[test]
fn a_noted_version_gone_from_the_share_never_stops_a_load_and_is_never_forgotten() -> Result<()> {
    let root = scratch("kept-gone")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "record-gone", &kept(&[])?)?);
    drop(built(&root, "window-gone", &kept(&[])?)?);
    let edited = "20261025T110000Z-0000";

    // The 11:00 window loses its one record, the bot's edited comment.
    std::fs::write(data.windows().join(edited).join("records.jsonl"), "")?;
    let record_gone = built(&root, "record-gone", &kept(&[])?)?;
    let from_files = built(&root, "whole-after-record", &Keep::everything())?;
    let read = (
        reads(&record_gone, BOT).map_err(|error| format!("{error:#}")),
        reads(&from_files, BOT)?,
    );
    drop((record_gone, from_files));

    // Then the 11:00 window goes, and a 13:00 one brings the comment again, naming the person,
    // so the rule keeps it, and the load cannot read the noted versions back.
    std::fs::remove_dir_all(data.windows().join(edited))?;
    window(
        &data,
        "20261025T130000Z-0000",
        at(13),
        &[comment(BOT, "ci[bot]", "lint passed, @example-person")],
    )?;
    let loaded = built(&root, "window-gone", &kept(&[])?).and_then(|store| {
        let found = reads(&store, BOT).map_err(|error| format!("{error:#}"));
        Ok((found, noted_versions(&store, BOT)?, tables(&store)?.1))
    });
    remove_scratch(&root)?;

    assert!(
        read.0.as_ref().is_err_and(|error| error.contains(edited)),
        "a read of a message whose record is gone must fail naming the window: {:?}",
        read.0
    );
    assert_eq!(read.1 .2.len(), 1, "control: the share holds one version");
    let (found, versions, noted) = loaded?;
    assert!(
        found.as_ref().is_err_and(|error| error.contains(edited)),
        "a read of a message whose window is gone must fail naming it: {found:?}"
    );
    assert_eq!(
        versions, 3,
        "the two versions and the kept one must all stay noted"
    );
    assert_eq!(noted, owned(&[BOT, COMMIT]));
    Ok(())
}

/// A noted version whose window was edited by hand, here one of the files that mark it complete
/// removed, fails a read of that message, naming the window and the step that restores the
/// index; a read of another message still answers, and once the index file is removed the
/// rebuilt index answers as the files hold.
#[test]
fn a_noted_version_in_a_window_edited_by_hand_fails_its_read_until_the_index_is_rebuilt(
) -> Result<()> {
    let root = scratch("kept-incomplete")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    std::fs::remove_file(data.windows().join("20261025T100000Z-0000/rendered.md"))?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let failed = reads(&ruled, BOT).map_err(|error| format!("{error:#}"));
    let person = ruled.get(&pointer(PERSON)?)?.map(|found| found.text);
    drop(ruled);
    let state = StateDir::new(root.join("ruled"));
    std::fs::remove_file(state.store())?;
    let rebuilt = reads(&built(&root, "ruled", &kept(&[])?)?, BOT)?;
    let expected = reads(&built(&root, "whole", &Keep::everything())?, BOT)?;
    remove_scratch(&root)?;

    assert!(
        failed
            .as_ref()
            .is_err_and(|error| error.contains("20261025T100000Z-0000")
                && error.contains("ctx state path")
                && error.contains("restart `ctx serve`")),
        "the read must fail naming the window and both restore steps: {failed:?}"
    );
    assert_eq!(person.as_deref(), Some("looks fine"));
    assert_eq!(rebuilt, expected);
    assert_eq!(
        expected.2.first().map(|(fetched_at, _)| *fetched_at),
        Some(at(11)),
        "control: a rebuild reads nothing from the 10:00 window"
    );
    Ok(())
}

/// The windows the index under `label` has read, by identifier.
fn indexed(root: &Path, label: &str) -> Result<Vec<String>> {
    let index = rusqlite::Connection::open(root.join(label).join("store.sqlite3"))?;
    let mut statement = index.prepare("SELECT window FROM indexed ORDER BY window")?;
    let windows = statement
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<String>>>()?;
    Ok(windows)
}

/// How many versions of `of` the index notes without their body.
fn noted_versions(store: &Store, of: &str) -> Result<i64> {
    Ok(store.conn.query_row(
        "SELECT COUNT(*) FROM dropped WHERE pointer = ?1",
        [of],
        |row| row.get(0),
    )?)
}

/// A comment of the bot's, `number` in the thread of [`ITEM`].
fn bot_comment(number: usize, text: &str) -> Record {
    comment(
        &format!("github:example-org/tasks#7/comment/{}", 100 + number),
        "ci[bot]",
        text,
    )
}

/// A load that holds whole n messages the index notes, as when the rule is relaxed and a window
/// sees them again, looks at a bounded number of the bodies it read before it took the write
/// lock for each message, not at all of them for each: it holds that lock while it looks.
#[test]
fn holding_noted_messages_whole_looks_at_each_body_a_bounded_number_of_times() -> Result<()> {
    let messages = 200;
    let root = scratch("kept-promotion-scans")?;
    let data = DataDir::new(root.join("data"));
    let comments: Vec<Record> = (0..messages)
        .map(|number| bot_comment(number, &format!("lint passed on build {number}")))
        .collect();
    window(&data, "20261025T100000Z-0000", at(10), &comments)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    window(&data, "20261025T110000Z-0000", at(11), &comments)?;
    crate::store::dropped::scan_probe::reset();
    let relaxed = built(&root, "ruled", &Keep::everything())?;
    let scanned = crate::store::dropped::scan_probe::scanned();
    let (whole, noted) = tables(&relaxed)?;
    drop(relaxed);
    remove_scratch(&root)?;

    assert!(
        noted.is_empty(),
        "every message must be held whole: {noted:?}"
    );
    assert_eq!(whole.len(), messages, "control: one row for each message");
    assert!(
        scanned <= 4 * messages,
        "holding {messages} messages whole looked at {scanned} bodies"
    );
    Ok(())
}

/// A window that first carries a message the rule drops and later carries the same message as a
/// context copy, which the index holds whole, reads the window's file once: the note the window
/// made a moment before has the window's own record as its body, so nothing is read again while
/// the write lock is held.
#[test]
fn a_window_that_notes_then_holds_a_message_reads_its_file_once() -> Result<()> {
    let messages = 20;
    let root = scratch("kept-noted-then-held")?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[comment(PERSON, "ada", "looks fine")],
    )?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let mut records: Vec<Record> = (0..messages)
        .map(|number| bot_comment(number, &format!("lint passed on build {number}")))
        .collect();
    for number in 0..messages {
        let mut copy = bot_comment(number, &format!("lint passed on build {number}, again"));
        copy.context = true;
        records.push(copy);
    }
    window(&data, "20261025T110000Z-0000", at(11), &records)?;
    let dir = data.windows().join("20261025T110000Z-0000");
    let before = crate::windows::read_probe::reads_of(&dir, crate::windows::read_probe::RECORDS);
    let store = built(&root, "ruled", &kept(&[])?)?;
    let reads =
        crate::windows::read_probe::reads_of(&dir, crate::windows::read_probe::RECORDS) - before;
    let (whole, noted) = tables(&store)?;
    drop(store);
    remove_scratch(&root)?;

    assert!(
        noted.is_empty(),
        "every message must be held whole: {noted:?}"
    );
    assert_eq!(
        whole.len(),
        1 + 2 * messages,
        "control: both versions of each message"
    );
    assert_eq!(reads, 1, "the window's file was read {reads} times");
    Ok(())
}

/// A window that holds whole a message the index notes from a window whose file cannot be read
/// leaves every version of that message noted, notes its own sighting too, and the load goes
/// on: a read of that message fails naming the file, a read of another message answers, and the
/// window is read again by the next load, which once the file can be read holds the message whole
/// with every version.
#[test]
fn a_noted_message_whose_old_window_cannot_be_read_stays_noted_and_the_load_goes_on() -> Result<()>
{
    use std::os::unix::fs::PermissionsExt as _;
    let root = scratch("kept-old-window-unreadable")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let mut copy = comment(BOT, "ci[bot]", "lint passed, copied here");
    copy.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[copy])?;
    let records = data
        .windows()
        .join("20261025T100000Z-0000")
        .join("records.jsonl");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
    let unreadable = std::fs::read(&records).is_err();
    crate::store::dropped::say_probe::reset();
    let loaded = built(&root, "ruled", &kept(&[])?).and_then(|store| {
        let noted = noted_versions(&store, BOT)?;
        let bot = store
            .get(&pointer(BOT)?)
            .map(|found| found.map(|found| found.text));
        let person = store.get(&pointer(PERSON)?)?.map(|found| found.text);
        Ok((noted, bot.map_err(|error| format!("{error:#}")), person))
    });
    let said = crate::store::dropped::say_probe::said();
    let read_while = indexed(&root, "ruled")?;
    let stuck_while = stuck_rows(&root, "ruled")?;
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;
    let later = built(&root, "ruled", &kept(&[])?).and_then(|store| {
        let versions = store.versions(&pointer(BOT)?)?.len();
        Ok((noted_versions(&store, BOT)?, versions))
    });
    let read_after = indexed(&root, "ruled")?;
    let stuck_after = stuck_rows(&root, "ruled")?;
    remove_scratch(&root)?;

    assert!(
        unreadable,
        "control: the window's records can still be read"
    );
    let (noted, bot, person) = loaded?;
    assert_eq!(
        noted, 3,
        "every version and the new sighting must stay noted"
    );
    assert!(
        bot.as_ref()
            .is_err_and(|error| error.contains(&records.display().to_string())),
        "a read of the message must fail naming the file: {bot:?}"
    );
    assert_eq!(person.as_deref(), Some("looks fine"));
    assert_eq!(
        said, 1,
        "the load must say once that the message stays noted, however many steps meet it"
    );
    assert!(
        read_while.contains(&"20261025T130000Z-0000".to_owned()),
        "the window is read, and the message retried alone: {read_while:?}"
    );
    assert_eq!(
        stuck_while,
        vec![(BOT.to_owned(), "20261025T130000Z-0000".to_owned())],
        "the message is recorded as stuck with the window that sighted it"
    );
    assert_eq!(
        later?,
        (0, 3),
        "the next load must hold every version whole"
    );
    assert!(read_after.contains(&"20261025T130000Z-0000".to_owned()));
    assert!(
        stuck_after.is_empty(),
        "a message held whole is no longer stuck"
    );
    Ok(())
}

/// A noted message one of whose versions no window holds any more, as when a window is moved
/// aside and a line is taken out of another, is not held whole by halves: a window that holds it
/// whole again leaves every version noted, with its own sighting, and a read of the message fails
/// naming the window. Once the windows are back, the next load holds it whole with every version.
#[test]
fn a_noted_message_with_a_version_gone_keeps_every_version_until_it_can_be_held_whole() -> Result<()>
{
    let root = scratch("kept-version-gone")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let edited = data.windows().join("20261025T110000Z-0000");
    let aside = root.join("aside");
    std::fs::rename(&edited, &aside)?;
    let mut copy = comment(BOT, "ci[bot]", "lint passed, copied here");
    copy.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[copy])?;
    let loaded = built(&root, "ruled", &kept(&[])?).and_then(|store| {
        let noted = noted_versions(&store, BOT)?;
        let bot = store
            .versions(&pointer(BOT)?)
            .map(|versions| versions.len())
            .map_err(|error| format!("{error:#}"));
        Ok((noted, bot))
    });
    std::fs::rename(&aside, &edited)?;
    let later = built(&root, "ruled", &kept(&[])?).and_then(|store| {
        let texts: Vec<String> = store
            .versions(&pointer(BOT)?)?
            .into_iter()
            .map(|(_, record)| record.text)
            .collect();
        Ok((noted_versions(&store, BOT)?, texts))
    });
    remove_scratch(&root)?;

    let (noted, bot) = loaded?;
    assert_eq!(
        noted, 3,
        "no version may be forgotten, and the new sighting is noted"
    );
    assert!(
        bot.as_ref()
            .is_err_and(|error| error.contains("20261025T110000Z-0000")),
        "a read of the message must fail naming the window: {bot:?}"
    );
    let (noted, texts) = later?;
    assert_eq!(noted, 0, "the next load must hold the message whole");
    assert_eq!(
        texts.len(),
        3,
        "every version must be held, the edit among them: {texts:?}"
    );
    assert!(texts.contains(&"lint passed on every target, twice".to_owned()));
    Ok(())
}

/// A rebuild that meets a window whose file cannot be read leaves that window out, and goes on;
/// the next load once the file can be read reads it in. So does a load that reads in a new
/// window it cannot read.
#[test]
fn a_window_that_cannot_be_read_is_left_for_the_next_load() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let root = scratch("kept-window-unreadable")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let records = data
        .windows()
        .join("20261025T110000Z-0000")
        .join("records.jsonl");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
    let unreadable = std::fs::read(&records).is_err();
    let rebuilt = built(&root, "ruled", &Keep::everything())
        .and_then(|store| Ok((store.rebuilt().is_some(), indexed(&root, "ruled")?)));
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
    let new_records = data
        .windows()
        .join("20261025T130000Z-0000")
        .join("records.jsonl");
    std::fs::set_permissions(&new_records, std::fs::Permissions::from_mode(0o000))?;
    let loaded = built(&root, "ruled", &Keep::everything())
        .and_then(|store| Ok((store.rebuilt().is_some(), indexed(&root, "ruled")?)));
    for path in [&records, &new_records] {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))?;
    }
    let later = built(&root, "ruled", &Keep::everything()).and_then(|store| {
        let texts: Vec<String> = store
            .versions(&pointer(BOT)?)?
            .into_iter()
            .map(|(_, record)| record.text)
            .collect();
        Ok((texts, indexed(&root, "ruled")?))
    });
    remove_scratch(&root)?;

    assert!(
        unreadable,
        "control: the window's records can still be read"
    );
    let (rebuilt, after_rebuild) = rebuilt?;
    assert!(rebuilt, "control: the first load rebuilds");
    assert!(
        !after_rebuild.contains(&"20261025T110000Z-0000".to_owned()),
        "the unreadable window must not be marked read: {after_rebuild:?}"
    );
    let (rebuilt, after_load) = loaded?;
    assert!(!rebuilt, "control: the second load reads windows in");
    assert!(!after_load.contains(&"20261025T130000Z-0000".to_owned()));
    let (texts, after) = later?;
    assert!(
        texts.contains(&"lint passed on every target, twice".to_owned()),
        "the window read late must be in the index: {texts:?}"
    );
    assert_eq!(after.len(), 4, "every window must be read: {after:?}");
    Ok(())
}

/// One `stuck` row: a message's pointer and the window that sighted it.
type StuckRow = (String, String);

/// The index's `stuck` rows under `label`, sorted.
fn stuck_rows(root: &Path, label: &str) -> Result<Vec<StuckRow>> {
    let index = rusqlite::Connection::open(root.join(label).join("store.sqlite3"))?;
    let mut statement =
        index.prepare("SELECT pointer, window FROM stuck ORDER BY pointer, window")?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// The share with its 11:00 window, which holds the bot comment's edit, removed when `gone`,
/// and a 13:00 window that holds the comment again as a context copy, which the index holds
/// whole: the index under `label` is built before the 13:00 window comes.
fn share_with_a_copy(root: &Path, label: &str, gone: bool) -> Result<DataDir> {
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(root, label, &kept(&[])?)?);
    if gone {
        std::fs::rename(
            data.windows().join("20261025T110000Z-0000"),
            root.join("aside"),
        )?;
    }
    let mut copy = comment(BOT, "ci[bot]", "lint passed, copied here");
    copy.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[copy])?;
    Ok(data)
}

/// A second load can promote a message after the first load finds its window missing, but
/// before that first load writes its sighting. The first load must not recreate its note or a
/// stuck row after the second load has already held every version whole.
#[test]
fn concurrent_load_cannot_renote_a_message_another_load_promoted() -> Result<()> {
    use crate::store::dropped::write_race_probe;
    for _ in 0..10 {
        let root = scratch("kept-concurrent-promotion")?;
        let data = share_with_a_copy(&root, "ruled", true)?;
        let other_root = root.clone();
        let other_data = data.windows();
        write_race_probe::install(Box::new(move || {
            std::fs::rename(
                other_root.join("aside"),
                other_data.join("20261025T110000Z-0000"),
            )?;
            drop(built(&other_root, "ruled", &kept(&[])?)?);
            Ok(())
        }));
        let first = built(&root, "ruled", &kept(&[])?);
        let store = first?;
        let notes = noted_versions(&store, BOT)?;
        let stuck = stuck_rows(&root, "ruled")?;
        let versions = store.versions(&pointer(BOT)?)?.len();
        drop(store);
        let again = built(&root, "ruled", &kept(&[])?)?;
        let reread = again.versions(&pointer(BOT)?)?.len();
        drop(again);
        remove_scratch(&root)?;
        assert_eq!(notes, 0, "a held message must not also be noted");
        assert!(stuck.is_empty(), "a held message must not be stuck");
        assert_eq!((versions, reread), (3, 3), "both loads keep every version");
    }
    Ok(())
}

/// A message a window should hold whole but cannot, as the window of one of its versions is
/// gone, is recorded as stuck and its window is read: the two loads after the first parse no
/// window whole, as a control where nothing is stuck does. Each retries that one message, and
/// as one of its windows is gone, which a look at the window's files tells, it reads no window
/// for it: no read of the sighting window's records at all, whole or selective.
#[test]
fn the_loads_after_a_stuck_promotion_parse_no_window_whole() -> Result<()> {
    use crate::windows::read_probe::{reads_of, FULL_RECORDS, RECORDS};
    type Run = (Vec<usize>, Vec<usize>, Vec<StuckRow>);
    let run = |label: &str, gone: bool| -> Result<Run> {
        let root = scratch(label)?;
        let data = share_with_a_copy(&root, "ruled", gone)?;
        let dir = data.windows().join("20261025T130000Z-0000");
        let (mut parses, mut reads) = (Vec::new(), Vec::new());
        for _ in 0..3 {
            let (whole_before, any_before) =
                (reads_of(&dir, FULL_RECORDS), reads_of(&dir, RECORDS));
            drop(built(&root, "ruled", &kept(&[])?)?);
            parses.push(reads_of(&dir, FULL_RECORDS) - whole_before);
            reads.push(reads_of(&dir, RECORDS) - any_before);
        }
        let stuck = stuck_rows(&root, "ruled")?;
        remove_scratch(&root)?;
        Ok((parses, reads, stuck))
    };
    let control = run("kept-stuck-control", false)?;
    let stuck = run("kept-stuck-parses", true)?;

    assert_eq!(
        control.0,
        vec![1, 0, 0],
        "control: one whole parse, then none"
    );
    assert_eq!(control.2, Vec::<StuckRow>::new(), "control: nothing stuck");
    assert_eq!(
        stuck.2,
        vec![(BOT.to_owned(), "20261025T130000Z-0000".to_owned())],
        "the message is recorded as stuck"
    );
    assert_eq!(
        stuck.0,
        vec![1, 0, 0],
        "the loads after a stuck promotion must parse no window whole"
    );
    assert_eq!(
        stuck.1.get(1..),
        control.1.get(1..),
        "a retry of a message one of whose windows is gone must read no window"
    );
    Ok(())
}

/// When the missing window comes back, the next load holds the stuck message whole with every
/// version, and its `stuck` row is gone.
#[test]
fn a_stuck_message_is_held_whole_once_its_window_is_back() -> Result<()> {
    let root = scratch("kept-stuck-back")?;
    let data = share_with_a_copy(&root, "ruled", true)?;
    let stuck = built(&root, "ruled", &kept(&[])?)
        .and_then(|store| Ok((noted_versions(&store, BOT)?, stuck_rows(&root, "ruled")?)));
    std::fs::rename(
        root.join("aside"),
        data.windows().join("20261025T110000Z-0000"),
    )?;
    let back = built(&root, "ruled", &kept(&[])?).and_then(|store| {
        let texts: Vec<String> = store
            .versions(&pointer(BOT)?)?
            .into_iter()
            .map(|(_, record)| record.text)
            .collect();
        Ok((
            noted_versions(&store, BOT)?,
            texts,
            stuck_rows(&root, "ruled")?,
        ))
    });
    remove_scratch(&root)?;

    let (noted, rows) = stuck?;
    assert_eq!(noted, 3, "control: every version and the copy stay noted");
    assert_eq!(rows.len(), 1, "control: the message is stuck");
    let (noted, texts, rows) = back?;
    assert_eq!(noted, 0, "the message is held whole");
    assert_eq!(texts.len(), 3, "with every version: {texts:?}");
    assert!(rows.is_empty(), "and is no longer stuck: {rows:?}");
    Ok(())
}

/// A retry that stops part way, as a killed process does, leaves nothing of itself: the message
/// is still noted and stuck, and none of its versions is held whole. The next retry holds it
/// whole and drops the row, so no message is ever both stuck and held whole.
#[test]
fn a_retry_that_stops_part_way_leaves_the_message_stuck_and_not_whole() -> Result<()> {
    use crate::store::dropped::insert_probe;
    let root = scratch("kept-stuck-atomic")?;
    let data = share_with_a_copy(&root, "ruled", true)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    std::fs::rename(
        root.join("aside"),
        data.windows().join("20261025T110000Z-0000"),
    )?;
    let both = |store: &Store| -> Result<i64> {
        Ok(store.conn.query_row(
            "SELECT COUNT(*) FROM stuck WHERE pointer IN (SELECT pointer FROM record)",
            [],
            |row| row.get(0),
        )?)
    };
    insert_probe::fail_at(Some(2));
    let stopped = built(&root, "ruled", &kept(&[])?).map(drop);
    insert_probe::fail_at(None);
    let state = StateDir::new(root.join("ruled"));
    let after_stop = (
        stuck_rows(&root, "ruled")?,
        rows(&Store::open(&state.store(), &data, &state.resolved())?)?
            .into_iter()
            .filter(|row| row.starts_with(BOT))
            .count(),
    );
    let retried = built(&root, "ruled", &kept(&[])?)
        .and_then(|store| Ok((noted_versions(&store, BOT)?, both(&store)?)));
    let after_retry = stuck_rows(&root, "ruled")?;
    remove_scratch(&root)?;

    assert!(
        stopped
            .as_ref()
            .is_err_and(|error| format!("{error:#}").contains("insert probe")),
        "control: the probe stopped the retry part way: {stopped:?}"
    );
    assert_eq!(after_stop.0.len(), 1, "the message is still stuck");
    assert_eq!(after_stop.1, 0, "no version of it is held whole");
    assert_eq!(
        retried?,
        (0, 0),
        "the next retry holds it whole and drops the row"
    );
    assert_eq!(after_retry, Vec::<StuckRow>::new());
    Ok(())
}

/// A rebuild that holds whole a message whose noted versions are in two windows inserts them in
/// a whole replay's order: row for row, the message's rows are a whole index's.
#[test]
fn a_rebuild_holds_whole_versions_from_two_windows_in_replay_order() -> Result<()> {
    let root = scratch("kept-two-window-promotion")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let mut copy = comment(BOT, "ci[bot]", "lint passed, copied here");
    copy.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[copy])?;
    let noted_alone = {
        let early = DataDir::new(root.join("early"));
        share(&early)?;
        let store = Store::load(
            &early,
            &StateDir::new(root.join("early-state")),
            &kept(&[])?,
        )?;
        store.conn.query_row(
            "SELECT COUNT(DISTINCT window) FROM dropped WHERE pointer = ?1",
            [BOT],
            |row| row.get::<_, i64>(0),
        )?
    };
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let (found, expected) = (rows_of(&ruled, BOT)?, rows_of(&whole, BOT)?);
    let rebuilt = ruled.rebuilt().is_some();
    drop((ruled, whole));
    remove_scratch(&root)?;

    assert_eq!(
        noted_alone, 2,
        "control: before the copy, the comment's notes are in two windows"
    );
    assert!(rebuilt, "control: the ruled index is a rebuild");
    assert_eq!(
        expected.len(),
        3,
        "control: the whole index holds three versions"
    );
    assert_eq!(found, expected, "the rows differ from a whole index's");
    Ok(())
}
