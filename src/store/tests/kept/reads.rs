use super::*;

/// A read of a noted message answers as a whole index does, from the message's windows, and
/// writes nothing into the index.
#[test]
fn a_read_of_a_noted_message_answers_as_a_whole_index_does_and_writes_nothing() -> Result<()> {
    let root = scratch("kept-reads")?;
    share(&DataDir::new(root.join("data")))?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let before = (tables(&ruled)?, rows(&ruled)?);
    let expected = [reads(&whole, BOT)?, reads(&whole, COMMIT)?];
    let found = [reads(&ruled, BOT)?, reads(&ruled, COMMIT)?];
    let after = (tables(&ruled)?, rows(&ruled)?);
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(found, expected);
    assert_eq!(
        expected[0].2.len(),
        2,
        "control: the bot's comment has two versions"
    );
    assert_eq!(
        before.0,
        (owned(&[PERSON]), owned(&[BOT, COMMIT])),
        "control: both are noted"
    );
    assert_eq!(after, before, "the reads wrote nothing");
    Ok(())
}

/// The ledger-facing reads must see noted versions, including the window of the last delivery,
/// without promoting the message. A later context copy promotes it but must not change that
/// window or lose the earlier version's delivery window.
#[test]
fn ledger_reads_match_a_full_index_before_and_after_context_promotion() -> Result<()> {
    let root = scratch("kept-ledger")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let summary = |store: &Store| -> Result<_> {
        let stored = store.stored(BOT)?.context("bot missing")?;
        let author = store.authorship(BOT)?.context("authorship missing")?;
        let thread = whole_thread(store, ITEM)?
            .into_iter()
            .map(|s| Ok((s.source, s.window, serde_json::to_string(&s.record)?)))
            .collect::<Result<Vec<_>>>()?;
        let delivered = store
            .delivered_between(&["slack".to_owned()], at(12), at(12))?
            .into_iter()
            .map(|s| Ok((s.source, s.window, serde_json::to_string(&s.record)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok((
            (
                stored.source,
                stored.window,
                serde_json::to_string(&stored.record)?,
            ),
            (
                author.source,
                author.stream,
                author.thread_key,
                author.ts,
                author.author,
                author.author_id,
            ),
            thread,
            delivered,
        ))
    };
    let before = tables(&ruled)?;
    let expected = summary(&whole)?;
    let found = summary(&ruled)?;
    assert_eq!(found, expected);
    assert_eq!(found.0 .1.as_deref(), Some("20261025T120000Z-0000"));
    assert!(found.2.iter().any(|(_, _, record)| record.contains(BOT)));
    assert!(found.3.iter().any(|(_, _, record)| record.contains(BOT)));
    assert!(before.1.contains(&BOT.to_owned()));
    assert_eq!(
        tables(&ruled)?,
        before,
        "ledger reads must not promote notes"
    );

    let mut context = comment(BOT, "ci[bot]", "lint passed on every target");
    context.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[context])?;
    whole.read_share(&data, &Keep::everything())?;
    ruled.read_share(&data, &kept(&[])?)?;
    assert_eq!(summary(&ruled)?, summary(&whole)?);
    assert_eq!(
        ruled.stored(BOT)?.and_then(|s| s.window).as_deref(),
        Some("20261025T120000Z-0000")
    );
    let version_windows = |store: &Store| -> Result<Vec<String>> {
        Ok(store
            .conn
            .prepare("SELECT window FROM record WHERE pointer = ?1 ORDER BY fetched_at, rowid")?
            .query_map([BOT], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    };
    assert_eq!(version_windows(&ruled)?, version_windows(&whole)?);
    assert_eq!(
        version_windows(&ruled)?,
        vec![
            "20261025T120000Z-0000".to_owned(),
            "20261025T110000Z-0000".to_owned(),
        ]
    );
    assert!(!tables(&ruled)?.1.contains(&BOT.to_owned()));
    drop((whole, ruled));
    remove_scratch(&root)
}

#[test]
fn a_thread_counts_its_noted_messages_beside_the_ones_held_whole() -> Result<()> {
    let root = scratch("kept-count")?;
    share(&DataDir::new(root.join("data")))?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let (whole_count, ruled_count) = (thread_of(&whole, ITEM)?, thread_of(&ruled, ITEM)?);
    let noted_after = tables(&ruled)?.1;
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(whole_count, (owned(&[PERSON, BOT]), 0), "control");
    assert_eq!(ruled_count, (owned(&[PERSON]), 1));
    assert_eq!(
        noted_after,
        owned(&[BOT, COMMIT]),
        "a count reads no body back"
    );
    Ok(())
}

/// A thread read for a unit lists what the reader's rule is to judge with the windows a whole
/// index holds for them, and takes the newest window of what that rule noted from the notes:
/// here the window that last delivered the bot's newest version, read from no window. Control:
/// the same store read under another rule reads the bot's comment back from its windows for
/// that rule to judge, and lists it with that window.
#[test]
fn a_thread_held_read_takes_the_dropped_messages_window_from_their_notes() -> Result<()> {
    let root = scratch("kept-thread-held")?;
    share(&DataDir::new(root.join("data")))?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let fields = |stored: &crate::store::Stored| {
        (
            stored.source.clone(),
            stored.window.clone(),
            stored.record.pointer.clone(),
            stored.record.text.clone(),
        )
    };
    let every: Vec<_> = whole.thread_held(ITEM)?.held.iter().map(fields).collect();
    let before = share_reads(&root);
    let thread = ruled.thread_held(ITEM)?;
    let after = share_reads(&root);
    drop(ruled);
    let other = built(
        &root,
        "ruled",
        &Keep::with(rule(OTHER_RULE)?, BTreeSet::new()),
    )?;
    let judged = other.thread_held(ITEM)?;
    let control = share_reads(&root);
    drop((whole, other));
    remove_scratch(&root)?;

    let newest = "20261025T120000Z-0000";
    let [person, bot] = every.as_slice() else {
        anyhow::bail!(
            "control: the whole index holds the person's and the bot's comments: {every:?}"
        );
    };
    assert_eq!(bot.1.as_deref(), Some(newest), "control: {bot:?}");
    assert_eq!(
        thread.held.iter().map(fields).collect::<Vec<_>>(),
        vec![person.clone()]
    );
    assert_eq!(
        (thread.dropped, thread.dropped_window.as_deref()),
        (1, Some(newest))
    );
    assert_eq!(thread.newest_window(), Some(newest));
    assert_eq!(
        after, before,
        "the read read a window of a message the rule drops"
    );
    assert!(
        control > after,
        "control: another rule's read reads the bot's comment back"
    );
    assert_eq!(judged.held.iter().map(fields).collect::<Vec<_>>(), every);
    assert_eq!(
        (judged.dropped, judged.dropped_window.as_deref()),
        (0, None)
    );
    assert_eq!(judged.newest_window(), Some(newest));
    Ok(())
}

#[test]
fn a_store_read_under_another_rule_lists_every_message_for_that_rule_to_judge() -> Result<()> {
    let root = scratch("kept-other-rule")?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(PERSON, "ada", "looks fine"),
            comment(BOT, "ci[bot]", "lint passed, @other-person"),
        ],
    )?;
    let first = built(&root, "ruled", &kept(&[])?)?;
    let before = first.thread_records(ITEM)?.len();
    drop(first);
    let other = Keep::with(rule(OTHER_RULE)?, BTreeSet::new());
    let reread = built(&root, "ruled", &other)?;
    let (listed, noted) = thread_of(&reread, ITEM)?;
    drop(reread);
    remove_scratch(&root)?;

    assert_eq!(
        before, 1,
        "control: under its own rule the bot's comment is noted"
    );
    assert_eq!(
        (listed, noted),
        (owned(&[PERSON, BOT]), 0),
        "a store read under another rule lists every message of the thread"
    );
    Ok(())
}

/// A window read in under another rule is noted by that rule, so a store read under its first
/// rule again judges that window's noted messages by the first rule, as a whole index would.
#[test]
fn a_store_read_under_its_first_rule_again_judges_what_another_rule_noted() -> Result<()> {
    let root = scratch("kept-rule-back")?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[comment(PERSON, "ada", "looks fine")],
    )?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    // The bot's comment names `example-person`, whom the first rule keeps and the other drops.
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        &[comment(BOT, "ci[bot]", "lint passed, @example-person")],
    )?;
    let other = Keep::with(rule(OTHER_RULE)?, BTreeSet::new());
    let under_other = tables(&built(&root, "ruled", &other)?)?;
    let back = built(&root, "ruled", &kept(&[])?)?;
    let (listed, noted) = thread_of(&back, ITEM)?;
    drop(back);
    remove_scratch(&root)?;

    assert_eq!(
        under_other,
        (owned(&[PERSON]), owned(&[BOT])),
        "control: the other rule notes the bot's comment"
    );
    assert_eq!((listed, noted), (owned(&[PERSON, BOT]), 0));
    Ok(())
}

