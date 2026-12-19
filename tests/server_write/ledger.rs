//! The thread ledger: a change to `/v1/records/change` stamped with the thread that made it
//! writes that thread's entry, with the outcome, the newest window the thread's extraction
//! covered and, for a commit, the commit. The entry is written after the commit, a refused
//! change writes none, and a change with no puts writes the outcome it is stamped with.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

use crate::fixtures::good_record;
use crate::support::{
    binary, fetch_window, fixture_clone, git, remote_of, remove_fixture, tree_env, Server,
};

const CHANGE: &str = "/v1/records/change";
/// The thread the echo fixture's stored messages are in.
const THREAD: &str = "echo:C0EXAMPLE01/record";

/// Where the server keeps `key`'s ledger entry: beside the marker, under the data directory.
fn entry_path(tree: &Path, key: &str) -> Result<PathBuf> {
    let root = tree.parent().context("a fixture tree has a parent")?;
    Ok(root
        .join("data")
        .join("threads")
        .join("ledger")
        .join(format!("{:x}.json", sha2::Sha256::digest(key.as_bytes()))))
}

fn entry(tree: &Path, key: &str) -> Result<Option<Value>> {
    match std::fs::read(entry_path(tree, key)?) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// `stamp` with its field `name` set to `value`.
fn set(mut stamp: Value, name: &str, value: Value) -> Value {
    if let Some(object) = stamp.as_object_mut() {
        object.insert(name.to_owned(), value);
    }
    stamp
}

fn stamp(outcome: &str, covered_through: Option<&str>, reason: Option<&str>) -> Value {
    let mut stamp = json!({
        "key": THREAD, "version": "thread-v1", "extractor": "extractor-v1", "outcome": outcome,
    });
    if let Some(object) = stamp.as_object_mut() {
        if let Some(window) = covered_through {
            object.insert("covered_through".to_owned(), json!(window));
        }
        if let Some(reason) = reason {
            object.insert("reason".to_owned(), json!(reason));
        }
    }
    stamp
}

/// Runs one fetch of the echo fixture with the window end `end`, its messages' text carrying
/// `version`, and answers its window. A fetch delivers only what changed, so a new version is
/// what puts the thread's message in this window.
fn fetch_at(tree: &Path, end: &str, version: &str) -> Result<String> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let output = binary()
        .arg("--json")
        .arg("--memory")
        .arg(tree)
        .args(["fetch", "--window-end", end])
        .envs(tree_env(tree)?)
        .env("ECHO_VERSION", version)
        .env(
            "PATH",
            format!(
                "{}:{}",
                fixtures.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .output()?;
    let value: Value = serde_json::from_slice(&output.stdout)
        .with_context(|| format!("fetch printed no JSON: {output:?}"))?;
    value
        .pointer("/data/window")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("fetch printed no window: {value}"))
}

/// The field `name` of the unit the server's `thread --unit <key>` answers, with `flags` after
/// the key.
fn unit_field(server: &Server, key: &str, flags: &[&str], name: &str) -> Result<Value> {
    let mut argv = vec!["--json", "thread", "--unit", key];
    argv.extend_from_slice(flags);
    let reply = server.post_as("ada@example.com", "/v1/command", &json!({ "argv": argv }))?;
    let printed: Value = serde_json::from_str(reply.text("stdout")?)
        .with_context(|| format!("thread --unit printed no JSON: {}", reply.body))?;
    printed
        .pointer(&format!("/data/{name}"))
        .cloned()
        .ok_or_else(|| anyhow!("no {name}: {printed}"))
}

/// The thread version the server computes for `key`: what its `thread --unit` answers.
fn server_version(server: &Server, key: &str) -> Result<String> {
    unit_field(server, key, &[], "thread_version")?
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| anyhow!("the thread version is no string"))
}

