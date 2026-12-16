//! The one write check over the whole tree: a put, a delete or a change is refused when the tree
//! with it in holds a structural finding the tree it starts from did not, wherever that finding
//! is, and taken when it adds none. A record a page links goes together with that page's unlink,
//! in one change.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{good_record, merge_during_the_push, put_body};
use crate::support::{commit, fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};
use crate::validation::finding_kinds;

const PUT: &str = "/v1/records/put";
const BATCH: &str = "/v1/records/put-batch";
const DELETE: &str = "/v1/records/delete";
const CHANGE: &str = "/v1/records/change";

fn page(links: &str) -> String {
    format!("---\ntype: index\n---\n# Page\n\n{links}\n")
}

fn sha256(text: &str) -> String {
    use sha2::Digest as _;
    format!("{:x}", sha2::Sha256::digest(text.as_bytes()))
}

/// Commits `files` to the fixture's `main`, as a person's merge would, before a server starts.
fn seed(tree: &Path, files: &[(&str, &str)]) -> Result<()> {
    for (path, content) in files {
        let file = tree.join(path);
        std::fs::create_dir_all(file.parent().context("a record has a directory")?)?;
        std::fs::write(file, content)?;
    }
    git(tree, &["add", "-A"])?;
    commit(tree, "the records this test starts from")?;
    git(tree, &["push", "--quiet", "origin", "main"])?;
    Ok(())
}

/// Each finding of a refusal as `(kind, path)`, in order.
fn findings(reply: &crate::support::Reply) -> Vec<(String, String)> {
    reply
        .field("findings")
        .ok()
        .and_then(Value::as_array)
        .map_or_default(|findings| {
            findings
                .iter()
                .map(|finding| {
                    let text = |name: &str| {
                        finding
                            .get(name)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    (text("kind"), text("path"))
                })
                .collect()
        })
}

/// The detail of the first finding of `kind` about `path`.
fn detail<'r>(reply: &'r crate::support::Reply, kind: &str, path: &str) -> Result<&'r str> {
    reply
        .field("findings")?
        .as_array()
        .context("findings")?
        .iter()
        .find(|finding| {
            finding.get("kind") == Some(&json!(kind)) && finding.get("path") == Some(&json!(path))
        })
        .and_then(|finding| finding.get("detail"))
        .and_then(Value::as_str)
        .with_context(|| format!("no {kind} finding about {path}: {}", reply.body))
}

/// A tree where `index.md` links `projects/p.md`, which links `decisions/kept.md`.
fn linked_chain(label: &str) -> Result<crate::support::FixtureTree> {
    let tree = fixture_clone(label)?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("index.md", &page("[[projects/p]]")),
            ("projects/p.md", &page("[[decisions/kept]]")),
            ("decisions/kept.md", &good_record()),
        ],
    )?;
    Ok(tree)
}

