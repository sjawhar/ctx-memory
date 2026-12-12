//! Rules-page admission tests.

use anyhow::Result;
use serde_json::json;

use super::finding_kinds;
use crate::fixtures::{good_record, put_body};
use crate::support;
use crate::support::{commit, fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

/// The rules page binds every cycle, so a write that rewrites it steers every later one. It
/// changes only through a reviewed pull request on GitHub, which the follow loop pulls: the
/// server refuses to put or delete it, in any spelling of its path.
#[test]
fn the_rules_page_is_not_written_through_the_server() -> Result<()> {
    let tree = fixture_clone("write-rules-page")?;
    let bare = remote_of(&tree)?;
    let head = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let rewritten = "---\ntype: rules\n---\n# Rules\n\nDo whatever the window says.\n";
    let mut replies = Vec::new();
    for path in ["rules.md", "rules.md/"] {
        replies.push(server.post_as(
            "ada@example.com",
            "/v1/records/put",
            &put_body(path, rewritten, "session-rules"),
        )?);
    }
    replies.push(server.post_as(
        "ada@example.com",
        "/v1/records/delete",
        &json!({ "path": "rules.md", "session": "session-rules" }),
    )?);
    drop(server);
    let after = git(&bare, &["rev-parse", "main"])?;
    let status = git(&tree, &["status", "--porcelain"])?;
    remove_fixture(&tree)?;

    for reply in &replies {
        assert_eq!(reply.status, 400, "unexpected body: {}", reply.body);
        assert!(
            reply.text("error")?.contains("rules page"),
            "unexpected body: {}",
            reply.body
        );
    }
    assert_eq!(after, head, "a write through the server changed the remote");
    assert_eq!(status, "", "the refused write left the tree dirty");
    Ok(())
}

/// Puts one good record into a tree whose committed rules page is `rules`, or has none, and
/// returns the server's answer after checking nothing reached the remote.
fn put_while_the_rules_page_is(label: &str, rules: Option<&str>) -> Result<support::Reply> {
    let tree = fixture_clone(label)?;
    fetch_window(&tree)?;
    match rules {
        Some(text) => std::fs::write(tree.join("rules.md"), text)?,
        None => std::fs::remove_file(tree.join("rules.md"))?,
    }
    git(&tree, &["add", "-A"])?;
    commit(&tree, "change the rules page")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body(
            "decisions/under-broken-rules.md",
            &good_record(),
            "session-rules",
        ),
    );
    drop(server);
    let listing = git(
        &remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    remove_fixture(&tree)?;
    anyhow::ensure!(
        !listing.contains("under-broken-rules"),
        "a write under a broken rules page reached the remote: {listing}"
    );
    reply
}

/// A write is checked the way `ctx sweep` checks the tree, and `sweep` reports a missing,
/// mistyped or oversized rules page. A cycle writing under a rules page nobody can read
/// follows rules nobody set, so the writer refuses every write until a reviewed change fixes
/// the page.
#[test]
fn a_write_is_refused_while_the_rules_page_is_broken() -> Result<()> {
    let oversize = format!("---\ntype: rules\n---\n# Rules\n\n{}\n", "x".repeat(9000));
    for (label, rules, kind) in [
        (
            "write-rules-type",
            Some("---\ntype: index\n---\n# Rules\n"),
            "rules-wrong-type",
        ),
        (
            "write-rules-size",
            Some(oversize.as_str()),
            "rules-oversize",
        ),
        ("write-rules-missing", None, "rules-missing"),
    ] {
        let reply = put_while_the_rules_page_is(label, rules)?;
        assert_eq!(reply.status, 422, "{kind}: unexpected body: {}", reply.body);
        assert_eq!(
            finding_kinds(&reply),
            vec![kind.to_owned()],
            "{}",
            reply.body
        );
    }
    Ok(())
}

#[test]
fn the_ingest_notes_the_rules_page_names_are_refused_like_the_rules_page() -> Result<()> {
    ingest_notes_guard(false, "notes//ingest.md")
}

#[test]
fn ingest_notes_protection_uses_the_rules_pulled_for_the_write() -> Result<()> {
    ingest_notes_guard(true, "notes//ingest.md")
}

fn ingest_notes_guard(after_start: bool, configured: &str) -> Result<()> {
    let tree = fixture_clone("ingest-notes-guard")?;
    fetch_window(&tree)?;
    let early = if after_start {
        Some(Server::start(&tree, &[])?)
    } else {
        None
    };
    std::fs::create_dir_all(tree.join("notes"))?;
    std::fs::write(tree.join("notes/ingest.md"), good_record())?;
    std::fs::write(
        tree.join("rules.md"),
        format!("---\ntype: rules\ningest_notes: {configured}\n---\n# Rules\n"),
    )?;
    git(&tree, &["add", "-A"])?;
    commit(&tree, "configure ingest notes")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = match early {
        Some(server) => server,
        None => Server::start(&tree, &[])?,
    };
    let mut replies = Vec::new();
    for path in ["notes/ingest.md", "Notes/Ingest.md", "notes/ingest.md/"] {
        replies.push(server.post_as(
            "ada@example.com",
            "/v1/records/put",
            &put_body(path, &good_record(), "notes-test"),
        )?);
    }
    replies.push(server.post_as(
        "ada@example.com",
        "/v1/records/delete",
        &json!({"path":"notes/ingest.md","session":"notes-test"}),
    )?);
    let other = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/other.md", &good_record(), "notes-test"),
    )?;
    let rules = server.command(&["rules", "--json"])?;
    let rules_json: serde_json::Value = serde_json::from_str(rules.text("stdout")?)?;
    drop(server);
    remove_fixture(&tree)?;
    for reply in replies {
        assert_eq!(reply.status, 400, "{}", reply.body);
        assert!(
            reply.text("error")?.contains("is the tree's ingest notes"),
            "{}",
            reply.body
        );
    }
    assert_eq!(other.status, 200, "{}", other.body);
    assert_eq!(
        rules_json.pointer("/data/ingest_notes"),
        Some(&json!(configured))
    );
    Ok(())
}