/// A thread read reads back a noted reply that names the read message as its thread.
#[test]
fn a_thread_read_reads_back_a_noted_reply() -> Result<()> {
    let root = scratch("kept-thread")?;
    let data = DataDir::new(root.join("data"));
    let mut reply = comment(BOT, "ci[bot]", "lint passed");
    reply.thread = Some(PERSON.to_owned());
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[comment(PERSON, "ada", "looks fine"), reply],
    )?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let noted = tables(&ruled)?.1;
    let texts = |store: &Store| -> Result<Vec<String>> {
        Ok(store
            .thread(&pointer(PERSON)?)?
            .into_iter()
            .map(|found| found.text)
            .collect())
    };
    let (found, expected) = (texts(&ruled)?, texts(&whole)?);
    let after = tables(&ruled)?.1;
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(noted, owned(&[BOT]), "control: the reply is noted");
    assert_eq!(found, expected);
    assert_eq!(expected.len(), 2, "control: the thread holds both");
    assert_eq!(after, owned(&[BOT]), "the read wrote nothing");
    Ok(())
}

/// A read-back while the windows directory cannot be read, or holds no window, fails naming that
/// directory, and forgets no note: a share that is not mounted holds no answer, and is not every
/// window gone. Its error never tells the reader to remove the index, which is sound.
#[test]
fn a_read_back_without_the_windows_directory_fails_and_forgets_nothing() -> Result<()> {
    let root = scratch("kept-unmounted")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let windows = data.windows();
    let away = root.join("data").join("windows-away");
    let bot = pointer(BOT)?;
    let read = |store: &Store| -> Result<(), String> {
        store
            .get(&bot)
            .map(drop)
            .map_err(|error| format!("{error:#}"))
    };
    std::fs::rename(&windows, &away)?;
    let missing = read(&ruled);
    std::fs::create_dir(&windows)?;
    let empty = read(&ruled);
    std::fs::remove_dir(&windows)?;
    let kept_notes = tables(&ruled)?.1;
    std::fs::rename(&away, &windows)?;
    let back = ruled.get(&pointer(BOT)?)?.map(|found| found.text);
    drop(ruled);
    remove_scratch(&root)?;

    let unmounted = |error: &Result<(), String>, why: &str| {
        error.as_ref().is_err_and(|error| {
            error.contains(&format!("the windows directory {}", windows.display()))
                && error.contains(why)
                && !error.contains("store.sqlite3")
        })
    };
    assert!(
        unmounted(&missing, "cannot be read"),
        "a missing windows directory: {missing:?}"
    );
    assert!(
        unmounted(&empty, "holds no window"),
        "an empty windows directory: {empty:?}"
    );
    assert_eq!(kept_notes, owned(&[BOT, COMMIT]));
    assert_eq!(
        back.as_deref(),
        Some("lint passed on every target"),
        "control"
    );
    Ok(())
}

