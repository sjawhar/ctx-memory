//! A record put may name the hash of the record the writer read, `expect_sha256`, or `absent`
//! for a path it found empty. The server refuses such a put when the record changed since:
//! `409`, code `stale_record`, and the stale paths, so no writer's update is lost to another's.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::fixtures::{good_record, merge_during_the_push, put_body};
use crate::support::{commit, fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

const PUT: &str = "/v1/records/put";
const BATCH: &str = "/v1/records/put-batch";
const PATH: &str = "decisions/g.md";

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn guarded(path: &str, content: &str, expect: &str) -> Value {
    json!({ "path": path, "content": content, "expect_sha256": expect, "session": "session-guard" })
}

/// The cited record under a title of its own.
fn titled(title: &str) -> String {
    good_record().replace("Keep the echo cadence", title)
}

/// The record at `path` on the remote's `main`.
fn on_main(bare: &Path, path: &str) -> Result<String> {
    git(bare, &["show", &format!("main:{path}")])
}

/// Writes `content` at `path` on the remote's `main` from a clone of its own, as a person's
/// merge on GitHub does, behind the server's back.
fn change_on_the_remote(tree: &Path, path: &str, content: &str) -> Result<()> {
    let bare = remote_of(tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = tree.parent().context("the fixture has a root")?;
    git(root, &["clone", "--quiet", bare_text, "outside"])?;
    let outside = root.join("outside");
    std::fs::write(outside.join(path), content)?;
    git(&outside, &["add", "."])?;
    commit(&outside, "a pull request someone merged")?;
    git(&outside, &["push", "--quiet", "origin", "HEAD:main"])?;
    Ok(())
}

/// What the server serves for `path`: `ctx --json record show` through its read door.
fn shown(server: &Server, path: &str) -> Result<(String, String)> {
    let reply = server.command(&["--json", "record", "show", path])?;
    let envelope: Value = serde_json::from_str(reply.text("stdout")?)
        .with_context(|| format!("decoding record show: {}", reply.body))?;
    let text = envelope
        .pointer("/data/text")
        .and_then(Value::as_str)
        .with_context(|| format!("record show has no text: {envelope}"))?;
    let sha = envelope
        .pointer("/data/sha256")
        .and_then(Value::as_str)
        .with_context(|| format!("record show has no sha256: {envelope}"))?;
    Ok((text.to_owned(), sha.to_owned()))
}

/// A writer that names the hash of the record as it is, or `absent` for a new path, writes.
#[test]
fn a_put_whose_expected_hash_matches_lands() -> Result<()> {
    let tree = fixture_clone("guard-matches")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let (first, second) = (titled("The first text"), titled("The second text"));
    let server = Server::start(&tree, &[])?;
    let created = server.post_as("ada@example.com", PUT, &guarded(PATH, &first, "absent"))?;
    let updated = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &second, &sha256(&first)),
    )?;
    drop(server);
    let held = on_main(&bare, PATH);
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(updated.status, 200, "unexpected body: {}", updated.body);
    assert_eq!(held? + "\n", second);
    Ok(())
}

/// A record a person changed on the remote since the writer read it is stale: the put is
/// refused with `409 stale_record` naming the path, `main` does not move, and the server serves
/// the person's text at once, so the writer reads it again.
#[test]
fn a_put_of_a_record_that_changed_since_it_was_read_is_refused_409_stale_record() -> Result<()> {
    let tree = fixture_clone("guard-stale")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let read = titled("What the writer read");
    let theirs = titled("What a person merged");
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let created = server.post_as("ada@example.com", PUT, &guarded(PATH, &read, "absent"))?;
    change_on_the_remote(&tree, PATH, &theirs)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &titled("What the writer wrote"), &sha256(&read)),
    )?;
    let read_again = shown(&server, PATH);
    drop(server);
    let after = git(&bare, &["rev-parse", "main"])?;
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 409, "unexpected body: {}", answer.body);
    assert_eq!(answer.field("code")?, &json!("stale_record"));
    assert_eq!(answer.field("paths")?, &json!([PATH]));
    assert!(
        answer
            .text("error")?
            .starts_with("stale_record: decisions/g.md changed since the writer read it"),
        "{}",
        answer.body
    );
    assert_eq!(after, before, "a stale write moved main");
    assert_eq!(read_again?, (theirs.clone(), sha256(&theirs)));
    Ok(())
}

