//! A copy's record index holds whole what its tree's eligibility rule keeps and what the tree
//! cites, and notes every other message by the window that holds it; the copy's writes, starts
//! and follow passes answer as a copy whose index held every message whole does.

use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::config::StateDir;

use crate::fixtures::{good_record, put_body, within};
use crate::support;
use crate::support::{commit, fixture_clone, git, remove_fixture, Server};

/// A copy whose tree cites the bot's comment 13 in one window that also holds a person's comment
/// 11 and the bot's comment 14, which nothing cites; its index is `state`.
fn cited_at_start_fixture() -> Result<(support::FixtureTree, StateDir)> {
    let tree = fixture_clone("index-cited-at-start")?;
    let root = tree.parent().context("the fixture has a root")?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "{config}\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n"
        ),
    )?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(
        tree.join("decisions/cited.md"),
        "---\ntype: decision\nstatus: open\ntitle: Cites a bot\n---\nThe bot said so in github:example-org/tasks#7/comment/13.\n",
    )?;
    git(&tree, &["add", "."])?;
    commit(&tree, "cite a bot's comment")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let comment = |number: u32, author: &str| {
        format!(
            "{{\"source\":\"github\",\"record\":{{\"pointer\":\"github:example-org/tasks#7/comment/{number}\",\"stream\":\"github:example-org/tasks\",\"ts\":\"2026-01-01T23:00:00Z\",\"label\":\"comment\",\"author\":\"{author}\",\"text\":\"comment {number} confirms the release is green\"}}}}\n"
        )
    };
    let window = root.join("data/windows/20260102T000000Z-0001");
    std::fs::create_dir_all(&window)?;
    std::fs::write(
        window.join("manifest.json"),
        "{\"version\":1,\"window\":\"20260102T000000Z-0001\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{},\"warnings\":[],\"exit_status\":\"ok\"}\n",
    )?;
    std::fs::write(
        window.join("records.jsonl"),
        [
            comment(11, "ada"),
            comment(13, "ci[bot]"),
            comment(14, "ci[bot]"),
        ]
        .concat(),
    )?;
    std::fs::write(window.join("rendered.md"), "# window\n")?;
    let state = StateDir::new(root.join("state/server-write"));
    Ok((tree, state))
}