/// A delete that leaves a link in a page it does not write with no file is refused with that
/// gap, named by the page, and changes nothing.
#[test]
fn a_delete_that_leaves_a_gap_in_another_page_is_refused() -> Result<()> {
    let tree = linked_chain("whole-delete-gap")?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        DELETE,
        &json!({"path": "decisions/kept.md", "session": "delete-gap"}),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    let status = git(&tree, &["status", "--porcelain"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(
        findings(&reply),
        vec![("gap".to_owned(), "projects/p.md".to_owned())]
    );
    let said = detail(&reply, "gap", "projects/p.md")?;
    assert!(
        said.contains("the link decisions/kept has no file"),
        "{said}"
    );
    assert_eq!(after, before, "a refused delete moved main");
    assert!(status.is_empty(), "{status}");
    Ok(())
}

/// A delete that takes out the only link to a record is refused, naming that record.
#[test]
fn a_delete_that_orphans_a_record_is_refused() -> Result<()> {
    let tree = fixture_clone("whole-delete-orphan")?;
    fetch_window(&tree)?;
    // Nothing links projects/p.md, so deleting it leaves no gap: only decisions/kept.md loses
    // its one link.
    seed(
        &tree,
        &[
            ("projects/p.md", &page("[[decisions/kept]]")),
            ("decisions/kept.md", &good_record()),
        ],
    )?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        DELETE,
        &json!({"path": "projects/p.md", "session": "delete-orphan"}),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(
        findings(&reply),
        vec![("orphan".to_owned(), "decisions/kept.md".to_owned())]
    );
    assert_eq!(after, before, "a refused delete moved main");
    Ok(())
}

/// A put whose new record shares a name another page links by its stem makes that link
/// ambiguous, in a page the put does not write: it is refused with that finding. The index links
/// `decisions/kept.md` by its full path too, so the ambiguity orphans nothing.
#[test]
fn a_put_that_makes_another_page_ambiguous_is_refused() -> Result<()> {
    let tree = fixture_clone("whole-put-ambiguous")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("index.md", &page("[[projects/p]]\n[[decisions/kept]]")),
            ("projects/p.md", &page("[[kept]]")),
            ("decisions/kept.md", &good_record()),
        ],
    )?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({"records": [
            {"path": "notes/kept.md", "content": good_record()},
            {"path": "index.md", "content": page("[[projects/p]]\n[[decisions/kept]]\n[[notes/kept]]")},
        ], "session": "put-ambiguous"}),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(
        findings(&reply),
        vec![("ambiguous".to_owned(), "projects/p.md".to_owned())]
    );
    assert_eq!(after, before);
    Ok(())
}

/// A gap the tree already holds is no finding of the write that keeps it: a put of the page
/// that holds it lands.
#[test]
fn a_finding_already_in_the_base_does_not_refuse_a_write() -> Result<()> {
    let tree = fixture_clone("whole-base-finding")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("index.md", &page("[[projects/old]]")),
            ("projects/old.md", &page("[[decisions/missing-thing]]")),
        ],
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "projects/old.md",
            &page("[[decisions/missing-thing]]\n\nOne more line."),
            "base-finding",
        ),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    Ok(())
}

/// The control beside [`a_finding_already_in_the_base_does_not_refuse_a_write`]: a gap is keyed
/// by its page and its target, so a second missing link in the page that already holds one is a
/// new finding, and the put that adds it is refused with that link alone.
#[test]
fn a_new_gap_beside_an_existing_one_in_the_same_page_is_refused() -> Result<()> {
    let tree = fixture_clone("whole-second-gap")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("index.md", &page("[[projects/old]]")),
            ("projects/old.md", &page("[[decisions/missing-thing]]")),
        ],
    )?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "projects/old.md",
            &page("[[decisions/missing-thing]]\n[[decisions/another-missing-thing]]"),
            "second-gap",
        ),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(
        findings(&reply),
        vec![("gap".to_owned(), "projects/old.md".to_owned())]
    );
    let said = detail(&reply, "gap", "projects/old.md")?;
    assert!(said.contains("decisions/another-missing-thing"), "{said}");
    assert!(!said.contains("decisions/missing-thing "), "{said}");
    assert_eq!(after, before, "a refused put moved main");
    Ok(())
}

