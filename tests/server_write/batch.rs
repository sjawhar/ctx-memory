//! `/v1/records/put-batch`: records written together, checked against the tree with every one
//! of them in it, and committed in one commit or not at all.

use anyhow::{Context as _, Result};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};

use crate::fixtures::{good_record, put_body};
use crate::support::{fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};
use crate::validation::finding_kinds;

const BATCH: &str = "/v1/records/put-batch";

/// A good record under its own title that links `target`.
fn linking(title: &str, target: &str) -> String {
    good_record().replace("Keep the echo cadence", title) + &format!("\nSee [[{target}]].\n")
}

fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

fn batch_body(records: &[(&str, &str)], session: &str) -> Value {
    let records: Vec<Value> = records
        .iter()
        .map(|(path, content)| json!({ "path": path, "content": content }))
        .collect();
    json!({ "records": records, "session": session })
}

/// Two new records that link each other can never be written one at a time: whichever goes
/// first links a file that does not exist yet, and the server refuses it. Written as one
/// batch, each link is checked against the tree with both records in it, and both land in one
/// commit.
#[test]
fn a_pair_that_links_each_other_is_refused_one_at_a_time_and_lands_as_a_batch() -> Result<()> {
    let tree = fixture_clone("write-batch-pair")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let first = linking("The first of a pair", "decisions/pair-b");
    let second = linking("The second of a pair", "decisions/pair-a");
    let server = Server::start(&tree, &[])?;
    let alone_first = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/pair-a.md", &first, "session-pair"),
    )?;
    let alone_second = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/pair-b.md", &second, "session-pair"),
    )?;
    let after_singles = git(&bare, &["rev-parse", "main"])?;
    let together = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/pair-a.md", &first),
                ("decisions/pair-b.md", &second),
            ],
            "session-pair",
        ),
    )?;
    drop(server);
    let head = git(&bare, &["rev-parse", "main"])?;
    let parent = git(&bare, &["rev-parse", "main~1"])?;
    let message = git(&bare, &["log", "-1", "--format=%B", "main"])?;
    let author = git(&bare, &["log", "-1", "--format=%an <%ae>", "main"])?;
    let changed = git(&bare, &["show", "--name-only", "--format=", "main"])?;
    remove_fixture(&tree)?;

    for alone in [&alone_first, &alone_second] {
        assert_eq!(alone.status, 422, "unexpected body: {}", alone.body);
        assert_eq!(
            finding_kinds(alone),
            vec!["gap", "orphan"],
            "{}",
            alone.body
        );
    }
    assert_eq!(after_singles, start, "a refused single write moved main");
    assert_eq!(together.status, 200, "unexpected body: {}", together.body);
    assert_eq!(together.text("commit")?, head);
    assert_eq!(parent, start, "the batch is not one commit on top of main");
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        vec!["decisions/pair-a.md", "decisions/pair-b.md"]
    );
    // A commit-msg hook on the machine that runs the tests may add trailers of its own.
    assert!(
        message.starts_with(
            "put 2 records\n\ndecisions/pair-a.md\ndecisions/pair-b.md\n\nSession: session-pair"
        ),
        "{message}"
    );
    assert_eq!(author, "ada <ada@example.com>");
    Ok(())
}

/// A new record lands in one batch with the page that links it, as the ingest skill tells a
/// cycle to write it: the new record under `absent`, and the page, which exists already, under
/// the hash of the text it was read as, now linking the new record. The batch is one commit, and
/// `ctx sweep` reports no orphan for the new record; a record written alone is refused.
#[test]
fn a_new_record_and_its_linking_page_land_as_one_commit_with_no_orphan() -> Result<()> {
    let tree = fixture_clone("write-batch-with-its-linking-page")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let parent = good_record().replace("Keep the echo cadence", "The page that links it");
    let parent_linking = linking("The page that links it", "decisions/batch-child");
    let child = good_record().replace("Keep the echo cadence", "A new record a page links");
    let lone = good_record().replace("Keep the echo cadence", "A record no page links");
    let server = Server::start(&tree, &[])?;
    let parent_put = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/batch-parent.md", &parent, "session-parent"),
    )?;
    let lone_put = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/batch-lone.md", &lone, "session-lone"),
    )?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let together = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({
            "records": [
                {"path": "decisions/batch-child.md", "content": child, "expect_sha256": "absent"},
                {
                    "path": "decisions/batch-parent.md",
                    "content": parent_linking,
                    "expect_sha256": sha256(&parent),
                },
            ],
            "session": "session-linked",
        }),
    )?;
    let swept = server.command(&["--json", "sweep"])?;
    drop(server);
    let head = git(&bare, &["rev-parse", "main"])?;
    let below_head = git(&bare, &["rev-parse", "main~1"])?;
    let changed = git(&bare, &["show", "--name-only", "--format=", "main"])?;
    remove_fixture(&tree)?;

    assert_eq!(parent_put.status, 200, "the page: {}", parent_put.body);
    assert_eq!(lone_put.status, 422, "the lone record: {}", lone_put.body);
    assert_eq!(finding_kinds(&lone_put), vec!["orphan"]);
    assert_eq!(together.status, 200, "unexpected body: {}", together.body);
    assert_eq!(together.text("commit")?, head);
    assert_eq!(
        below_head, before,
        "the batch is not one commit on top of main"
    );
    assert_eq!(
        changed.lines().collect::<Vec<_>>(),
        vec!["decisions/batch-child.md", "decisions/batch-parent.md"]
    );
    let envelope: Value = serde_json::from_str(swept.text("stdout")?)
        .with_context(|| format!("decoding sweep: {}", swept.body))?;
    let orphans: Vec<&str> = envelope
        .pointer("/data/orphans")
        .and_then(Value::as_array)
        .with_context(|| format!("sweep lists no orphans: {envelope}"))?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        orphans.contains(&"index.md"),
        "the sweep did not report the unlinked index: {orphans:?}"
    );
    assert!(
        !orphans.contains(&"decisions/batch-child.md"),
        "the record written with the page that links it is an orphan: {orphans:?}"
    );
    Ok(())
}

