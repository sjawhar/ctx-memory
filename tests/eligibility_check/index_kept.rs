//! The record index holds whole what the eligibility rule keeps and what the tree cites, and
//! notes every other message by the window that holds it; `ctx` answers each read of a noted
//! message from that window, as it did when the index held every message whole.

use rusqlite::{Connection, OpenFlags};

use super::*;

/// A sentence long enough for a quote check, which the bot's comment that names nobody says.
const BOT_TEXT: &str = "lint passed on every target and the release build is green";

/// The pointers of the record table and of the noted messages in the fixture's store, sorted.
fn tables(fixture: &Fixture) -> Result<(Vec<String>, Vec<String>)> {
    let store = Connection::open_with_flags(
        fixture.path("state/example/store.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let pointers = |sql: &str| -> Result<Vec<String>> {
        Ok(store
            .prepare(sql)?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?)
    };
    Ok((
        pointers("SELECT DISTINCT pointer FROM record ORDER BY pointer")?,
        pointers("SELECT DISTINCT pointer FROM dropped ORDER BY pointer")?,
    ))
}

/// The fixture with the bot's comment that names nobody saying [`BOT_TEXT`].
fn bot_fixture(label: &str) -> Result<Fixture> {
    let fixture = Fixture::new(label, false)?;
    fixture.edit_records(|records| {
        for record in records.iter_mut() {
            if is_record_of(record, PLAIN_BOT_COMMENT) {
                *record
                    .pointer_mut("/record/text")
                    .context("the bot's comment's text")? = json!(BOT_TEXT);
            }
        }
        Ok(())
    })?;
    Ok(fixture)
}

/// A decision whose one quote, `quote`, is taken from the bot's comment that names nobody.
fn citing(fixture: &Fixture, quote: &str) -> Result<()> {
    std::fs::create_dir_all(fixture.path("tree/decisions"))?;
    fixture.write(
        "tree/decisions/release.md",
        &format!(
            "---\ntype: decision\nstatus: open\nquotes:\n  - quote: \"{quote}\"\n    source: \"{PLAIN_BOT_COMMENT}\"\n    tier: 1\n---\nThe release goes ahead.\n"
        ),
    )?;
    Ok(())
}

/// `ctx --json` and `arguments` on the fixture, as JSON, with its exit code.
fn json_of(fixture: &Fixture, arguments: &[&str]) -> Result<(Value, Option<i32>)> {
    let output = fixture.ctx(&[&["--json"], arguments].concat())?;
    let value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("parsing ctx {arguments:?}: {}", stdout(&output)))?;
    Ok((value, output.status.code()))
}

/// The bot's comment that names the person, which the rule keeps.
const NAMED_BOT_COMMENT: &str = "github:example-org/tasks#7/comment/12";

/// The person's commit, which the rule drops.
const COMMIT: &str = "github:example-org/tasks@d56570d";

/// `pointers`, owned and sorted, as [`tables`] lists them.
fn sorted(pointers: &[&str]) -> Vec<String> {
    let mut sorted: Vec<String> = pointers
        .iter()
        .map(|pointer| (*pointer).to_owned())
        .collect();
    sorted.sort();
    sorted
}

/// The pointers this window holds, sorted: the person's comment, both bots' comments and the
/// commit.
fn every_pointer() -> Vec<String> {
    sorted(&[PERSON_COMMENT, NAMED_BOT_COMMENT, PLAIN_BOT_COMMENT, COMMIT])
}