/// A noted message whose two versions were last seen by the same fetch answers with the one a
/// whole replay stored later, as a whole index's read of its newest row does.
#[test]
fn a_noted_message_seen_last_by_one_fetch_answers_with_its_later_version() -> Result<()> {
    let root = scratch("kept-tie")?;
    let data = DataDir::new(root.join("data"));
    let (first, second) = (
        comment(BOT, "ci[bot]", "lint passed"),
        comment(BOT, "ci[bot]", "lint passed again"),
    );
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        std::slice::from_ref(&first),
    )?;
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        std::slice::from_ref(&second),
    )?;
    window(&data, "20261025T120000Z-0000", at(12), &[first, second])?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let (found, expected) = (reads(&ruled, BOT)?, reads(&whole, BOT)?);
    let noted = tables(&ruled)?.1;
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(noted, owned(&[BOT]), "control: the comment is noted");
    assert_eq!(found, expected);
    assert_eq!(
        expected.0.as_deref(),
        Some("lint passed again"),
        "control: the later of the two"
    );
    Ok(())
}

/// A message one of whose versions another rule noted is listed for the reader's rule to judge
/// and not counted, whichever of its versions that note is.
#[test]
fn a_message_with_one_note_another_rule_made_is_listed_not_counted() -> Result<()> {
    let root = scratch("kept-mixed")?;
    share(&DataDir::new(root.join("data")))?;
    let store = built(&root, "ruled", &kept(&[])?)?;
    let own = thread_of(&store, ITEM)?;
    // The edit first seen at 11:00, as another rule would have recorded it. It is not the newest
    // note: the first text was seen again at 12:00, so a count that judged only a message's
    // newest note would still count it.
    store.conn.execute(
        "UPDATE dropped SET rule = 'another' WHERE pointer = ?1 AND rowid = (
             SELECT MAX(rowid) FROM dropped WHERE pointer = ?1)",
        [BOT],
    )?;
    let mixed = thread_of(&store, ITEM)?;
    drop(store);
    remove_scratch(&root)?;

    assert_eq!(
        own,
        (owned(&[PERSON]), 1),
        "control: counted while one rule noted it"
    );
    assert_eq!(mixed, (owned(&[PERSON, BOT]), 0));
    Ok(())
}