/// A replay of a thread with no ledger entry covers the thread's own window, not the marker,
/// even when the marker is past every message of the thread: with the thread's only message in
/// the first window and the marker on the second, the unit covers the first, and an `unchanged`
/// stamp and a `written` stamp with one put at that window are both answered 200. Control: a
/// unit that floors at the marker and has no cap at the thread's newest stored window, as at
/// `ff090f1`, covers the second window, and both stamps are refused as covering messages that do
/// not exist. Either rule alone fixes this case; the next test separates the floor.
#[test]
fn a_replay_with_no_entry_covers_its_own_window_not_the_marker() -> Result<()> {
    let tree = fixture_clone("ledger-replay-floor")?;
    let first = fetch_at(&tree, "2026-01-01T00:00:00Z", "v1")?;
    let second = fetch_at(&tree, "2026-01-02T00:00:00Z", "v1")?;
    assert_ne!(first, second);
    let data = tree
        .parent()
        .context("a fixture tree has a parent")?
        .join("data");
    std::fs::write(
        data.join("marker.json"),
        json!({
            "version": 1, "window": second, "advanced_at": "2026-01-02T00:00:00Z", "by": "test"
        })
        .to_string(),
    )?;
    let server = Server::start(&tree, &[])?;
    let covered = unit_field(&server, THREAD, &["--replay"], "covered_through")?;
    let window = covered.as_str().unwrap_or_default().to_owned();
    let unchanged = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [], "puts": [], "session": "extract-8",
            "thread": stamp("unchanged", Some(&window), None),
        }),
    )?;
    let written = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [],
            "puts": [{"path": "decisions/a.md", "content": good_record(), "expect_sha256": "absent"}],
            "session": "extract-8",
            "thread": stamp("written", Some(&window), None),
        }),
    )?;
    let after = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(covered, json!(first), "the replay covered {covered}");
    assert_eq!(unchanged.status, 200, "{}", unchanged.body);
    assert_eq!(written.status, 200, "{}", written.body);
    assert_eq!(
        after.and_then(|entry| entry.get("covered_through").cloned()),
        Some(json!(first))
    );
    Ok(())
}

/// Writes the window `id` into the data directory beside `tree`, holding the echo source's
/// `records`, as a fetch would.
fn write_window(tree: &Path, id: &str, at: &str, records: &[Value]) -> Result<()> {
    let dir = tree
        .parent()
        .context("a fixture tree has a parent")?
        .join("data")
        .join("windows")
        .join(id);
    std::fs::create_dir_all(&dir)?;
    std::fs::write(
        dir.join("manifest.json"),
        json!({
            "version": 1, "window": id, "generated_at": at, "window_end": at,
            "sources": {}, "warnings": [], "exit_status": "ok"
        })
        .to_string(),
    )?;
    let mut lines = String::new();
    for record in records {
        lines.push_str(&json!({ "source": "echo", "record": record }).to_string());
        lines.push('\n');
    }
    std::fs::write(dir.join("records.jsonl"), lines)?;
    std::fs::write(dir.join("rendered.md"), "# Window\n")?;
    Ok(())
}

/// A reply of the echo thread at `ts`, with `text`.
fn echo_reply(pointer: &str, ts: &str, text: &str) -> Value {
    json!({
        "pointer": pointer, "stream": "C0EXAMPLE01", "thread": THREAD, "ts": ts, "text": text,
        "raw": null
    })
}