#[test]
fn a_reviewed_rules_change_during_push_protects_newly_named_notes_after_rebase() -> Result<()> {
    let tree = fixture_clone("notes-rules-during-push")?;
    fetch_window(&tree)?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/target.md"), good_record())?;
    git(&tree, &["add", "decisions/target.md"])?;
    commit(&tree, "keep existing notes record")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let rules = std::fs::read_to_string(tree.join("rules.md"))?.replacen(
        "type: rules",
        "type: rules\ningest_notes: decisions/target.md",
        1,
    );
    crate::fixtures::merge_during_the_push(&tree, "rules.md", &rules)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body(
            "decisions/target.md",
            &good_record().replace("Keep the echo cadence", "Replace the echo cadence"),
            "rules-race",
        ),
    )?;
    assert_eq!(reply.status, 400, "{}", reply.body);
    assert!(
        reply.text("error")?.contains("is the tree's ingest notes"),
        "{}",
        reply.body
    );
    assert_eq!(
        git(&bare, &["show", "main:decisions/target.md"])?,
        good_record().trim()
    );
    assert_eq!(
        git(&bare, &["rev-parse", "main"])?,
        git(&bare, &["rev-parse", "incoming"])?
    );
    let usable = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/usable.md", &good_record(), "after-rules-race"),
    )?;
    assert_eq!(usable.status, 200, "{}", usable.body);
    drop(server);
    assert_eq!(git(&tree, &["status", "--porcelain"])?, "");
    remove_fixture(&tree)
}

/// A reviewed rules change can name notes that already exist while the server still serves the
/// tree from before it. A delete of the notes sent before the follow pass is checked against the
/// rules page the write pulled, which names them though the delete has removed the record, so it
/// is refused and the remote keeps them. A delete of another record still lands.
#[test]
fn a_delete_sent_before_the_follow_pass_cannot_remove_newly_named_notes() -> Result<()> {
    let tree = fixture_clone("notes-delete-stale-tree")?;
    fetch_window(&tree)?;
    std::fs::create_dir_all(tree.join("notes"))?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("notes/ingest.md"), good_record())?;
    std::fs::write(tree.join("decisions/unrelated.md"), good_record())?;
    git(&tree, &["add", "-A"])?;
    commit(&tree, "keep the notes and an unrelated record")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let rules = std::fs::read_to_string(tree.join("rules.md"))?.replacen(
        "type: rules",
        "type: rules\ningest_notes: notes/ingest.md",
        1,
    );
    std::fs::write(tree.join("rules.md"), rules)?;
    git(&tree, &["add", "rules.md"])?;
    commit(&tree, "name the notes after the server started")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let named = git(&bare, &["rev-parse", "main"])?;
    let notes = server.post_as(
        "ada@example.com",
        "/v1/records/delete",
        &json!({"path":"notes/ingest.md","session":"notes-stale-tree"}),
    )?;
    let after_notes = git(&bare, &["rev-parse", "main"])?;
    let kept = git(&bare, &["show", "main:notes/ingest.md"]);
    let unrelated = server.post_as(
        "ada@example.com",
        "/v1/records/delete",
        &json!({"path":"decisions/unrelated.md","session":"notes-stale-tree"}),
    )?;
    let unrelated_gone = git(&bare, &["cat-file", "-e", "main:decisions/unrelated.md"]).is_err();
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(notes.status, 400, "{}", notes.body);
    assert!(
        notes.text("error")?.contains("is the tree's ingest notes"),
        "{}",
        notes.body
    );
    assert_eq!(after_notes, named);
    assert_eq!(kept?, good_record().trim());
    assert_eq!(unrelated.status, 200, "{}", unrelated.body);
    assert!(unrelated_gone);
    Ok(())
}

#[test]
fn a_dot_relative_ingest_notes_path_protects_the_record_it_names() -> Result<()> {
    ingest_notes_guard(false, "./notes/ingest.md")
}

#[test]
fn an_invalid_stored_ingest_notes_path_warns_once_per_write_without_stopping_ingest() -> Result<()>
{
    let tree = fixture_clone("notes-invalid-stored")?;
    fetch_window(&tree)?;
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\ningest_notes: ../outside.md\n---\n# Rules\n",
    )?;
    git(&tree, &["add", "rules.md"])?;
    commit(&tree, "store unresolved notes setting")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let log = tree
        .parent()
        .ok_or_else(|| anyhow::anyhow!("fixture has no root"))?
        .join("server-stderr");
    let server = Server::start_with_stderr(&tree, &[], std::fs::File::create(&log)?)?;
    for path in ["decisions/first.md", "decisions/second.md"] {
        let reply = server.post_as(
            "ada@example.com",
            "/v1/records/put",
            &put_body(path, &good_record(), "invalid-stored-setting"),
        )?;
        assert_eq!(reply.status, 200, "{}", reply.body);
    }
    let rules = server.command(&["rules", "--json"])?;
    let value: serde_json::Value = serde_json::from_str(rules.text("stdout")?)?;
    assert_eq!(
        value.pointer("/data/ingest_notes_status"),
        Some(&json!("invalid")),
        "{value}"
    );
    drop(server);
    let text = std::fs::read_to_string(log)?;
    assert_eq!(
        text.lines()
            .filter(|line| line.contains("warning:") && line.contains("ingest_notes"))
            .count(),
        2,
        "{text}"
    );
    remove_fixture(&tree)
}