/// One record a check refuses refuses the whole batch: nothing is committed or left on disk,
/// and each finding names the record it is about.
#[test]
fn a_batch_with_one_bad_record_writes_nothing() -> Result<()> {
    let tree = fixture_clone("write-batch-bad")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/good.md", &good_record()),
                (
                    "decisions/bad.md",
                    &linking("A record with a dangling link", "decisions/nowhere"),
                ),
            ],
            "session-bad",
        ),
    )?;
    drop(server);
    let head = git(&bare, &["rev-parse", "main"])?;
    let status = git(&tree, &["status", "--porcelain", "--untracked-files=all"])?;
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 422, "unexpected body: {}", reply.body);
    let findings = reply
        .field("findings")?
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(findings.len(), 1, "unexpected findings: {findings:?}");
    assert_eq!(
        findings
            .first()
            .and_then(|finding| finding.get("path"))
            .and_then(Value::as_str),
        Some("decisions/bad.md")
    );
    assert_eq!(finding_kinds(&reply), vec!["gap"]);
    assert_eq!(head, start, "a refused batch moved main");
    assert_eq!(status, "", "the refused batch left files behind: {status}");
    Ok(())
}

/// A batch names each record once, and at least one; a record path inside another record of
/// the same batch cannot be written either. The server refuses each before it touches the tree.
#[test]
fn a_batch_that_cannot_be_written_as_named_is_refused_before_the_tree_is_touched() -> Result<()> {
    let tree = fixture_clone("write-batch-shape")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let record = good_record();
    let server = Server::start(&tree, &[])?;
    let twice = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/twice.md", &record),
                ("decisions//twice.md", &record),
            ],
            "session-shape",
        ),
    )?;
    let empty = server.post_as("ada@example.com", BATCH, &batch_body(&[], "session-shape"))?;
    let nested = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/outer.md", &record),
                ("decisions/outer.md/inner.md", &record),
            ],
            "session-shape",
        ),
    )?;
    drop(server);
    let head = git(&bare, &["rev-parse", "main"])?;
    let status = git(&tree, &["status", "--porcelain", "--untracked-files=all"])?;
    remove_fixture(&tree)?;

    assert_eq!(twice.status, 400, "unexpected body: {}", twice.body);
    assert!(
        twice
            .text("error")?
            .contains("decisions/twice.md is named twice"),
        "{}",
        twice.body
    );
    assert_eq!(empty.status, 400, "unexpected body: {}", empty.body);
    assert!(
        empty.text("error")?.contains("names no record"),
        "{}",
        empty.body
    );
    assert_eq!(nested.status, 422, "unexpected body: {}", nested.body);
    assert_eq!(
        finding_kinds(&nested),
        vec!["not-a-record"],
        "{}",
        nested.body
    );
    assert_eq!(head, start, "a refused batch moved main");
    assert_eq!(status, "", "a refused batch left files behind: {status}");
    Ok(())
}

#[test]
fn a_mixed_batch_reports_which_record_contents_actually_changed() -> Result<()> {
    let tree = fixture_clone("write-batch-change-evidence")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let first = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(&[("decisions/same.md", &good_record())], "seed"),
    )?;
    assert_eq!(first.status, 200, "{}", first.body);
    let changed = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/same.md", &good_record()),
                ("decisions/new.md", &good_record()),
            ],
            "mixed",
        ),
    )?;
    assert_eq!(changed.status, 200, "{}", changed.body);
    assert_eq!(
        changed.body.get("changes"),
        Some(&json!([
            {"path":"decisions/same.md","changed":false},
            {"path":"decisions/new.md","changed":true}
        ]))
    );
    let again = server.post_as(
        "ada@example.com",
        BATCH,
        &batch_body(
            &[
                ("decisions/same.md", &good_record()),
                ("decisions/new.md", &good_record()),
            ],
            "unchanged",
        ),
    )?;
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.text("commit")?, changed.text("commit")?);
    assert_eq!(
        again.body.get("changes"),
        Some(&json!([
            {"path":"decisions/same.md","changed":false},
            {"path":"decisions/new.md","changed":false}
        ]))
    );
    drop(server);
    remove_fixture(&tree)
}