/// The marker is never a floor, even where the cap at the thread's newest stored window cannot
/// hide it: the root in the first window, a large reply the cap trims in the marker's window and
/// a last reply between them cover the last reply's window, below the marker; and an `unchanged`
/// stamp and a `written` stamp at that window are both answered 200. Control: a unit that floors
/// at the marker covers the marker's window, which the thread's trimmed reply puts within the
/// cap.
#[test]
fn a_trimmed_message_in_the_markers_window_does_not_lift_coverage_to_it() -> Result<()> {
    let tree = fixture_clone("ledger-marker-window")?;
    fetch_at(&tree, "2026-01-01T00:00:00Z", "v1")?;
    let between = "20260101T120000Z-0000";
    let marker = "20260102T000000Z-0000";
    write_window(
        &tree,
        between,
        "2026-01-01T12:00:00Z",
        &[echo_reply(
            "echo:C0EXAMPLE01/last",
            "2026-01-01T11:00:00Z",
            "The last reply.",
        )],
    )?;
    write_window(
        &tree,
        marker,
        "2026-01-02T00:00:00Z",
        &[echo_reply(
            "echo:C0EXAMPLE01/large",
            "2026-01-01T05:00:00Z",
            &"word ".repeat(5000),
        )],
    )?;
    let data = tree
        .parent()
        .context("a fixture tree has a parent")?
        .join("data");
    std::fs::write(
        data.join("marker.json"),
        json!({
            "version": 1, "window": marker, "advanced_at": "2026-01-02T00:00:00Z", "by": "test"
        })
        .to_string(),
    )?;
    let server = Server::start(&tree, &[])?;
    let flags = ["--replay", "--max-tokens", "9500"];
    let covered = unit_field(&server, THREAD, &flags, "covered_through")?;
    let omitted = unit_field(&server, THREAD, &flags, "omitted")?;
    let window = covered.as_str().unwrap_or_default().to_owned();
    let unchanged = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [], "puts": [], "session": "extract-9",
            "thread": stamp("unchanged", Some(&window), None),
        }),
    )?;
    let written = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [],
            "puts": [{"path": "decisions/a.md", "content": good_record(), "expect_sha256": "absent"}],
            "session": "extract-9",
            "thread": stamp("written", Some(&window), None),
        }),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(omitted, json!(1), "the cap trimmed no reply");
    assert_eq!(covered, json!(between), "the replay covered {covered}");
    assert_eq!(unchanged.status, 200, "{}", unchanged.body);
    assert_eq!(written.status, 200, "{}", written.body);
    Ok(())
}

/// A stamped change that commits writes its thread's entry once the commit is published: the
/// outcome `written`, the commit `main` now holds, the window it covered and both versions; and
/// the commit carries `Ctx-Thread` and `Ctx-Extractor` beside its session.
#[test]
fn a_stamped_change_writes_its_entry_after_the_commit_with_both_trailers() -> Result<()> {
    let tree = fixture_clone("ledger-written")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [],
            "puts": [{"path": "decisions/a.md", "content": good_record(), "expect_sha256": "absent"}],
            "session": "extract-1",
            "thread": stamp("written", Some(&window), None),
        }),
    )?;
    let head = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let message = git(&remote_of(&tree)?, &["log", "-1", "--format=%B", "main"])?;
    let written = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(reply.text("commit")?, head);
    let written = written.context("no ledger entry")?;
    assert_eq!(reply.field("ledger")?, &written);
    assert_eq!(written.get("thread_key"), Some(&json!(THREAD)));
    assert_eq!(written.get("thread_version"), Some(&json!("thread-v1")));
    assert_eq!(
        written.get("extractor_version"),
        Some(&json!("extractor-v1"))
    );
    assert_eq!(written.get("covered_through"), Some(&json!(window)));
    assert_eq!(written.get("outcome"), Some(&json!("written")));
    assert_eq!(written.get("commit"), Some(&json!(head)));
    assert_eq!(written.get("reason"), Some(&Value::Null));
    assert_eq!(written.get("version"), Some(&json!(1)));
    assert_eq!(
        written.get("by"),
        Some(&json!("ada@example.com (extract-1)"))
    );
    assert!(written
        .get("at")
        .and_then(Value::as_str)
        .is_some_and(|at| at.ends_with('Z')));
    assert!(
        message.ends_with(
            "Session: extract-1\nCtx-Thread: echo:C0EXAMPLE01/record\nCtx-Extractor: extractor-v1"
        ),
        "{message}"
    );
    Ok(())
}