/// The rule drops the bot's comment that names nobody and the commit, so the index notes them
/// without their body; `ctx thread` counts the dropped comment as before, and `ctx resolve`
/// answers it from its window and writes nothing into the index. Control: with no
/// `person_login` the index holds every message whole.
#[test]
fn the_index_notes_what_the_rule_drops_and_answers_it_from_the_window() -> Result<()> {
    let fixture = bot_fixture("index-kept-noted")?;
    let (thread, thread_exit) = json_of(&fixture, &["thread", "github:example-org/tasks#7"])?;
    let built = tables(&fixture)?;
    let (resolved, resolve_exit) = json_of(&fixture, &["resolve", PLAIN_BOT_COMMENT])?;
    let after = tables(&fixture)?;

    let unruled = bot_fixture("index-kept-unruled")?;
    unruled.write(
        "tree/ctx.toml",
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
    )?;
    json_of(&unruled, &["thread", "github:example-org/tasks#7"])?;
    let unruled_tables = tables(&unruled)?;

    assert_eq!((thread_exit, resolve_exit), (Some(0), Some(0)));
    assert_eq!(
        (
            thread.pointer("/data/threads/0/stored_messages"),
            thread.pointer("/data/threads/0/dropped_messages")
        ),
        (Some(&json!(2)), Some(&json!(1))),
        "{thread}"
    );
    assert_eq!(
        built,
        (
            sorted(&[PERSON_COMMENT, NAMED_BOT_COMMENT]),
            sorted(&[PLAIN_BOT_COMMENT, COMMIT])
        )
    );
    let text = resolved
        .pointer("/data/results/0/text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(text.contains(BOT_TEXT), "{resolved}");
    assert_eq!(after, built, "the resolve wrote nothing into the index");
    assert_eq!(unruled_tables, (every_pointer(), Vec::new()), "control");
    Ok(())
}

/// A message the tree cites is held whole whatever the rule says: the index a thread read builds
/// holds it before anything reads it, and `ctx cite verify` then checks a quote taken from it.
/// Control: a quote it does not say is broken.
#[test]
fn a_cited_message_the_rule_drops_is_held_whole_and_its_quote_verifies() -> Result<()> {
    let fixture = bot_fixture("index-kept-cited")?;
    citing(&fixture, "the release build is green")?;
    // A thread read builds the index and reads nothing back, as the first test here shows.
    let (_, built_exit) = json_of(&fixture, &["thread", "github:example-org/tasks#7"])?;
    let built = tables(&fixture)?;
    let (verified, exit) = json_of(&fixture, &["cite", "verify"])?;

    let wrong = bot_fixture("index-kept-cited-wrong")?;
    citing(&wrong, "the release build is red today")?;
    let (refused, refused_exit) = json_of(&wrong, &["cite", "verify"])?;

    assert_eq!(built_exit, Some(0));
    assert!(
        built.0.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "the cited comment is held whole as the index is built: {built:?}"
    );
    assert_eq!(
        built.1,
        vec![COMMIT.to_owned()],
        "the commit nothing cites is noted"
    );
    assert_eq!(exit, Some(0), "{verified}");
    assert_eq!(
        verified.pointer("/data/checked"),
        Some(&json!(1)),
        "{verified}"
    );
    assert_eq!(
        verified.pointer("/data/broken"),
        Some(&json!([])),
        "{verified}"
    );
    assert_eq!(refused_exit, Some(1), "control: {refused}");
    assert_eq!(
        refused.pointer("/data/broken/0/pointer"),
        Some(&json!(PLAIN_BOT_COMMENT)),
        "control: {refused}"
    );
    Ok(())
}

/// A tree that refuses its rule's settings keeps every message whole: `ctx cite verify`, which
/// judges no message, checks a quote taken from a bot's comment as it did before the index kept
/// by the rule, and `ctx thread`, which judges messages, still reports the refusal.
#[test]
fn a_refused_rule_keeps_every_message_whole_and_verify_still_checks() -> Result<()> {
    let fixture = bot_fixture("index-kept-refused")?;
    fixture.write(
        "tree/ctx.toml",
        &config().replace("\"example-person\"", "\"\""),
    )?;
    citing(&fixture, "the release build is green")?;
    let (verified, exit) = json_of(&fixture, &["cite", "verify"])?;
    let built = tables(&fixture)?;
    let thread = fixture.ctx(&["thread", "github:example-org/tasks#7"])?;
    let said = format!(
        "{}{}",
        stdout(&thread),
        String::from_utf8_lossy(&thread.stderr)
    );

    assert_eq!(exit, Some(0), "{verified}");
    assert_eq!(
        verified.pointer("/data/broken"),
        Some(&json!([])),
        "{verified}"
    );
    assert_eq!(
        built,
        (every_pointer(), Vec::new()),
        "every message is held whole"
    );
    assert_ne!(thread.status.code(), Some(0), "{said}");
    assert!(said.contains("person_login"), "{said}");
    Ok(())
}

/// A record written after the index was built may cite a message the index notes without its
/// body. The next command's load holds that message whole, as a rebuild under the citation
/// would, so `ctx cite verify`, `ctx resolve` and `ctx thread --unit` then answer from the
/// index alone: with the window that holds it unreadable, they answer as before. Control: a
/// quote it does not say is still broken.
#[test]
fn a_citation_written_after_the_index_was_built_holds_its_message_whole() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = bot_fixture("index-kept-later")?;
    json_of(&fixture, &["thread", "github:example-org/tasks#7"])?;
    let built = tables(&fixture)?;
    citing(&fixture, "the release build is green")?;
    let (verified, exit) = json_of(&fixture, &["cite", "verify"])?;
    let after = tables(&fixture)?;

    let records = fixture.window_file("records.jsonl");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
    let unreadable = std::fs::read(&records).is_err();
    let (closed_verified, closed_exit) = json_of(&fixture, &["cite", "verify"])?;
    let resolved = fixture.ctx(&["resolve", PLAIN_BOT_COMMENT])?;
    let unit = fixture.ctx(&["thread", "--unit", "github:example-org/tasks#7"])?;
    citing(&fixture, "the release build is red today")?;
    let (wrong, wrong_exit) = json_of(&fixture, &["cite", "verify"])?;
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;

    assert!(built.1.contains(&PLAIN_BOT_COMMENT.to_owned()), "{built:?}");
    assert_eq!(exit, Some(0), "{verified}");
    assert_eq!(
        verified.pointer("/data/checked"),
        Some(&json!(1)),
        "{verified}"
    );
    assert!(
        after.0.contains(&PLAIN_BOT_COMMENT.to_owned())
            && !after.1.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "the cited comment is still noted: {after:?}"
    );
    assert!(unreadable, "control: a window's records can still be read");
    assert_eq!(closed_exit, Some(0), "{closed_verified}");
    assert_eq!(
        closed_verified.pointer("/data/broken"),
        Some(&json!([])),
        "{closed_verified}"
    );
    assert!(
        resolved.status.success() && stdout(&resolved).contains(BOT_TEXT),
        "resolve with the windows unreadable: {}",
        stdout(&resolved)
    );
    assert!(
        unit.status.success(),
        "thread --unit with the windows unreadable: {}",
        String::from_utf8_lossy(&unit.stderr)
    );
    assert_eq!(wrong_exit, Some(1), "control: {wrong}");
    assert_eq!(
        wrong.pointer("/data/broken/0/pointer"),
        Some(&json!(PLAIN_BOT_COMMENT)),
        "control: {wrong}"
    );
    Ok(())
}

