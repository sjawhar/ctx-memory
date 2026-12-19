use super::*;
use crate::store::dropped::RuleName;
use rusqlite::ToSql;

#[test]
fn a_rebuild_holds_whole_what_the_rule_keeps_and_notes_what_it_drops() -> Result<()> {
    let root = scratch("kept-rule")?;
    share(&DataDir::new(root.join("data")))?;
    let ruled = tables(&built(&root, "ruled", &kept(&[])?)?)?;
    let whole = tables(&built(&root, "whole", &Keep::everything())?)?;
    remove_scratch(&root)?;

    assert_eq!(
        ruled,
        (owned(&[PERSON]), owned(&[BOT, COMMIT])),
        "the person's comment is held whole and the bot's comment and the commit are noted"
    );
    assert_eq!(
        whole,
        (owned(&[PERSON, BOT, COMMIT, BOT]), Vec::new()),
        "control: with no rule every version is held whole"
    );
    Ok(())
}

/// A cache from either schema-8 branch cannot be mistaken for the combined schema.
#[test]
fn a_schema_eight_cache_is_rebuilt_before_notes_are_read() -> Result<()> {
    let root = scratch("kept-schema-eight")?;
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("ruled"));
    share(&data)?;
    let old = built(&root, "ruled", &kept(&[])?)?;
    old.conn.pragma_update(None, "user_version", 8)?;
    drop(old);
    let rebuilt = Store::load(&data, &state, &kept(&[])?)?;
    assert!(rebuilt.rebuilt().is_some());
    assert!(tables(&rebuilt)?.1.contains(&BOT.to_owned()));
    assert_eq!(
        rebuilt
            .stored(BOT)?
            .context("bot missing")?
            .window
            .as_deref(),
        Some("20261025T120000Z-0000")
    );
    drop(rebuilt);
    let reused = Store::load(&data, &state, &kept(&[])?)?;
    assert!(reused.rebuilt().is_none());
    drop(reused);
    remove_scratch(&root)
}

#[test]
fn a_message_held_whole_after_noted_versions_keeps_them_in_replay_order() -> Result<()> {
    let root = scratch("kept-turn")?;
    let data = DataDir::new(root.join("data"));
    // The bot's comment is dropped until an edit names the person, which keeps it.
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(BOT, "ci[bot]", "lint passed"),
            comment(BOT, "ci[bot]", "lint passed again"),
        ],
    )?;
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        &[comment(BOT, "ci[bot]", "lint passed, @example-person")],
    )?;
    let whole = built(&root, "whole", &Keep::everything())?;
    // Built from the 10:00 window alone first, the index notes the comment, so the 11:00
    // window's edit holds noted versions whole.
    let early = DataDir::new(root.join("early"));
    window(
        &early,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(BOT, "ci[bot]", "lint passed"),
            comment(BOT, "ci[bot]", "lint passed again"),
        ],
    )?;
    let noted_first = tables(&Store::load(
        &early,
        &StateDir::new(root.join("early-state")),
        &kept(&[])?,
    )?)?
    .1;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let expected = (rows(&whole)?, reads(&whole, BOT)?);
    let found = (rows(&ruled)?, reads(&ruled, BOT)?);
    let noted = tables(&ruled)?.1;
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert_eq!(found, expected);
    assert_eq!(
        noted_first,
        owned(&[BOT]),
        "control: the comment is noted before its edit"
    );
    assert_eq!(expected.0.len(), 3, "control: three versions");
    assert!(noted.is_empty(), "{noted:?}");
    Ok(())
}