/// A stamped `written` change whose put holds what `main` already holds commits nothing: the
/// server answers its entry as `unchanged`, with no commit, and `main` does not move.
#[test]
fn a_written_stamp_that_changes_nothing_is_recorded_unchanged() -> Result<()> {
    let tree = fixture_clone("ledger-same")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let send = |expect: &str| {
        server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({
                "deletes": [],
                "puts": [{"path": "decisions/a.md", "content": good_record(), "expect_sha256": expect}],
                "session": "extract-5",
                "thread": stamp("written", Some(&window), None),
            }),
        )
    };
    let first = send("absent")?;
    let head = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let sha = format!("{:x}", sha2::Sha256::digest(good_record().as_bytes()));
    let again = send(&sha)?;
    let after = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let written = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.body.get("commit"), None, "{}", again.body);
    assert_eq!(
        again.body.pointer("/ledger/outcome"),
        Some(&json!("unchanged"))
    );
    assert_eq!(again.body.pointer("/ledger/commit"), Some(&Value::Null));
    assert_eq!(after, head, "an unchanged put moved main");
    assert_eq!(
        written.and_then(|entry| entry.get("outcome").cloned()),
        Some(json!("unchanged"))
    );
    Ok(())
}

/// A stamped `written` change sent again after its commit landed, as a client sends a request
/// safe to send again when it got no answer, means what the first send meant: the server
/// answers the entry the first send wrote, `written` with the commit that published the
/// records, and the entry stays so, though another writer's commit landed between the two
/// sends. Controls: a build that records the second send as `unchanged` answers no commit, and
/// one that records the commit `main` holds at the resend names the other writer's.
#[test]
fn a_written_stamp_sent_again_after_its_commit_keeps_its_written_entry() -> Result<()> {
    let tree = fixture_clone("ledger-resent")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let body = json!({
        "deletes": [],
        "puts": [{"path": "decisions/a.md", "content": good_record(), "expect_sha256": "absent"}],
        "session": "extract-6",
        "thread": stamp("written", Some(&window), None),
    });
    let first = server.post_as("ada@example.com", CHANGE, &body)?;
    let other = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [],
            "puts": [{"path": "decisions/b.md", "content": good_record(), "expect_sha256": "absent"}],
            "session": "another-writer",
        }),
    )?;
    let head = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let again = server.post_as("ada@example.com", CHANGE, &body)?;
    let after = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    assert_eq!(other.status, 200, "{}", other.body);
    let stored = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(again.status, 200, "{}", again.body);
    let commit = first.body.get("commit").cloned();
    assert!(commit.is_some(), "{}", first.body);
    assert_eq!(after, head, "the second send moved main");
    assert_eq!(
        again.body.pointer("/ledger/outcome"),
        Some(&json!("written")),
        "{}",
        again.body
    );
    assert_eq!(again.body.pointer("/ledger/commit"), commit.as_ref());
    assert_eq!(
        stored.as_ref().and_then(|entry| entry.get("outcome")),
        Some(&json!("written"))
    );
    assert_eq!(
        stored.as_ref().and_then(|entry| entry.get("commit")),
        commit.as_ref()
    );
    Ok(())
}