/// `absent` says the writer found no record at the path; a record there makes it stale.
#[test]
fn absent_is_stale_when_the_path_exists() -> Result<()> {
    let tree = fixture_clone("guard-absent")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let created = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &titled("Already here"), "absent"),
    )?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &titled("Minted again"), "absent"),
    )?;
    drop(server);
    let after = git(&bare, &["rev-parse", "main"])?;
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 409, "unexpected body: {}", answer.body);
    assert_eq!(answer.field("code")?, &json!("stale_record"));
    assert_eq!(answer.field("paths")?, &json!([PATH]));
    assert_eq!(after, before, "a stale write moved main");
    Ok(())
}

/// A batch is one write: one stale record refuses all of it, and only the stale one is named.
#[test]
fn a_batch_is_refused_whole_when_one_record_is_stale() -> Result<()> {
    let tree = fixture_clone("guard-batch")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let created = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &titled("Already here"), "absent"),
    )?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let batch = json!({
        "records": [
            { "path": "decisions/h.md", "content": titled("A new record"), "expect_sha256": "absent" },
            { "path": PATH, "content": titled("Rewritten"), "expect_sha256": sha256("another text") },
        ],
        "session": "session-guard",
    });
    let answer = server.post_as("ada@example.com", BATCH, &batch)?;
    drop(server);
    let after = git(&bare, &["rev-parse", "main"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let on_disk = tree.join("decisions/h.md").exists();
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 409, "unexpected body: {}", answer.body);
    assert_eq!(answer.field("code")?, &json!("stale_record"));
    assert_eq!(answer.field("paths")?, &json!([PATH]));
    assert_eq!(after, before, "a stale batch moved main");
    assert!(
        !listing.lines().any(|name| name == "decisions/h.md"),
        "the fresh record of a stale batch was written: {listing}"
    );
    assert!(!on_disk, "the stale batch left a file in the clone");
    Ok(())
}

/// A person's merge lands between the server's commit and its push, touching the end of the
/// record while the guarded put rewrites its title. git would rebase the two together cleanly;
/// the guard refuses it as stale, since the writer never read the merged line, and `main` keeps
/// the merge alone.
#[test]
fn a_record_a_merge_changes_during_the_push_is_stale_after_the_rebase() -> Result<()> {
    let tree = fixture_clone("guard-rebase")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let read = good_record();
    let merged = format!("{read}\nA person added this line.\n");
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let created = server.post_as("ada@example.com", PUT, &guarded(PATH, &read, "absent"))?;
    merge_during_the_push(&tree, PATH, &merged)?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(
            PATH,
            &titled("Keep the echo cadence weekly"),
            &sha256(&read),
        ),
    )?;
    let read_again = shown(&server, PATH);
    drop(server);
    let held = on_main(&bare, PATH);
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 409, "unexpected body: {}", answer.body);
    assert_eq!(answer.field("code")?, &json!("stale_record"));
    assert_eq!(answer.field("paths")?, &json!([PATH]));
    assert_eq!(held? + "\n", merged, "main does not hold the merge alone");
    assert_eq!(read_again?, (merged.clone(), sha256(&merged)));
    Ok(())
}

/// A merge that rewrites the line the guarded put rewrites makes the rebase conflict. The
/// writer read neither text, so it is told its record is stale, which it acts on by reading
/// again, rather than that it lost a race.
#[test]
fn a_guarded_put_a_merge_conflicts_with_is_stale() -> Result<()> {
    let tree = fixture_clone("guard-conflict")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let read = good_record();
    let merged = titled("A title a person chose");
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let created = server.post_as("ada@example.com", PUT, &guarded(PATH, &read, "absent"))?;
    merge_during_the_push(&tree, PATH, &merged)?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &titled("A title the writer chose"), &sha256(&read)),
    )?;
    drop(server);
    let held = on_main(&bare, PATH);
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 409, "unexpected body: {}", answer.body);
    assert_eq!(answer.field("code")?, &json!("stale_record"));
    assert_eq!(answer.field("paths")?, &json!([PATH]));
    assert_eq!(held? + "\n", merged);
    Ok(())
}