/// A citation that arrives while the window holding the message it cites cannot be read leaves
/// that message noted: the command goes on and says on standard error which message stays noted
/// and which file could not be read, a read of another message answers, and a read of that
/// message fails naming the file. Once the file can be read again, the next command holds the
/// message whole.
#[test]
fn a_citation_whose_window_cannot_be_read_leaves_its_message_noted_until_it_can() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let fixture = bot_fixture("index-kept-cited-unreadable")?;
    json_of(&fixture, &["thread", "github:example-org/tasks#7"])?;
    let built = tables(&fixture)?;
    citing(&fixture, "the release build is green")?;
    let records = fixture.window_file("records.jsonl");
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o000))?;
    let unreadable = std::fs::read(&records).is_err();
    let person = fixture.ctx(&["resolve", PERSON_COMMENT])?;
    let bot = fixture.ctx(&["resolve", PLAIN_BOT_COMMENT])?;
    let while_closed = tables(&fixture)?;
    std::fs::set_permissions(&records, std::fs::Permissions::from_mode(0o644))?;
    let (verified, exit) = json_of(&fixture, &["cite", "verify"])?;
    let after = tables(&fixture)?;

    assert!(built.1.contains(&PLAIN_BOT_COMMENT.to_owned()), "{built:?}");
    assert!(
        unreadable,
        "control: the window's records can still be read"
    );
    let warned = String::from_utf8_lossy(&person.stderr);
    assert!(
        person.status.success(),
        "a read of another message must answer: {warned}"
    );
    assert_eq!(
        warned
            .matches(&format!("{PLAIN_BOT_COMMENT} stays noted without its body"))
            .count(),
        1,
        "the command must say once which message stays noted: {warned}"
    );
    assert!(
        warned.contains(&records.display().to_string()),
        "the command must say which file it could not read: {warned}"
    );
    let failed = String::from_utf8_lossy(&bot.stderr);
    assert!(
        !bot.status.success() && failed.contains(&records.display().to_string()),
        "a read of the message must fail naming the file: {failed}"
    );
    assert!(
        while_closed.1.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "{while_closed:?}"
    );
    assert_eq!(exit, Some(0), "{verified}");
    assert!(
        after.0.contains(&PLAIN_BOT_COMMENT.to_owned())
            && !after.1.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "the next command must hold the message whole: {after:?}"
    );
    Ok(())
}