/// A `written` stamp is checked against the store before anything is committed, as a stamp
/// with no puts is: a change that puts a record, or whose put changes nothing, covering a
/// window after the thread's newest stored one is answered `400`, writes no entry and commits
/// nothing. Control: the same two changes at the thread's real window are answered `200`.
#[test]
fn a_written_stamp_the_store_contradicts_is_refused() -> Result<()> {
    let tree = fixture_clone("ledger-written-forged")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let before = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let send = |path: &str, expect: &str, covered: &str| {
        server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({
                "deletes": [],
                "puts": [{"path": path, "content": good_record(), "expect_sha256": expect}],
                "session": "extract-7",
                "thread": stamp("written", Some(covered), None),
            }),
        )
    };
    let future = "99991231T235959Z-ffff";
    let sha = format!("{:x}", sha2::Sha256::digest(good_record().as_bytes()));
    let put = send("decisions/a.md", "absent", future)?;
    let after_put = entry(&tree, THREAD)?;
    let landed = send("decisions/a.md", "absent", &window)?;
    let head = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let no_op = send("decisions/a.md", &sha, future)?;
    let after_no_op = entry(&tree, THREAD)?;
    let no_op_landed = send("decisions/a.md", &sha, &window)?;
    let after = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(put.status, 400, "{}", put.body);
    assert!(
        put.body.to_string().contains("after the newest window"),
        "{}",
        put.body
    );
    assert_eq!(after_put, None);
    assert_eq!(landed.status, 200, "{}", landed.body);
    assert_ne!(head, before, "the control change committed nothing");
    assert_eq!(no_op.status, 400, "{}", no_op.body);
    assert_eq!(
        after_no_op.and_then(|written| written.get("covered_through").cloned()),
        Some(json!(window)),
        "the refused change changed the entry"
    );
    assert_eq!(no_op_landed.status, 200, "{}", no_op_landed.body);
    assert_eq!(after, head, "a put that changes nothing moved main");
    Ok(())
}

/// A stamp with no puts is checked against the store, under the write lease, before its entry
/// is written: one that covers a window after the thread's newest stored message, or names a
/// thread the store holds no message of, is refused; and a release whose thread version is not
/// the one the server computes is answered `409`, since messages arrived after its caller read
/// the thread. Control: the release that names the server's version is written.
#[test]
fn a_stamp_the_store_contradicts_is_refused() -> Result<()> {
    let tree = fixture_clone("ledger-forged")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let send = |thread: Value| {
        server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({ "deletes": [], "puts": [], "session": "extract-6", "thread": thread }),
        )
    };
    let future = send(stamp("unchanged", Some("99991231T235959Z-ffff"), None))?;
    let unknown = set(
        stamp("filtered", Some(&window), Some("farm requests")),
        "key",
        json!("slack:C0NOSUCH/1.000000"),
    );
    let unknown = send(unknown)?;
    let after_refusals = entry(&tree, THREAD)?;
    let after_unknown = entry(&tree, "slack:C0NOSUCH/1.000000")?;
    let stale = send(stamp("released", None, Some("passed by hand")))?;
    let after_stale = entry(&tree, THREAD)?;
    let version = server_version(&server, THREAD)?;
    let current = set(
        stamp("released", None, Some("passed by hand")),
        "version",
        json!(version),
    );
    let released = send(current)?;
    let after_release = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(future.status, 400, "{}", future.body);
    assert!(
        future.body.to_string().contains("after the newest window"),
        "{}",
        future.body
    );
    assert_eq!(unknown.status, 400, "{}", unknown.body);
    assert!(
        unknown
            .body
            .to_string()
            .contains("holds no message of thread"),
        "{}",
        unknown.body
    );
    assert_eq!(after_refusals, None);
    assert_eq!(after_unknown, None);
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(after_stale, None);
    assert_eq!(released.status, 200, "{}", released.body);
    let after_release = after_release.context("no entry after the release")?;
    assert_eq!(after_release.get("thread_version"), Some(&json!(version)));
    assert_eq!(after_release.get("covered_through"), Some(&json!(window)));
    assert_eq!(
        after_release.get("by"),
        Some(&json!("ada@example.com (extract-6)"))
    );
    Ok(())
}