/// A record a page links and the page's put that takes the link out go in one change: one
/// commit, the record gone and the page as written.
#[test]
fn a_linked_record_and_its_pages_unlink_in_one_change_are_taken() -> Result<()> {
    let tree = linked_chain("whole-change")?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as("ada@example.com", CHANGE, &change_body())?;
    let parent = git(&bare, &["rev-parse", "main~1"])?;
    let files = git(&bare, &["show", "--name-only", "--format=", "main"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let written = git(&bare, &["show", "main:projects/p.md"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert_eq!(parent, before, "the change is not one commit on main");
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        ["decisions/kept.md", "projects/p.md"]
    );
    assert!(!listing.contains("decisions/kept.md"), "{listing}");
    assert_eq!(written.trim_end(), page("").trim_end());
    Ok(())
}

/// The change [`a_linked_record_and_its_pages_unlink_in_one_change_are_taken`] sends.
fn change_body() -> Value {
    json!({
        "deletes": [{"expect_sha256": sha256(&good_record()), "path": "decisions/kept.md"}],
        "puts": [{
            "content": page(""),
            "expect_sha256": sha256(&page("[[decisions/kept]]")),
            "path": "projects/p.md",
        }],
        "session": "change",
    })
}

/// A change sent again after it landed, as a client sends it after a timeout, finds each file
/// already as it leaves it: it is answered as written, with the commit it landed in, makes no
/// second commit, and reports each record as changed, marked `sent-again`, as the first answer
/// would have: the write did change them, and the runner reads that evidence.
#[test]
fn a_change_sent_again_after_it_landed_is_answered_as_written() -> Result<()> {
    let tree = linked_chain("whole-change-again")?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let first = server.post_as("ada@example.com", CHANGE, &change_body())?;
    let landed = git(&bare, &["rev-parse", "main"])?;
    let again = server.post_as("ada@example.com", CHANGE, &change_body())?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.text("commit")?, landed);
    assert_eq!(after, landed, "the change sent again made a second commit");
    assert_eq!(
        again.field("changes")?,
        &json!([
            {"path": "decisions/kept.md", "changed": true, "kept": ["sent-again"]},
            {"path": "projects/p.md", "changed": true, "kept": ["sent-again"]},
        ]),
        "{}",
        again.body
    );
    Ok(())
}

/// A guarded put sent again after it landed reports its record as changed, marked
/// `sent-again`. Its control, in the same test: a guarded put of the text the record already
/// holds, naming that text's hash, changed nothing and says so, unmarked.
#[test]
fn a_guarded_put_sent_again_reports_its_change_and_an_unchanged_put_does_not() -> Result<()> {
    let tree = linked_chain("whole-put-again")?;
    let server = Server::start(&tree, &[])?;
    let edited = format!("{}\nAn edit.\n", good_record());
    let body = json!({
        "path": "decisions/kept.md",
        "content": edited,
        "expect_sha256": sha256(&good_record()),
        "session": "put-again",
    });
    let first = server.post_as("ada@example.com", PUT, &body)?;
    let again = server.post_as("ada@example.com", PUT, &body)?;
    let unchanged = server.post_as(
        "ada@example.com",
        PUT,
        &json!({
            "path": "decisions/kept.md",
            "content": edited,
            "expect_sha256": sha256(&edited),
            "session": "put-unchanged",
        }),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(
        first.field("changes")?,
        &json!([{"path": "decisions/kept.md", "changed": true}]),
        "{}",
        first.body
    );
    assert_eq!(again.status, 200, "{}", again.body);
    assert_eq!(again.text("commit")?, first.text("commit")?);
    assert_eq!(
        again.field("changes")?,
        &json!([{"path": "decisions/kept.md", "changed": true, "kept": ["sent-again"]}]),
        "{}",
        again.body
    );
    assert_eq!(unchanged.status, 200, "control: {}", unchanged.body);
    assert_eq!(
        unchanged.field("changes")?,
        &json!([{"path": "decisions/kept.md", "changed": false}]),
        "control: {}",
        unchanged.body
    );
    Ok(())
}

/// The change [`change_body`] sends, with each hash it names given by `delete` and `put`.
fn change_with(delete: &str, put: &str) -> Value {
    json!({
        "deletes": [{"expect_sha256": delete, "path": "decisions/kept.md"}],
        "puts": [{"content": page(""), "expect_sha256": put, "path": "projects/p.md"}],
        "session": "stale-change",
    })
}

/// A change is guarded as every write is: one whose page put names a hash the page no longer
/// has, as when another session edited the page since it was read, is refused `409`
/// `stale_record`, names the page, and changes nothing, the record included.
#[test]
fn a_stale_page_put_inside_a_change_is_refused_409_stale_record() -> Result<()> {
    let tree = linked_chain("whole-change-stale-put")?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        CHANGE,
        &change_with(&sha256(&good_record()), &sha256("a page text nobody wrote")),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(reply.text("code")?, "stale_record", "{}", reply.body);
    assert_eq!(
        reply.field("paths")?,
        &json!(["projects/p.md"]),
        "{}",
        reply.body
    );
    assert_eq!(after, before, "a stale change moved main");
    assert!(listing.contains("decisions/kept.md"), "{listing}");
    Ok(())
}

/// A delete in a change names the hash of the record its writer read: one that names a hash the
/// record no longer has is refused `409` `stale_record`, names the record, and changes nothing.
#[test]
fn a_stale_delete_inside_a_change_is_refused() -> Result<()> {
    let tree = linked_chain("whole-change-stale-delete")?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        CHANGE,
        &change_with(
            &sha256("a record text nobody wrote"),
            &sha256(&page("[[decisions/kept]]")),
        ),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    let page_now = git(&bare, &["show", "main:projects/p.md"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 409, "{}", reply.body);
    assert_eq!(reply.text("code")?, "stale_record", "{}", reply.body);
    assert_eq!(
        reply.field("paths")?,
        &json!(["decisions/kept.md"]),
        "{}",
        reply.body
    );
    assert_eq!(after, before, "a stale change moved main");
    assert!(page_now.contains("[[decisions/kept]]"), "{page_now}");
    Ok(())
}

/// A change whose delete is sound and whose put adds a gap is refused whole: the deleted record
/// is back in the clone and on the remote, the put's target holds what it held, and the server
/// serves the record it was asked to delete.
#[test]
fn a_change_whose_put_adds_a_finding_restores_the_record_it_deletes() -> Result<()> {
    let tree = linked_chain("whole-change-rollback")?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [{"expect_sha256": sha256(&good_record()), "path": "decisions/kept.md"}],
            "puts": [{
                "content": page("[[decisions/a-record-that-does-not-exist]]"),
                "expect_sha256": sha256(&page("[[decisions/kept]]")),
                "path": "projects/p.md",
            }],
            "session": "change-rollback",
        }),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    let shown = server.command(&["record", "show", "decisions/kept.md"])?;
    let page_now = std::fs::read_to_string(tree.join("projects/p.md"))?;
    let kept_on_disk = tree.join("decisions/kept.md").exists();
    let status = git(&tree, &["status", "--porcelain"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(
        findings(&reply),
        vec![("gap".to_owned(), "projects/p.md".to_owned())]
    );
    assert_eq!(after, before, "a refused change moved main");
    assert!(
        kept_on_disk,
        "the refused change left the deleted record off the clone"
    );
    assert_eq!(page_now, page("[[decisions/kept]]"));
    assert!(status.is_empty(), "{status}");
    assert_eq!(shown.field("exit_code")?, &json!(0), "{}", shown.body);
    assert!(
        shown.text("stdout")?.contains("type: decision"),
        "{}",
        shown.body
    );
    Ok(())
}

/// Two records that link only each other: removing either alone leaves a link with no record
/// in the other and orphans it, so no change of one delete removes them. One change that removes
/// both, each with its hash, adds no finding and lands in one commit; its control, in the same
/// test, is the delete of one alone, refused with that gap and that orphan. That control fails
/// before the whole-tree check, which took a lone delete unchecked, and passes after it.
#[test]
fn a_cycle_of_two_records_is_removed_together_in_one_change() -> Result<()> {
    let tree = fixture_clone("whole-change-cycle")?;
    fetch_window(&tree)?;
    // Stems the fixture's seed page does not link, so only the pair links the pair.
    let first = page("[[smoke/cycle-two]]");
    let second = page("[[smoke/cycle-one]]");
    seed(
        &tree,
        &[
            ("smoke/cycle-one.md", &first),
            ("smoke/cycle-two.md", &second),
        ],
    )?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let alone = server.post_as(
        "ada@example.com",
        DELETE,
        &json!({"path": "smoke/cycle-one.md", "session": "cycle-alone"}),
    )?;
    let after_alone = git(&bare, &["rev-parse", "main"])?;
    let together = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [
                {"expect_sha256": sha256(&first), "path": "smoke/cycle-one.md"},
                {"expect_sha256": sha256(&second), "path": "smoke/cycle-two.md"},
            ],
            "puts": [],
            "session": "cycle-together",
        }),
    )?;
    let parent = git(&bare, &["rev-parse", "main~1"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(alone.status, 422, "control: {}", alone.body);
    assert_eq!(
        findings(&alone),
        vec![
            ("gap".to_owned(), "smoke/cycle-two.md".to_owned()),
            ("orphan".to_owned(), "smoke/cycle-two.md".to_owned()),
        ],
        "control: {}",
        alone.body
    );
    assert_eq!(after_alone, before, "a refused delete moved main");
    assert_eq!(together.status, 200, "{}", together.body);
    assert_eq!(parent, before, "the change is not one commit on main");
    assert!(!listing.contains("smoke/"), "{listing}");
    Ok(())
}

/// A link that is ambiguous in the tree already stays one finding when another record gains
/// its name: the finding is keyed by the page and the link, not by the candidates, so a write
/// beside it, the page's own included, lands.
#[test]
fn an_existing_ambiguous_link_gaining_a_candidate_refuses_nothing() -> Result<()> {
    let tree = fixture_clone("whole-ambiguous-candidate")?;
    fetch_window(&tree)?;
    let index = page("[[projects/p]]\n[[decisions/kept]]\n[[notes/kept]]");
    seed(
        &tree,
        &[
            ("index.md", &index),
            ("projects/p.md", &page("[[kept]]")),
            ("decisions/kept.md", &good_record()),
            ("notes/kept.md", &good_record()),
        ],
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({"records": [
            {"path": "other/kept.md", "content": good_record()},
            {"path": "index.md", "content": page("[[projects/p]]\n[[decisions/kept]]\n[[notes/kept]]\n[[other/kept]]")},
            {"path": "projects/p.md", "content": page("[[kept]]\n\nEdited.")},
        ], "session": "ambiguous-candidate"}),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    Ok(())
}

/// An unsourced negative the tree already holds is keyed by its record and its words, not its
/// line: a put that adds a paragraph above it lands.
#[test]
fn a_record_whose_negative_moves_to_another_line_refuses_nothing() -> Result<()> {
    let tree = fixture_clone("whole-negative-moves")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("index.md", &page("[[claims/absence]]")),
            (
                "claims/absence.md",
                "---\ntype: note\n---\n\nThe vendor was never told about the renewal.\n",
            ),
        ],
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "claims/absence.md",
            "---\ntype: note\n---\n\nA new first paragraph.\n\nThe vendor was never told about the renewal.\n",
            "negative-moves",
        ),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    Ok(())
}

/// A person's merge that lands during the write's push brings a gap into the very page the
/// write changes. The write is rebased onto it and checked against the merged tree, so the
/// merge's gap is not the write's: it lands, beside it.
#[test]
fn a_finding_merged_upstream_during_a_rebase_is_not_blamed_on_the_write() -> Result<()> {
    let tree = fixture_clone("whole-rebase-upstream")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    merge_during_the_push(
        &tree,
        "index.md",
        "---\ntype: index\n---\n# Index [[decisions/merged-gap]]\n\nRecords live under decisions/.\n",
    )?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "index.md",
            "---\ntype: index\n---\n# Index\n\nRecords live under decisions/.\n\nWritten by the server test.\n",
            "rebased",
        ),
    )?;
    let landed = git(&bare, &["show", "main:index.md"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    assert!(landed.contains("[[decisions/merged-gap]]"), "{landed}");
    assert!(landed.contains("Written by the server test."), "{landed}");
    Ok(())
}

/// When the tree a write starts from cannot load, nothing tells a new finding from an old one,
/// so the check is the absolute one: a written record with a gap on its own path is refused, and
/// standard error says the base could not load. Its control, in the same test: the same record
/// without the gap repairs the unreadable record and lands.
#[test]
fn an_unreadable_base_still_refuses_a_written_page_with_a_gap() -> Result<()> {
    let tree = fixture_clone("whole-unreadable-gap")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let root = tree.parent().context("fixture root")?;
    let stderr_path = root.join("server-stderr");
    let server = Server::start_with_stderr(
        &tree,
        &["--pull-interval", "3600"],
        std::fs::File::create(&stderr_path)?,
    )?;
    let other = root.join("outside-unreadable");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside-unreadable",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(other.join("decisions/bad.md"), [0xff, 0xfe])?;
    git(&other, &["add", "decisions/bad.md"])?;
    commit(&other, "add an unreadable record")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    let gapped = format!(
        "{}\nIt replaces [[a-record-that-does-not-exist]].\n",
        good_record()
    );
    let refused = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/bad.md", &gapped, "unreadable-gap"),
    )?;
    let repaired = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/bad.md", &good_record(), "unreadable-repair"),
    )?;
    drop(server);
    let stderr = std::fs::read_to_string(&stderr_path)?;
    remove_fixture(&tree)?;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(
        findings(&refused),
        vec![("gap".to_owned(), "decisions/bad.md".to_owned())]
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("write check base could not load: ")),
        "{stderr}"
    );
    assert_eq!(repaired.status, 200, "control: {}", repaired.body);
    Ok(())
}