/// A note another release of ctx made under the tree's own settings is read back for this
/// release's rule to judge, as a note another rule made is: the rule's fingerprint hashes its
/// settings, not the code that judges by them, and that release may have dropped a message this
/// one keeps. Control: a note this release's rule made stays noted, and counts among the
/// messages the rule drops.
#[test]
fn a_note_another_release_made_under_the_same_settings_is_read_back() -> Result<()> {
    let root = scratch("kept-release")?;
    let data = DataDir::new(root.join("data"));
    // The bot's comment names `example-person`, whom the tree's rule keeps and the other drops,
    // so a store built under the other rule notes it.
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[
            comment(PERSON, "ada", "looks fine"),
            comment(BOT, "ci[bot]", "lint passed, @example-person"),
        ],
    )?;
    let fingerprint = rule(RULE)?.fingerprint();
    let other = Keep::with(rule(OTHER_RULE)?, BTreeSet::new());
    let judged = |label: &str, name: &dyn ToSql| -> Result<(Vec<String>, usize)> {
        let noted = built(&root, label, &other)?;
        noted.conn.execute("UPDATE dropped SET rule = ?1", [name])?;
        drop(noted);
        let store = built(&root, label, &kept(&[])?)?;
        thread_of(&store, ITEM)
    };
    // The name a release that named a rule by its settings alone recorded for the tree's rule.
    let released = judged("released", &format!("{fingerprint:016x}"));
    let own = judged("own", &RuleName::of(fingerprint));
    remove_scratch(&root)?;

    assert_eq!(
        own?,
        (owned(&[PERSON]), 1),
        "control: a note this release's rule made counts among the messages the rule drops"
    );
    assert_eq!(
        released?,
        (owned(&[PERSON, BOT]), 0),
        "a note another release made is read back for this release's rule to judge"
    );
    Ok(())
}

#[test]
fn a_window_read_into_a_built_store_notes_what_the_rule_drops() -> Result<()> {
    let root = scratch("kept-later")?;
    let data = DataDir::new(root.join("data"));
    window(
        &data,
        "20261025T100000Z-0000",
        at(10),
        &[comment(PERSON, "ada", "looks fine")],
    )?;
    drop(built(&root, "ruled", &kept(&[])?)?);
    window(
        &data,
        "20261025T110000Z-0000",
        at(11),
        &[comment(BOT, "ci[bot]", "lint passed")],
    )?;
    let store = built(&root, "ruled", &kept(&[])?)?;
    let found = tables(&store)?;
    let text = store.get(&pointer(BOT)?)?.map(|found| found.text);
    drop(store);
    remove_scratch(&root)?;

    assert_eq!(found, (owned(&[PERSON]), owned(&[BOT])));
    assert_eq!(text.as_deref(), Some("lint passed"));
    Ok(())
}

/// A live resolution of a noted message reads its noted versions back before it adds its own.
#[test]
fn a_live_resolution_of_a_noted_message_reads_its_versions_back_first() -> Result<()> {
    let root = scratch("kept-live")?;
    share(&DataDir::new(root.join("data")))?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let noted_before = tables(&ruled)?.1;
    let live = comment(BOT, "ci[bot]", "lint passed, resolved live");
    for store in [&whole, &ruled] {
        store.put_all("github", std::slice::from_ref(&live), at(14))?;
    }
    let (found, expected) = (reads(&ruled, BOT)?, reads(&whole, BOT)?);
    let of_bot = |store: &Store| -> Result<Vec<String>> {
        let mut rows = rows(store)?;
        rows.retain(|row| row.starts_with(BOT));
        Ok(rows)
    };
    let (found_rows, expected_rows) = (of_bot(&ruled)?, of_bot(&whole)?);
    drop((whole, ruled));
    remove_scratch(&root)?;

    assert!(
        noted_before.contains(&BOT.to_owned()),
        "control: the bot's comment is noted before the live resolution: {noted_before:?}"
    );
    assert_eq!(found, expected);
    assert_eq!(
        expected.2.len(),
        3,
        "control: two noted versions and the live one"
    );
    assert_eq!(found_rows, expected_rows, "in the same rowid order");
    Ok(())
}

/// A share of `windows` windows of `per` messages, one in four of them the person's comment
/// and, with `bots`, the other three a bot's comment of 2,000 characters that names nobody.
fn mostly_bots(data: &DataDir, windows: u32, per: u32, bots: bool) -> Result<()> {
    let filler: String = "the pipeline finished and every check passed "
        .chars()
        .cycle()
        .take(2_000)
        .collect();
    for index in 0..windows {
        let generated_at = at(0) + chrono::Duration::minutes(15 * i64::from(index));
        let id = format!("{}-0000", generated_at.format("%Y%m%dT%H%M%SZ"));
        let records = (0..per)
            .filter(|number| bots || number % 4 == 0)
            .map(|number| {
                let pointer = format!("github:example-org/tasks#{index}/comment/{number}");
                if number % 4 == 0 {
                    comment(&pointer, "ada", &format!("looks fine {index}.{number}"))
                } else {
                    comment(&pointer, "ci[bot]", &format!("{filler} {index}.{number}"))
                }
            })
            .collect::<Vec<_>>();
        window(data, &id, generated_at, &records)?;
    }
    Ok(())
}