/// A record changed since the last command makes the next command hold whole what it cites,
/// which writes. While another process holds the index's write lock for ten seconds, that write
/// gives up after SQLite's five seconds and waits for the next command, said on standard error,
/// and the read answers while the lock is still held. The next command then holds the cited
/// message whole.
#[test]
fn a_read_answers_under_another_writer_after_a_record_changed() -> Result<()> {
    use std::time::{Duration, Instant};
    let fixture = bot_fixture("index-kept-busy-citation")?;
    json_of(&fixture, &["thread", "github:example-org/tasks#7"])?;
    let built = tables(&fixture)?;
    citing(&fixture, "the release build is green")?;
    let store = fixture.path("state/example/store.sqlite3");
    let held_for = Duration::from_secs(10);
    let (taken, wait_for_it) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || -> Result<()> {
        let index = Connection::open(&store)?;
        index.execute_batch("BEGIN IMMEDIATE")?;
        taken
            .send(())
            .map_err(|_| anyhow::anyhow!("nobody waits for the lock"))?;
        std::thread::sleep(held_for);
        index.execute_batch("ROLLBACK")?;
        Ok(())
    });
    wait_for_it.recv()?;
    let started = Instant::now();
    let resolved = fixture.ctx(&["resolve", PERSON_COMMENT]);
    let took = started.elapsed();
    holder
        .join()
        .map_err(|_| anyhow::anyhow!("the holder panicked"))??;
    let resolved = resolved?;
    let while_held = tables(&fixture)?;
    let (verified, exit) = json_of(&fixture, &["cite", "verify"])?;
    let after = tables(&fixture)?;

    assert!(built.1.contains(&PLAIN_BOT_COMMENT.to_owned()), "{built:?}");
    let warned = String::from_utf8_lossy(&resolved.stderr);
    assert!(
        resolved.status.success() && stdout(&resolved).contains("looks fine"),
        "the read must answer: {} {warned}",
        stdout(&resolved)
    );
    assert!(
        took < std::time::Duration::from_secs(2),
        "a bookkeeping write must not wait for the lock: the read took {took:?}"
    );
    assert_eq!(
        warned.matches("waits for the next load").count(),
        1,
        "the command says once which step waits: {warned}"
    );
    assert!(
        while_held.1.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "control: the cited comment is still noted after the read: {while_held:?}"
    );
    assert_eq!(exit, Some(0), "{verified}");
    assert!(
        after.0.contains(&PLAIN_BOT_COMMENT.to_owned())
            && !after.1.contains(&PLAIN_BOT_COMMENT.to_owned()),
        "the next command holds the cited comment whole: {after:?}"
    );
    Ok(())
}

