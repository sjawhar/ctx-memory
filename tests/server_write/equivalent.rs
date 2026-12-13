use anyhow::Result;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::fixtures::good_record;
use crate::support::{fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

const PATH: &str = "decisions/equivalent.md";
const PUT: &str = "/v1/records/put";

fn stored() -> String {
    good_record().replace(
        "title: Keep the echo cadence",
        "title: \"Keep the echo cadence \\u2019\"",
    )
}

fn put(text: &str, hash: &str) -> serde_json::Value {
    json!({"path": PATH, "content": text, "expect_sha256": hash, "session": "equivalent"})
}

fn hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

#[test]
fn an_equivalent_put_answers_changed_false_and_commits_nothing() -> Result<()> {
    let tree = fixture_clone("equivalent-noop")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let original = stored();
    let first = server.post_as("ada@example.com", PUT, &put(&original, "absent"))?;
    assert_eq!(first.status, 200, "{}", first.body);
    let before = git(&bare, &["rev-list", "--count", "main"])?;
    let sent = original
        .replace("\\u2019", "’")
        .replace("status: open", "status: 'open'");
    let reply = server.post_as("ada@example.com", PUT, &put(&sent, &hash(&original)))?;
    let after = git(&bare, &["rev-list", "--count", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        reply.body.pointer("/changes/0"),
        Some(&json!({"path": PATH, "changed": false, "kept": ["equivalent"]}))
    );
    assert_eq!(before, after);
    Ok(())
}

#[test]
fn a_changing_put_keeps_the_stored_unicode_spelling_in_the_commit() -> Result<()> {
    let tree = fixture_clone("equivalent-changing")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let original = stored();
    assert_eq!(
        server
            .post_as("ada@example.com", PUT, &put(&original, "absent"))?
            .status,
        200
    );
    let sent = format!("{}An additional fact.\n", original.replace("\\u2019", "’"));
    let reply = server.post_as("ada@example.com", PUT, &put(&sent, &hash(&original)))?;
    let committed = git(&bare, &["show", &format!("main:{PATH}")])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(
        reply.body.pointer("/changes/0/kept"),
        Some(&json!(["unicode-spelling"]))
    );
    assert!(committed.contains("\\u2019"), "{committed}");
    assert!(committed.contains("An additional fact."));
    Ok(())
}

#[test]
fn a_retried_put_after_its_settled_write_landed_is_not_stale() -> Result<()> {
    let tree = fixture_clone("equivalent-retry")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let original = stored();
    assert_eq!(
        server
            .post_as("ada@example.com", PUT, &put(&original, "absent"))?
            .status,
        200
    );
    let sent = format!("{}An additional fact.\n", original.replace("\\u2019", "’"));
    let request = put(&sent, &hash(&original));
    let first = server.post_as("ada@example.com", PUT, &request)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(
        first.body.pointer("/changes/0/kept"),
        Some(&json!(["unicode-spelling"]))
    );
    let before = git(&bare, &["rev-list", "--count", "main"])?;
    let retry = server.post_as("ada@example.com", PUT, &request)?;
    let after = git(&bare, &["rev-list", "--count", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(retry.status, 200, "{}", retry.body);
    assert_eq!(
        retry.body.pointer("/changes/0/changed"),
        Some(&json!(false))
    );
    assert_eq!(before, after);
    Ok(())
}