/// How many versions of `pointer` the index at `state` notes without their body, and how many
/// it holds whole.
fn noted_and_whole(state: &StateDir, pointer: &str) -> Result<(i64, i64)> {
    let index = rusqlite::Connection::open_with_flags(
        state.store(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    let count = |table: &str| -> Result<i64> {
        Ok(index.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE pointer = ?1"),
            [pointer],
            |row| row.get(0),
        )?)
    };
    Ok((count("dropped")?, count("record")?))
}

/// At startup a copy holds a cited bot comment whole and notes an uncited one. A write that
/// quotes the noted comment wrongly is refused and leaves it noted; a write that quotes it
/// rightly is published, and the copy then holds it whole, as the tree now cites it.
#[test]
fn a_copy_builds_its_index_holding_whole_what_the_tree_cites() -> Result<()> {
    const LATE: &str = "github:example-org/tasks#7/comment/14";
    let (tree, state) = cited_at_start_fixture()?;

    let server = Server::start(&tree, &["--pull-interval", "600"])?;
    let tables = (|| -> Result<(Vec<String>, Vec<String>)> {
        let index = rusqlite::Connection::open_with_flags(
            state.store(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let pointers = |sql: &str| -> Result<Vec<String>> {
            Ok(index
                .prepare(sql)?
                .query_map([], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<String>>>()?)
        };
        Ok((
            pointers(
                "SELECT DISTINCT pointer FROM record WHERE scheme = 'github' ORDER BY pointer",
            )?,
            pointers("SELECT DISTINCT pointer FROM dropped ORDER BY pointer")?,
        ))
    })();
    let citing = good_record()
        .replace("echo:C0EXAMPLE01/record", LATE)
        .replace(
            "echo C0EXAMPLE01",
            "comment 14 confirms the release is green",
        );
    let wrong = citing.replace(
        "comment 14 confirms the release is green",
        "comment 14 confirms the release is red",
    );
    let rejected = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/wrong-late.md", &wrong, "session-late-wrong"),
    )?;
    let after_refusal = noted_and_whole(&state, LATE);
    let accepted = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/late.md", &citing, "session-late"),
    )?;
    let after_write = noted_and_whole(&state, LATE);
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(rejected.status, 422, "wrong quotation: {}", rejected.body);
    let quote_refused = rejected
        .field("findings")?
        .as_array()
        .is_some_and(|findings| {
            findings
                .iter()
                .any(|finding| finding.get("kind").and_then(Value::as_str) == Some("quote"))
        });
    assert!(
        quote_refused,
        "the wrong quotation must cause a quote finding: {}",
        rejected.body
    );
    assert_eq!(
        after_refusal?,
        (1, 0),
        "a refused write must leave the note as it was"
    );
    assert_eq!(accepted.status, 200, "valid quotation: {}", accepted.body);
    assert_eq!(
        after_write?,
        (0, 1),
        "a published citation must hold the message whole"
    );
    assert_eq!(
        tables?,
        (
            vec![
                "github:example-org/tasks#7/comment/11".to_owned(),
                "github:example-org/tasks#7/comment/13".to_owned(),
            ],
            vec![LATE.to_owned()],
        )
    );
    Ok(())
}

/// A copy whose index is removed, as the restore step after a hand edit of the share says,
/// rebuilds it at its next follow pass holding whole what the tree cites, as its start did.
/// Control: before the removal the cited comment is held whole and the uncited one noted.
#[test]
fn a_follow_pass_that_rebuilds_the_index_holds_whole_what_the_tree_cites() -> Result<()> {
    const CITED: &str = "github:example-org/tasks#7/comment/13";
    const UNCITED: &str = "github:example-org/tasks#7/comment/14";
    let (tree, state) = cited_at_start_fixture()?;

    let server = Server::start(&tree, &["--pull-interval", "1"])?;
    let at_start = (
        noted_and_whole(&state, CITED),
        noted_and_whole(&state, UNCITED),
    );
    let store = state.store();
    let mut removed = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", store.display()));
        if path.exists() {
            std::fs::remove_file(&path)?;
            removed.push(path);
        }
    }
    let rebuilt = within(30, || {
        if !store.is_file() {
            return Ok(None);
        }
        Ok(noted_and_whole(&state, UNCITED)
            .ok()
            .filter(|uncited| uncited.0 > 0)
            .map(|_| ()))
    });
    let after = (
        noted_and_whole(&state, CITED),
        noted_and_whole(&state, UNCITED),
    );
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(
        (at_start.0?, at_start.1?),
        ((0, 1), (1, 0)),
        "control: the start's build"
    );
    assert!(!removed.is_empty(), "control: no index was removed");
    rebuilt.context("no follow pass rebuilt the removed index")?;
    assert_eq!(
        (after.0?, after.1?),
        ((0, 1), (1, 0)),
        "the rebuilt index must hold the cited comment whole and note the uncited one"
    );
    Ok(())
}

/// The start's build notes the digest of every record's citations before the copy takes a
/// request, so the first command after a start reads no record's citations while it holds the
/// tree. Control: the index notes a message, so the citations are looked at.
#[test]
fn a_copy_notes_every_records_citations_before_it_takes_a_request() -> Result<()> {
    let (tree, state) = cited_at_start_fixture()?;
    let mut expected: Vec<String> = ctx_memory::context::Context::open(&tree)?
        .tree
        .docs
        .iter()
        .map(|document| document.rel.to_string_lossy().into_owned())
        .collect();
    expected.sort();

    let server = Server::start(&tree, &["--pull-interval", "600"])?;
    let held = (|| -> Result<(Vec<String>, (i64, i64))> {
        let index = rusqlite::Connection::open_with_flags(
            state.store(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?;
        let paths = index
            .prepare("SELECT path FROM cited_record ORDER BY path")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        Ok((
            paths,
            noted_and_whole(&state, "github:example-org/tasks#7/comment/14")?,
        ))
    })();
    drop(server);
    remove_fixture(&tree)?;

    let (paths, uncited) = held?;
    assert_eq!(uncited, (1, 0), "control: the index notes a message");
    assert!(
        expected.iter().any(|path| path == "decisions/cited.md"),
        "control: the tree's records: {expected:?}"
    );
    assert_eq!(
        paths, expected,
        "every record's citations must be noted before the first request"
    );
    Ok(())
}

/// The person's mail of [`gmail_thread_fixture`]'s thread, which the rule keeps.
const OWN_MAIL: &str = "gmail:aaaaaaaaaaaaaaaa";

/// A bot's mail of that thread, which the rule drops.
const BOT_MAIL: &str = "gmail:cccccccccccccccc";

/// The person's mail's text, long enough to be quoted.
const OWN_MAIL_TEXT: &str = "Closed as completed once the fix landed on the release branch.";

/// A copy whose tree rules GitHub's notification mail, with one window holding two mails of one
/// Gmail thread, and that window's records file: the person's mail, on a thread the person
/// opened, and a bot's, on a thread that mentions the person, naming nobody.
fn gmail_thread_fixture() -> Result<(support::FixtureTree, PathBuf)> {
    let tree = fixture_clone("index-gmail-thread")?;
    let root = tree.parent().context("the fixture has a root")?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "{config}\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\ngithub_notification_rule = \"eligible-only\"\n"
        ),
    )?;
    git(&tree, &["add", "."])?;
    commit(&tree, "read the person's mail")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let mail = |pointer: &str, minute: u32, reasons: &str, sender: &str, text: &str| {
        let id = pointer.trim_start_matches("gmail:");
        let line = json!({"source": "mail", "record": {"pointer": pointer, "stream": "inbox",
            "ts": format!("2026-01-01T23:{minute:02}:00Z"), "label": "gmail",
            "author": "notifications@github.com", "thread": "gmail:thread/1111111111111111",
            "title": "Re: [example-org/tools] A crash on start (Issue #12)", "text": text,
            "raw": {"id": id, "threadId": "1111111111111111", "payload": {"headers": [
                {"name": "X-GitHub-Reason", "value": reasons},
                {"name": "X-GitHub-Sender", "value": sender}]}}}});
        format!("{line}\n")
    };
    let window = root.join("data/windows/20260102T000000Z-0001");
    std::fs::create_dir_all(&window)?;
    std::fs::write(
        window.join("manifest.json"),
        "{\"version\":1,\"window\":\"20260102T000000Z-0001\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{},\"warnings\":[],\"exit_status\":\"ok\"}\n",
    )?;
    let records = window.join("records.jsonl");
    std::fs::write(
        &records,
        [
            mail(OWN_MAIL, 30, "author", "ada", OWN_MAIL_TEXT),
            mail(
                BOT_MAIL,
                31,
                "mention",
                "example-reviewer[bot]",
                "Lint passed on every target of the release branch.",
            ),
        ]
        .concat(),
    )?;
    std::fs::write(window.join("rendered.md"), "# window\n")?;
    Ok((tree, records))
}

/// A noted mail of a Gmail thread whose line was removed from its window by hand does not stop
/// a write that quotes another mail of that thread, which the index holds whole: a quote found
/// in the mails that can be read is published, and a quote found in none of them is refused
/// with a finding that names the mail that could not be read.
#[test]
fn a_write_quoting_a_gmail_mail_whose_sibling_was_removed_by_hand_is_checked() -> Result<()> {
    let (tree, records) = gmail_thread_fixture()?;
    let state = StateDir::new(
        tree.parent()
            .context("the fixture has a root")?
            .join("state/server-write"),
    );
    let server = Server::start(&tree, &["--pull-interval", "600"])?;
    let at_start = (
        noted_and_whole(&state, OWN_MAIL),
        noted_and_whole(&state, BOT_MAIL),
    );
    let kept: String = std::fs::read_to_string(&records)?
        .lines()
        .filter(|line| !line.contains(BOT_MAIL))
        .flat_map(|line| [line, "\n"])
        .collect();
    std::fs::write(&records, kept)?;
    let quoting = |quote: &str| {
        good_record()
            .replace("echo:C0EXAMPLE01/record", OWN_MAIL)
            .replace("echo C0EXAMPLE01", quote)
    };
    let accepted = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/good.md", &quoting(OWN_MAIL_TEXT), "session-mail"),
    )?;
    let rejected = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body(
            "decisions/bad.md",
            &quoting("Reopened because the fix never landed on the release branch."),
            "session-mail-wrong",
        ),
    )?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(
        (at_start.0?, at_start.1?),
        ((0, 1), (1, 0)),
        "control: the person's mail is held whole and the bot's noted"
    );
    assert_eq!(accepted.status, 200, "a quote found: {}", accepted.body);
    assert_eq!(
        rejected.status, 422,
        "a quote found nowhere: {}",
        rejected.body
    );
    let named = rejected
        .field("findings")?
        .as_array()
        .is_some_and(|findings| {
            findings.iter().any(|finding| {
                finding.get("kind").and_then(Value::as_str) == Some("quote")
                    && finding
                        .get("detail")
                        .and_then(Value::as_str)
                        .is_some_and(|detail| {
                            detail.contains("could not be read") && detail.contains(BOT_MAIL)
                        })
            })
        });
    assert!(
        named,
        "the finding must name the mail that could not be read: {}",
        rejected.body
    );
    Ok(())
}