/// The person's mail of the fixture's Gmail thread, long enough to be quoted.
const OWN_TEXT: &str = "Closed as completed once the fix landed on the release branch, see OPS-71.";

/// The text of the fixture's other dropped mail, whose long s keeps the rule dropping it: a
/// second source of the same thread, read from its window as the index notes it.
const OTHER_TEXT: &str =
    "Lint passed for OPS-74 on the release branch, cc @example-perſon for the release note.";

/// A noted mail of a Gmail thread whose line was removed from its window by hand is left out of
/// the quote check of another mail of that thread, which the index holds whole. A quote found in
/// the mails that can be read verifies, and standard error names the mail left out and its
/// window. A quote found in none of them fails, naming that mail, and never passes.
#[test]
fn a_gmail_sibling_removed_by_hand_does_not_break_the_quote_check_of_another_mail() -> Result<()> {
    use super::thread_rule::{mail_window, BOT_ON_A_MENTION, LONG_S, MAIL_THREAD, OWN_THREAD};
    let fixture = mail_window()?;
    fixture.edit_records(|records| {
        for record in records.iter_mut() {
            let text = if is_record_of(record, OWN_THREAD) {
                OWN_TEXT
            } else if is_record_of(record, LONG_S) {
                OTHER_TEXT
            } else {
                continue;
            };
            *record
                .pointer_mut("/record/text")
                .context("a mail's text")? = json!(text);
        }
        Ok(())
    })?;
    let quoting = |claims: &[(&str, &str)]| -> Result<()> {
        std::fs::create_dir_all(fixture.path("tree/decisions"))?;
        let mut written = String::new();
        for (quote, source) in claims {
            use std::fmt::Write as _;
            writeln!(
                written,
                "  - quote: \"{quote}\"\n    source: \"{source}\"\n    tier: 1"
            )?;
        }
        fixture.write(
            "tree/decisions/closed.md",
            &format!(
                "---\ntype: decision\nstatus: open\nquotes:\n{written}---\nThe crash is fixed.\n"
            ),
        )?;
        Ok(())
    };
    json_of(&fixture, &["thread", MAIL_THREAD])?;
    let built = tables(&fixture)?;
    fixture.edit_records(|records| {
        records.retain(|record| !is_record_of(record, BOT_ON_A_MENTION));
        Ok(())
    })?;
    // Two claims, on the two mails of the thread that can be read: the line that names the mail
    // neither read could give is said once for the check, not once for each thread read.
    quoting(&[(OWN_TEXT, OWN_THREAD), (OTHER_TEXT, LONG_S)])?;
    let held = fixture.ctx(&["--json", "cite", "verify"])?;
    quoting(&[(
        "Reopened because the fix never landed on the release branch at all.",
        OWN_THREAD,
    )])?;
    let (wrong, wrong_exit) = json_of(&fixture, &["cite", "verify"])?;

    assert!(
        built.0.contains(&OWN_THREAD.to_owned()) && built.1.contains(&BOT_ON_A_MENTION.to_owned()),
        "control: the person's mail is held whole and the bot's noted: {built:?}"
    );
    let warned = String::from_utf8_lossy(&held.stderr);
    assert_eq!(
        held.status.code(),
        Some(0),
        "a quote found in the mails that can be read verifies: {} {warned}",
        stdout(&held)
    );
    assert_eq!(
        warned
            .matches(&format!(
                "ctx: left out of a thread this record quotes, as it cannot be read: {BOT_ON_A_MENTION}"
            ))
            .count(),
        1,
        "standard error names the mail left out once for the check: {warned}"
    );
    assert!(
        warned.contains(&format!("is not in window {WINDOW}")),
        "standard error names the window it could not read: {warned}"
    );
    assert_eq!(wrong_exit, Some(1), "a quote found nowhere fails: {wrong}");
    let why = wrong
        .pointer("/data/broken/0/why")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(
        why.contains("could not be read") && why.contains(BOT_ON_A_MENTION),
        "the finding names the mail that could not be read: {wrong}"
    );
    Ok(())
}