/// A put that names no hash is a protocol 1 client's, and is written as before: over whatever
/// the record holds now.
#[test]
fn a_put_without_an_expected_hash_lands_as_before() -> Result<()> {
    let tree = fixture_clone("guard-unguarded")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let mine = titled("Written without a hash");
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let created = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(PATH, &titled("The first text"), "session-guard"),
    )?;
    change_on_the_remote(&tree, PATH, &titled("What a person merged"))?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(PATH, &mine, "session-guard"),
    )?;
    drop(server);
    let held = on_main(&bare, PATH);
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(answer.status, 200, "unexpected body: {}", answer.body);
    assert_eq!(held? + "\n", mine);
    Ok(())
}

/// The expected hash is 64 lowercase hexadecimal digits or `absent`; anything else is the
/// caller's mistake, answered `400` before the tree is touched.
#[test]
fn a_malformed_expected_hash_is_the_callers_mistake() -> Result<()> {
    let tree = fixture_clone("guard-malformed")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let record = titled("Never written");
    let server = Server::start(&tree, &[])?;
    let answers = [
        "abc".to_owned(),
        sha256(&record).to_uppercase(),
        "ABSENT".to_owned(),
        String::new(),
    ]
    .iter()
    .map(|expect| server.post_as("ada@example.com", PUT, &guarded(PATH, &record, expect)))
    .collect::<Result<Vec<_>>>();
    drop(server);
    let after = git(&bare, &["rev-parse", "main"])?;
    remove_fixture(&tree)?;

    for answer in answers? {
        assert_eq!(answer.status, 400, "unexpected body: {}", answer.body);
        assert!(
            answer.text("error")?.contains("expect_sha256"),
            "{}",
            answer.body
        );
    }
    assert_eq!(after, before, "a malformed write moved main");
    Ok(())
}

/// A guarded put sent again after it landed, its answer lost, finds the record already holding
/// its text: nothing is left to write, and it is answered with the commit that wrote it.
#[test]
fn a_guarded_put_sent_again_after_it_landed_answers_its_commit() -> Result<()> {
    let tree = fixture_clone("guard-again")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let body = guarded(PATH, &titled("Sent twice"), "absent");
    let server = Server::start(&tree, &[])?;
    let first = server.post_as("ada@example.com", PUT, &body)?;
    let again = server.post_as("ada@example.com", PUT, &body)?;
    drop(server);
    let head = git(&bare, &["rev-parse", "main"])?;
    remove_fixture(&tree)?;

    assert_eq!(first.status, 200, "unexpected body: {}", first.body);
    assert_eq!(again.status, 200, "unexpected body: {}", again.body);
    assert_eq!(again.text("commit")?, head);
    assert_eq!(first.text("commit")?, head, "the second put made a commit");
    Ok(())
}

/// Two writers read one record and each adds a line. The first lands; the second is stale,
/// reads the record again, adds its line to what it now holds, and lands: both lines are kept.
#[test]
fn two_writers_of_one_record_lose_no_update() -> Result<()> {
    let tree = fixture_clone("guard-two-writers")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = good_record();
    let server = Server::start(&tree, &[])?;
    let created = server.post_as("ada@example.com", PUT, &guarded(PATH, &start, "absent"))?;
    let (read_a, sha_a) = shown(&server, PATH)?;
    let (read_b, sha_b) = shown(&server, PATH)?;
    let wrote_a = server.post_as(
        "ada@example.com",
        PUT,
        &guarded(PATH, &format!("{read_a}Line A.\n"), &sha_a),
    )?;
    let stale_b = server.post_as(
        "grace@example.com",
        PUT,
        &guarded(PATH, &format!("{read_b}Line B.\n"), &sha_b),
    )?;
    let (again_b, sha_again) = shown(&server, PATH)?;
    let wrote_b = server.post_as(
        "grace@example.com",
        PUT,
        &guarded(PATH, &format!("{again_b}Line B.\n"), &sha_again),
    )?;
    drop(server);
    let held = on_main(&bare, PATH);
    remove_fixture(&tree)?;

    assert_eq!(created.status, 200, "unexpected body: {}", created.body);
    assert_eq!(
        (read_a.as_str(), sha_a.as_str()),
        (start.as_str(), sha256(&start).as_str())
    );
    assert_eq!(wrote_a.status, 200, "unexpected body: {}", wrote_a.body);
    assert_eq!(stale_b.status, 409, "unexpected body: {}", stale_b.body);
    assert_eq!(stale_b.field("code")?, &json!("stale_record"));
    assert_eq!(wrote_b.status, 200, "unexpected body: {}", wrote_b.body);
    assert_eq!(held? + "\n", format!("{start}Line A.\nLine B.\n"));
    Ok(())
}