/// A stamped change the server refuses, by a check or as stale, writes no entry; the change
/// that then commits writes the thread's entry, with its own commit.
#[test]
fn a_refused_stamped_change_writes_no_entry() -> Result<()> {
    let tree = fixture_clone("ledger-refused")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let change = |path: &str, content: String, expect: String| {
        server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({
                "deletes": [],
                "puts": [{"path": path, "content": content, "expect_sha256": expect}],
                "session": "extract-2",
                "thread": stamp("written", Some(&window), None),
            }),
        )
    };
    let misquoted = good_record().replace("echo C0EXAMPLE01", "words the source never said");
    let refused = change("decisions/a.md", misquoted, "absent".to_owned())?;
    let stale = change("decisions/same.md", good_record(), "0".repeat(64))?;
    let after_refusals = entry(&tree, THREAD)?;
    let landed = change("decisions/a.md", good_record(), "absent".to_owned())?;
    let head = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let after_landing = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(stale.status, 409, "{}", stale.body);
    assert_eq!(after_refusals, None);
    assert_eq!(landed.status, 200, "{}", landed.body);
    assert_eq!(
        after_landing.and_then(|entry| entry.get("commit").cloned()),
        Some(json!(head))
    );
    Ok(())
}

/// A stamped change with no puts commits nothing and writes the outcome it is stamped with:
/// `unchanged`, `filtered` with its reason, and `released` with its reason, whose
/// `covered_through` is the newest window of the thread's stored messages, which the server
/// reads itself. A `filtered` or `released` stamp without a reason is refused and writes nothing.
#[test]
fn a_change_with_no_puts_writes_the_outcome_it_is_stamped_with() -> Result<()> {
    let tree = fixture_clone("ledger-outcomes")?;
    let first = fetch_at(&tree, "2026-01-01T00:00:00Z", "v1")?;
    let newest = fetch_at(&tree, "2026-01-02T00:00:00Z", "v2")?;
    assert_ne!(first, newest);
    let before = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let send = |thread: Value| {
        server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({ "deletes": [], "puts": [], "session": "extract-3", "thread": thread }),
        )
    };
    let unchanged = send(stamp("unchanged", Some(&first), None))?;
    let after_unchanged = entry(&tree, THREAD)?;
    let no_reason = send(stamp("filtered", Some(&first), None))?;
    let after_no_reason = entry(&tree, THREAD)?;
    let filtered = send(stamp("filtered", Some(&first), Some("farm requests")))?;
    let after_filtered = entry(&tree, THREAD)?;
    let release = set(
        stamp("released", None, Some("held twice; passed by hand")),
        "version",
        json!(server_version(&server, THREAD)?),
    );
    let released = send(release)?;
    let after_released = entry(&tree, THREAD)?;
    let after = git(&remote_of(&tree)?, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(unchanged.status, 200, "{}", unchanged.body);
    let after_unchanged = after_unchanged.context("no entry after unchanged")?;
    assert_eq!(unchanged.field("ledger")?, &after_unchanged);
    assert_eq!(after_unchanged.get("outcome"), Some(&json!("unchanged")));
    assert_eq!(after_unchanged.get("commit"), Some(&Value::Null));
    assert_eq!(after_unchanged.get("covered_through"), Some(&json!(first)));

    assert_eq!(no_reason.status, 400, "{}", no_reason.body);
    assert_eq!(after_no_reason.as_ref(), Some(&after_unchanged));

    assert_eq!(filtered.status, 200, "{}", filtered.body);
    let after_filtered = after_filtered.context("no entry after filtered")?;
    assert_eq!(after_filtered.get("outcome"), Some(&json!("filtered")));
    assert_eq!(after_filtered.get("reason"), Some(&json!("farm requests")));

    assert_eq!(released.status, 200, "{}", released.body);
    let after_released = after_released.context("no entry after released")?;
    assert_eq!(after_released.get("outcome"), Some(&json!("released")));
    assert_eq!(
        after_released.get("reason"),
        Some(&json!("held twice; passed by hand"))
    );
    assert_eq!(after_released.get("covered_through"), Some(&json!(newest)));
    assert_eq!(after, before, "a change with no puts moved main");
    Ok(())
}