/// A broken rules page refuses a delete and a change as it refuses a put, until a reviewed
/// change on GitHub fixes it.
#[test]
fn a_broken_rules_page_refuses_a_delete_and_a_change_too() -> Result<()> {
    let tree = fixture_clone("whole-rules-delete")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            ("rules.md", "---\ntype: index\n---\n# Rules\n"),
            ("decisions/stray.md", &good_record()),
        ],
    )?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let deleted = server.post_as(
        "ada@example.com",
        DELETE,
        &json!({"path": "decisions/stray.md", "session": "rules-delete"}),
    )?;
    let changed = server.post_as(
        "ada@example.com",
        CHANGE,
        &json!({
            "deletes": [{"expect_sha256": sha256(&good_record()), "path": "decisions/stray.md"}],
            "puts": [],
            "session": "rules-change",
        }),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    for reply in [&deleted, &changed] {
        assert_eq!(reply.status, 422, "{}", reply.body);
        assert_eq!(finding_kinds(reply), vec!["rules-wrong-type".to_owned()]);
    }
    assert_eq!(after, before);
    Ok(())
}

/// Control, as before this check: a put that adds no finding lands.
#[test]
fn a_put_with_no_new_finding_is_accepted() -> Result<()> {
    let tree = fixture_clone("whole-control-clean")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({"records": [
            {"path": "decisions/linked-new.md", "content": good_record()},
            {"path": "index.md", "content": page("[[decisions/linked-new]]")},
        ], "session": "control-clean"}),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 200, "{}", reply.body);
    Ok(())
}