/// A store opened as it is, with no reader's rule, reads back every rule's notes of a thread.
#[test]
fn a_store_opened_as_it_is_reads_back_every_rules_notes() -> Result<()> {
    let root = scratch("kept-opened")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    let state = StateDir::new(root.join("ruled"));
    let opened = Store::open(&state.store(), &data, &state.resolved())?;
    let premise = tables(&opened)?.1;
    let (listed, noted) = thread_of(&opened, ITEM)?;
    drop(opened);
    remove_scratch(&root)?;

    assert!(
        premise.contains(&BOT.to_owned()),
        "control: the bot's comment is noted: {premise:?}"
    );
    assert_eq!((listed, noted), (owned(&[PERSON, BOT]), 0));
    Ok(())
}

/// A noted message counts under the thread its newest version names, as a whole index lists it
/// under that thread only.
#[test]
fn a_noted_message_counts_under_its_newest_versions_thread() -> Result<()> {
    let root = scratch("kept-moved")?;
    let data = DataDir::new(root.join("data"));
    let other = "github:example-org/tasks#9";
    let mut moved = comment(BOT, "ci[bot]", "lint passed, moved");
    moved.thread = Some(other.to_owned());
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(PERSON, "ada", "looks fine"),
            comment(BOT, "ci[bot]", "lint passed"),
        ],
    )?;
    window(&data, "20261025T110000Z-0000", at(11), &[moved])?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let listed = |store: &Store, key: &str| -> Result<Vec<String>> {
        Ok(store
            .thread_records(key)?
            .into_iter()
            .map(|found| found.pointer)
            .collect())
    };
    let expected = (listed(&whole, ITEM)?, listed(&whole, other)?);
    let found = (
        thread_of(&ruled, ITEM)?,
        thread_of(&ruled, other)?,
        ruled.thread_key_of(BOT)?,
    );
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(
        expected,
        (owned(&[PERSON]), owned(&[BOT])),
        "control: a whole index lists the comment under its newest thread"
    );
    assert_eq!(
        found,
        (
            (owned(&[PERSON]), 0),
            (Vec::new(), 1),
            Some(other.to_owned())
        )
    );
    Ok(())
}

/// A full and compact index over the same windows, including an uncited agent message.
fn ledger_pair(label: &str) -> Result<(std::path::PathBuf, Store, Store)> {
    let root = scratch(label)?;
    share(&DataDir::new(root.join("data")))?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let compact = built(&root, "compact", &kept(&[])?)?;
    assert!(
        tables(&compact)?.1.contains(&BOT.to_owned()),
        "control: bot must be noted"
    );
    Ok((root, whole, compact))
}

#[test]
fn noted_stored_matches_full_index_including_last_delivery() -> Result<()> {
    let (root, whole, compact) = ledger_pair("kept-stored-control")?;
    let expected = stored_fields(whole.stored(BOT)?.context("full index holds bot")?)?;
    let actual = stored_fields(compact.stored(BOT)?.context("compact index holds bot")?)?;
    assert_eq!(
        expected.1.as_deref(),
        Some("20261025T120000Z-0000"),
        "control"
    );
    assert_eq!(actual, expected);
    drop((whole, compact));
    remove_scratch(&root)
}

#[test]
fn noted_whole_thread_matches_full_index() -> Result<()> {
    let (root, whole, compact) = ledger_pair("kept-thread-stored-control")?;
    let read = |store: &Store| -> Result<Vec<_>> {
        whole_thread(store, ITEM)?
            .into_iter()
            .map(stored_fields)
            .collect()
    };
    let expected = read(&whole)?;
    let actual = read(&compact)?;
    assert!(
        expected.iter().any(|(_, _, json)| json.contains(BOT)),
        "control"
    );
    assert_eq!(actual, expected);
    drop((whole, compact));
    remove_scratch(&root)
}