/// A stamp that cannot be an entry is the caller's error, answered `400` before anything is
/// written: a `written` stamp with no put, a put stamped other than `written`, and a
/// `covered_through` that is no window.
#[test]
fn a_stamp_that_cannot_be_an_entry_is_refused() -> Result<()> {
    let tree = fixture_clone("ledger-malformed")?;
    let window = fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let put =
        json!([{"path": "decisions/a.md", "content": good_record(), "expect_sha256": "absent"}]);
    let cases = [
        (json!([]), stamp("written", Some(&window), None)),
        (put.clone(), stamp("unchanged", Some(&window), None)),
        (put, stamp("written", Some("not a window"), None)),
    ];
    let mut replies = Vec::new();
    for (puts, thread) in cases {
        replies.push(server.post_as(
            "ada@example.com",
            CHANGE,
            &json!({ "deletes": [], "puts": puts, "session": "extract-4", "thread": thread }),
        )?);
    }
    let written = entry(&tree, THREAD)?;
    drop(server);
    remove_fixture(&tree)?;
    for reply in &replies {
        assert_eq!(reply.status, 400, "{}", reply.body);
    }
    assert_eq!(written, None);
    Ok(())
}

/// A tree with no context source gives every caller's unit `context: null` with
/// `context_withheld: false`: nothing was withheld, there was nothing to give. Control: a server
/// that reads a missing source as a caller it may not answer says `context_withheld: true`.
#[test]
fn a_tree_with_no_context_source_withholds_nothing() -> Result<()> {
    let tree = fixture_clone("ledger-no-context-source")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let context = unit_field(&server, THREAD, &[], "context")?;
    let withheld = unit_field(&server, THREAD, &[], "context_withheld")?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(context, Value::Null);
    assert_eq!(withheld, json!(false));
    Ok(())
}

/// A client of protocol 3, 4 or 5 names its own version, and its record put and its search mean
/// what they meant: the new server takes both. A protocol 4 client's `open --kind meeting`, ctx
/// 0.4.21's read, still answers.
#[test]
fn older_clients_still_put_and_search() -> Result<()> {
    let tree = fixture_clone("ledger-older-clients")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let address = server.tailnet_address()?;
    let mut replies = Vec::new();
    for (version, path) in [
        ("3", "decisions/a.md"),
        ("4", "decisions/same.md"),
        ("5", "decisions/same.md"),
    ] {
        let headers = [
            ("Tailscale-User-Login", "ada@example.com"),
            ("X-Ctx-Protocol", version),
        ];
        let put = server.post(
            address,
            "/v1/records/put",
            &json!({ "path": path, "content": good_record(), "session": format!("client-{version}") }),
            &headers,
        )?;
        replies.push((version, "put", put));
        let search = server.post(
            address,
            "/v1/command",
            &json!({ "argv": ["--json", "search", "cadence"] }),
            &headers,
        )?;
        replies.push((version, "search", search));
    }
    let meetings = server.post(
        address,
        "/v1/command",
        &json!({ "argv": ["--json", "open", "--kind", "meeting"] }),
        &[
            ("Tailscale-User-Login", "ada@example.com"),
            ("X-Ctx-Protocol", "4"),
        ],
    )?;
    drop(server);
    remove_fixture(&tree)?;
    for (version, what, reply) in replies {
        assert_eq!(
            reply.status, 200,
            "protocol {version} {what}: {}",
            reply.body
        );
        if what == "search" {
            assert_eq!(reply.field("exit_code")?, &json!(0), "{}", reply.body);
        }
    }
    assert_eq!(meetings.status, 200, "{}", meetings.body);
    assert_eq!(meetings.field("exit_code")?, &json!(0), "{}", meetings.body);
    let printed: Value = serde_json::from_str(meetings.text("stdout")?)?;
    assert!(
        printed.pointer("/data/items").is_some_and(Value::is_array),
        "{printed}"
    );
    Ok(())
}
