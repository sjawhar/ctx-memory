use anyhow::Result;
use serde_json::json;
use sha2::{Digest, Sha256};

use crate::fixtures::good_record;
use crate::support::{fetch_window, fixture_clone, git, remote_of, remove_fixture, Reply, Server};

const PATH: &str = "decisions/equivalent.md";
const PUT: &str = "/v1/records/put";
const BATCH: &str = "/v1/records/put-batch";

fn stored() -> String {
    good_record().replace(
        "title: Keep the echo cadence",
        "title: \"Keep the echo cadence \\u2019\"",
    )
}

fn put(text: &str, hash: &str) -> serde_json::Value {
    json!({"path": PATH, "content": text, "expect_sha256": hash, "session": "equivalent"})
}

fn create_linked(server: &Server, text: &str) -> Result<Reply> {
    let index = "---\ntype: index\n---\n# Index\n\nRecords live under decisions/.\n\n[[decisions/equivalent]]\n";
    server.post_as(
        "ada@example.com",
        BATCH,
        &json!({
            "records": [
                {"path": PATH, "content": text, "expect_sha256": "absent"},
                {"path": "index.md", "content": index},
            ],
            "session": "equivalent"
        }),
    )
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
    let first = create_linked(&server, &original)?;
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
    assert_eq!(create_linked(&server, &original)?.status, 200);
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

/// A guarded put sent again after its settled write landed is not stale: it commits nothing,
/// and its record reads `changed`, as the first answer did, marked `sent-again` beside the kind
/// of settling the retry's own text needed.
#[test]
fn a_retried_put_after_its_settled_write_landed_is_not_stale() -> Result<()> {
    let tree = fixture_clone("equivalent-retry")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let original = stored();
    assert_eq!(create_linked(&server, &original)?.status, 200);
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
        retry.body.pointer("/changes/0"),
        Some(&json!({"path": PATH, "changed": true, "kept": ["equivalent", "sent-again"]})),
        "{}",
        retry.body
    );
    assert_eq!(before, after);
    Ok(())
}

#[test]
fn stale_puts_with_float_changes_are_refused_in_both_directions() -> Result<()> {
    for (index, (before, after)) in [
        ("100000000000000000001", "100000000000000000000"),
        ("100000000000000000000", "100000000000000000001"),
        ("0.0", "-0.0"),
        ("-0.0", "0.0"),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = fixture_clone(&format!("equivalent-stale-float-{index}"))?;
        fetch_window(&tree)?;
        let bare = remote_of(&tree)?;
        let server = Server::start(&tree, &[])?;
        let original =
            good_record().replace("tier: 1\n---", &format!("tier: 1\nvalue: {before}\n---"));
        assert!(original.contains(&format!("value: {before}\n")));
        let created = create_linked(&server, &original)?;
        assert_eq!(created.status, 200, "{}", created.body);
        let current = format!("{original}Another fact.\n");
        let updated = server.post_as("ada@example.com", PUT, &put(&current, &hash(&original)))?;
        assert_eq!(updated.status, 200, "{}", updated.body);
        let head = git(&bare, &["rev-parse", "main"])?;
        let stale = current.replace(&format!("value: {before}\n"), &format!("value: {after}\n"));
        assert_ne!(stale, current);
        let refused = server.post_as("ada@example.com", PUT, &put(&stale, &hash(&original)))?;
        let after_head = git(&bare, &["rev-parse", "main"])?;
        let published_text = git(&bare, &["show", &format!("main:{PATH}")])?;
        drop(server);
        remove_fixture(&tree)?;
        assert_eq!(refused.status, 409, "{}", refused.body);
        assert_eq!(refused.body.get("code"), Some(&json!("stale_record")));
        assert_eq!(head, after_head);
        assert_eq!(published_text + "\n", current);
    }
    Ok(())
}

#[test]
fn stale_puts_with_numeric_title_changes_are_refused_in_both_directions() -> Result<()> {
    let mut unexpected = Vec::new();
    for (index, (before, after)) in [
        ("+1", "1"),
        ("1", "+1"),
        ("0x10", "16"),
        ("16", "0x10"),
        ("-0", "0"),
        ("0", "-0"),
    ]
    .into_iter()
    .enumerate()
    {
        let tree = fixture_clone(&format!("equivalent-stale-title-{index}"))?;
        fetch_window(&tree)?;
        let bare = remote_of(&tree)?;
        let server = Server::start(&tree, &[])?;
        let original =
            good_record().replace("title: Keep the echo cadence", &format!("title: {before}"));
        assert!(original.contains(&format!("title: {before}\n")));
        let created = create_linked(&server, &original)?;
        assert_eq!(created.status, 200, "{}", created.body);
        let current = format!("{original}Another fact.\n");
        let updated = server.post_as("ada@example.com", PUT, &put(&current, &hash(&original)))?;
        assert_eq!(updated.status, 200, "{}", updated.body);
        let head = git(&bare, &["rev-parse", "main"])?;
        let stale = current.replace(&format!("title: {before}\n"), &format!("title: {after}\n"));
        assert_ne!(stale, current);
        let refused = server.post_as("ada@example.com", PUT, &put(&stale, &hash(&original)))?;
        let after_head = git(&bare, &["rev-parse", "main"])?;
        let published_text = git(&bare, &["show", &format!("main:{PATH}")])?;
        drop(server);
        remove_fixture(&tree)?;
        if refused.status != 409 || refused.body.get("code") != Some(&json!("stale_record")) {
            unexpected.push(format!(
                "{before} -> {after}: {} {}",
                refused.status, refused.body
            ));
        }
        assert_eq!(head, after_head);
        assert_eq!(published_text + "\n", current);
    }
    assert!(
        unexpected.is_empty(),
        "stale writes not refused: {unexpected:?}"
    );
    Ok(())
}