/// Control, as before this check: a broken rules page refuses a put.
#[test]
fn a_broken_rules_page_refuses_every_write() -> Result<()> {
    let tree = fixture_clone("whole-control-rules")?;
    fetch_window(&tree)?;
    seed(&tree, &[("rules.md", "---\ntype: index\n---\n# Rules\n")])?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "decisions/under-broken-rules.md",
            &good_record(),
            "control-rules",
        ),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert_eq!(finding_kinds(&reply), vec!["rules-wrong-type".to_owned()]);
    Ok(())
}

/// Control, as before this check: a written record that breaks its type's schema is refused,
/// even when the tree already held it that way. A schema finding is the written record's own,
/// not one the write may keep.
#[test]
fn a_written_record_with_a_schema_finding_is_refused() -> Result<()> {
    let tree = fixture_clone("whole-control-schema")?;
    fetch_window(&tree)?;
    seed(
        &tree,
        &[
            (
                "schemas/decision.yaml",
                "type: object\nrequired: [type, status, statement]\n",
            ),
            ("index.md", &page("[[decisions/schema]]")),
            ("decisions/schema.md", &good_record()),
        ],
    )?;
    let server = Server::start(&tree, &[])?;
    let reply = server.post_as(
        "ada@example.com",
        PUT,
        &put_body(
            "decisions/schema.md",
            &format!("{}\nAn edit.\n", good_record()),
            "control-schema",
        ),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 422, "{}", reply.body);
    assert!(
        finding_kinds(&reply).contains(&"schema".to_owned()),
        "{}",
        reply.body
    );
    Ok(())
}