#[test]
fn noted_authorship_matches_full_index() -> Result<()> {
    let (root, whole, compact) = ledger_pair("kept-authorship-control")?;
    let read = |store: &Store| -> Result<_> {
        let found = store.authorship(BOT)?.context("authorship")?;
        Ok((
            found.source,
            found.stream,
            found.thread_key,
            found.ts,
            found.author,
            found.author_id,
        ))
    };
    let expected = read(&whole)?;
    let actual = read(&compact)?;
    assert_eq!(expected.4.as_deref(), Some("ci[bot]"), "control");
    assert_eq!(actual, expected);
    drop((whole, compact));
    remove_scratch(&root)
}

#[test]
fn noted_delivered_between_matches_full_index() -> Result<()> {
    let (root, whole, compact) = ledger_pair("kept-delivered-control")?;
    let read = |store: &Store| -> Result<Vec<_>> {
        store
            .delivered_between(&["slack".to_owned()], at(12), at(12))?
            .into_iter()
            .map(stored_fields)
            .collect()
    };
    let expected = read(&whole)?;
    let actual = read(&compact)?;
    assert!(
        expected.iter().any(|(_, _, json)| json.contains(BOT)),
        "control"
    );
    assert_eq!(actual, expected);
    drop((whole, compact));
    remove_scratch(&root)
}

/// Only the newest noted version determines thread and time-range membership.
#[test]
fn noted_ledger_reads_exclude_old_thread_and_time_membership() -> Result<()> {
    let root = scratch("kept-ledger-newest-membership")?;
    let data = DataDir::new(root.join("data"));
    let other = "github:example-org/tasks#9";
    let first = comment(BOT, "ci[bot]", "old thread");
    let mut moved = comment(BOT, "ci[bot]", "moved and edited");
    moved.thread = Some(other.to_owned());
    moved.ts = at(13);
    window(&data, "20261025T100000Z-0000", at(10), &[first])?;
    window(&data, "20261025T110000Z-0000", at(11), &[moved])?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let compact = built(&root, "compact", &kept(&[])?)?;
    assert!(
        tables(&compact)?.1.contains(&BOT.to_owned()),
        "control: bot is noted"
    );
    for key in [ITEM, other] {
        let read = |store: &Store| -> Result<Vec<_>> {
            whole_thread(store, key)?
                .into_iter()
                .map(stored_fields)
                .collect()
        };
        assert_eq!(read(&compact)?, read(&whole)?, "thread {key}");
    }
    assert!(whole_thread(&compact, ITEM)?.is_empty(), "old thread");
    assert_eq!(whole_thread(&compact, other)?.len(), 1, "new thread");
    let old_range = compact.delivered_between(&["slack".to_owned()], at(12), at(12))?;
    assert!(old_range.is_empty(), "old timestamp: {old_range:?}");
    let new_range = compact.delivered_between(&["slack".to_owned()], at(13), at(13))?;
    assert_eq!(new_range.len(), 1, "new timestamp");
    drop((whole, compact));
    remove_scratch(&root)
}

/// Authorship comes from the newest version, not the first noted version.
#[test]
fn noted_authorship_uses_the_newest_versions_author() -> Result<()> {
    let root = scratch("kept-ledger-newest-author")?;
    let data = DataDir::new(root.join("data"));
    let mut old = comment(BOT, "old[bot]", "first");
    old.author_id = Some("old-id".to_owned());
    let mut new = comment(BOT, "new[bot]", "second");
    new.author_id = Some("new-id".to_owned());
    window(&data, "20261025T100000Z-0000", at(10), &[old])?;
    window(&data, "20261025T110000Z-0000", at(11), &[new])?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let compact = built(&root, "compact", &kept(&[])?)?;
    assert!(
        tables(&compact)?.1.contains(&BOT.to_owned()),
        "control: bot is noted"
    );
    let expected = whole.authorship(BOT)?.context("whole author")?;
    let actual = compact.authorship(BOT)?.context("compact author")?;
    assert_eq!(
        (actual.author, actual.author_id),
        (expected.author, expected.author_id)
    );
    assert_eq!(
        compact
            .authorship(BOT)?
            .context("compact author")?
            .author
            .as_deref(),
        Some("new[bot]"),
        "control: the newer author"
    );
    drop((whole, compact));
    remove_scratch(&root)
}