/// The bytes of the store a test built in `label` under `root`.
fn store_bytes(root: &Path, label: &str) -> Result<u64> {
    let path = root.join(label).join("store.sqlite3");
    Ok(std::fs::metadata(&path)
        .with_context(|| format!("reading {}", path.display()))?
        .len())
}

/// The index of a share whose bots' comments the rule drops is the index of the person's
/// comments alone, the same rows in the same order, and a note of at most 512 bytes for each
/// comment it drops.
#[test]
fn a_share_of_mostly_dropped_messages_rebuilds_smaller_and_row_equal_for_kept_ones() -> Result<()> {
    let root = scratch("kept-size")?;
    mostly_bots(&DataDir::new(root.join("data")), 40, 40, true)?;
    let alone = root.join("alone");
    mostly_bots(&DataDir::new(alone.join("data")), 40, 40, false)?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let ruled = built(&root, "ruled", &kept(&[])?)?;
    let persons = built(&alone, "whole", &Keep::everything())?;
    let (whole_rows, ruled_rows, person_rows) = (rows(&whole)?, rows(&ruled)?, rows(&persons)?);
    let noted = tables(&ruled)?.1.len();
    drop((whole, ruled, persons));
    let (whole_bytes, ruled_bytes, person_bytes) = (
        store_bytes(&root, "whole")?,
        store_bytes(&root, "ruled")?,
        store_bytes(&alone, "whole")?,
    );
    remove_scratch(&root)?;

    let whole_kept_rows = whole_rows
        .into_iter()
        .filter(|row| !row.contains("ci[bot]"))
        .collect::<Vec<_>>();
    assert_eq!(
        ruled_rows, whole_kept_rows,
        "the kept rows are a whole replay's, in its order"
    );
    assert_eq!(ruled_rows, person_rows);
    assert_eq!((ruled_rows.len(), noted), (400, 1_200));
    assert!(
        person_bytes <= ruled_bytes && ruled_bytes <= person_bytes + 1_200 * 512,
        "the index of the person's comments alone is {person_bytes} bytes and the ruled index \
         {ruled_bytes}; a whole one is {whole_bytes}"
    );
    assert!(
        ruled_bytes * 4 < whole_bytes,
        "control: the bots' comments are most of a whole index, {whole_bytes} bytes against \
         {ruled_bytes}"
    );
    Ok(())
}

/// Once context promotes a note, a later dropped edit of the same pointer must also stay whole.
/// Otherwise `stored` would choose an older held version and ignore the newer noted one.
#[test]
fn a_dropped_edit_after_context_promotion_stays_whole() -> Result<()> {
    let root = scratch("kept-context-later-edit")?;
    let data = DataDir::new(root.join("data"));
    share(&data)?;
    let whole = built(&root, "whole", &Keep::everything())?;
    let compact = built(&root, "compact", &kept(&[])?)?;
    assert!(
        tables(&compact)?.1.contains(&BOT.to_owned()),
        "control: initially noted"
    );
    let mut context = comment(BOT, "ci[bot]", "lint passed on every target");
    context.context = true;
    window(&data, "20261025T130000Z-0000", at(13), &[context])?;
    window(
        &data,
        "20261025T140000Z-0000",
        at(14),
        &[comment(BOT, "ci[bot]", "an unattended later edit")],
    )?;
    whole.read_share(&data, &Keep::everything())?;
    compact.read_share(&data, &kept(&[])?)?;
    let expected = stored_fields(whole.stored(BOT)?.context("whole bot")?)?;
    let actual = stored_fields(compact.stored(BOT)?.context("compact bot")?)?;
    assert_eq!(actual, expected);
    assert!(actual.2.contains("an unattended later edit"));
    assert!(!tables(&compact)?.1.contains(&BOT.to_owned()));
    drop((whole, compact));
    remove_scratch(&root)
}
