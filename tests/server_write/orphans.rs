mod table;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{good_record, merge_during_the_push, put_body};
use crate::support::{commit, fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};
use crate::validation::finding_kinds;

const PUT: &str = "/v1/records/put";
const BATCH: &str = "/v1/records/put-batch";

fn batch(records: &[(&str, &str)]) -> Value {
    let records: Vec<_> = records
        .iter()
        .map(|(path, content)| json!({"path": path, "content": content}))
        .collect();
    json!({"records": records, "session": "orphan-test"})
}

#[test]
fn a_new_record_no_page_links_is_refused_422_orphan_naming_it_and_moves_nothing() -> Result<()> {
    let tree = fixture_clone("orphan-alone")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/lonely.md", &good_record(), "alone"),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    let status = git(&tree, &["status", "--porcelain"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan"]);
    let finding = answer
        .field("findings")?
        .as_array()
        .and_then(|f| f.first())
        .context("orphan finding")?;
    assert_eq!(finding.get("path"), Some(&json!("decisions/lonely.md")));
    let detail = finding
        .get("detail")
        .and_then(Value::as_str)
        .context("orphan detail")?;
    assert!(
        detail.contains("no page links to decisions/lonely.md once this write is in"),
        "{detail}"
    );
    assert!(detail.contains("`[[decisions/lonely.md]]`"), "{detail}");
    assert_eq!(after, before);
    assert!(status.is_empty(), "{status}");
    Ok(())
}

#[test]
fn a_batch_of_new_records_no_page_links_is_refused_whole_naming_each() -> Result<()> {
    let tree = fixture_clone("orphan-batch")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let record = good_record();
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("decisions/lone-one.md", &record),
            ("decisions/lone-two.md", &record),
        ]),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan", "orphan"]);
    let paths: Vec<_> = answer
        .field("findings")?
        .as_array()
        .context("findings")?
        .iter()
        .filter_map(|finding| finding.get("path").and_then(Value::as_str))
        .collect();
    assert_eq!(paths, ["decisions/lone-one.md", "decisions/lone-two.md"]);
    assert_eq!(after, before);
    Ok(())
}

#[test]
fn a_new_record_put_with_the_page_that_links_it_lands_in_one_commit() -> Result<()> {
    let tree = fixture_clone("orphan-linked")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(&tree, &[])?;
    let page = "---\ntype: index\n---\n# Index\n\n[[decisions/child]]\n";
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[("decisions/child.md", &good_record()), ("index.md", page)]),
    )?;
    let parent = git(&bare, &["rev-parse", "main~1"])?;
    let files = git(&bare, &["show", "--name-only", "--format=", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(parent, before);
    assert_eq!(
        files.lines().collect::<Vec<_>>(),
        ["decisions/child.md", "index.md"]
    );
    Ok(())
}

#[test]
fn two_new_records_that_link_each_other_land_without_a_parent() -> Result<()> {
    let tree = fixture_clone("orphan-pair")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let left = format!("{}\n[[decisions/orphan-right]]\n", good_record());
    let right = format!("{}\n[[decisions/orphan-left]]\n", good_record());
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("decisions/orphan-left.md", &left),
            ("decisions/orphan-right.md", &right),
        ]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 200, "{}", answer.body);
    Ok(())
}

#[test]
fn an_update_that_takes_out_the_only_link_to_a_record_is_refused_naming_that_record() -> Result<()>
{
    let tree = fixture_clone("orphan-drop-link")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let linking_page = "---\ntype: index\n---\n# Page\n\n[[decisions/kept]]\n";
    let page = "---\ntype: index\n---\n# Page\n";
    let index = "---\ntype: index\n---\n# Index\n\n[[projects/p]]\n";
    let initial = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", index),
            ("projects/p.md", linking_page),
            ("decisions/kept.md", &good_record()),
        ]),
    )?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("projects/p.md", page, "drop-link"),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(initial.status, 200, "{}", initial.body);
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan"]);
    let finding = answer
        .field("findings")?
        .as_array()
        .and_then(|findings| findings.first())
        .context("orphan finding")?;
    assert_eq!(finding.get("path"), Some(&json!("decisions/kept.md")));
    assert!(
        finding
            .get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| detail.contains("This write does not write decisions/kept.md")),
        "{finding}"
    );
    Ok(())
}

#[test]
fn a_write_beside_or_onto_an_orphan_main_already_has_lands() -> Result<()> {
    let tree = fixture_clone("orphan-existing")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let swept = server.command(&["--json", "sweep"])?;
    let result: Value = serde_json::from_str(swept.text("stdout")?)?;
    assert!(
        result
            .pointer("/data/orphans")
            .and_then(Value::as_array)
            .is_some_and(|orphans| orphans.contains(&json!("index.md"))),
        "{result}"
    );
    let page = "---\ntype: index\n---\n# Index updated\n";
    let onto = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("index.md", page, "existing"),
    )?;
    let linking = "---\ntype: index\n---\n# Index updated\n\n[[decisions/child]]\n";
    let beside = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", linking),
            ("decisions/child.md", &good_record()),
        ]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(onto.status, 200, "{}", onto.body);
    assert_eq!(beside.status, 200, "{}", beside.body);
    Ok(())
}

#[test]
fn a_delete_that_leaves_a_record_unlinked_lands_and_the_sweep_reports_it() -> Result<()> {
    let tree = fixture_clone("orphan-delete")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    let linking_page = "---\ntype: index\n---\n# Page\n\n[[decisions/kept]]\n";
    let index = "---\ntype: index\n---\n# Index\n\n[[projects/p]]\n";
    let initial = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", index),
            ("projects/p.md", linking_page),
            ("decisions/kept.md", &good_record()),
        ]),
    )?;
    let answer = server.post_as(
        "ada@example.com",
        "/v1/records/delete",
        &json!({"path":"projects/p.md", "session":"delete-link"}),
    )?;
    let swept = server.command(&["--json", "sweep"])?;
    let result: Value = serde_json::from_str(swept.text("stdout")?)?;
    let next_index = "---\ntype: index\n---\n# Index\n\n[[decisions/next]]\n";
    let next = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", next_index),
            ("decisions/next.md", &good_record()),
        ]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(initial.status, 200, "{}", initial.body);
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(next.status, 200, "{}", next.body);
    assert!(
        result
            .pointer("/data/orphans")
            .and_then(Value::as_array)
            .is_some_and(|orphans| orphans.contains(&json!("decisions/kept.md"))),
        "{result}"
    );
    Ok(())
}

#[test]
fn a_put_after_main_moved_under_the_server_is_not_refused_for_an_orphan_the_pull_brought(
) -> Result<()> {
    let tree = fixture_clone("orphan-pull")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let root = tree.parent().context("fixture root")?;
    let other = root.join("outside");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(other.join("decisions/elsewhere.md"), good_record())?;
    git(&other, &["add", "."])?;
    commit(&other, "an unrelated orphan")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    let page = "---\ntype: index\n---\n# Index\n\n[[decisions/child]]\n";
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[("decisions/child.md", &good_record()), ("index.md", page)]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 200, "{}", answer.body);
    Ok(())
}

#[test]
fn a_put_rebased_onto_a_main_with_an_orphan_of_its_own_lands() -> Result<()> {
    let tree = fixture_clone("orphan-rebase-existing")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    merge_during_the_push(&tree, "decisions/merged.md", &good_record())?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let page = "---\ntype: index\n---\n# Index\n\n[[decisions/child]]\n";
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[("decisions/child.md", &good_record()), ("index.md", page)]),
    )?;
    let next_index =
        "---\ntype: index\n---\n# Index\n\n[[decisions/child]]\n[[decisions/followup]]\n";
    let next = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", next_index),
            ("decisions/followup.md", &good_record()),
        ]),
    )?;
    let files = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert_eq!(next.status, 200, "{}", next.body);
    assert!(
        files.lines().any(|path| path == "decisions/merged.md"),
        "{files}"
    );
    assert!(
        files.lines().any(|path| path == "decisions/child.md"),
        "{files}"
    );
    Ok(())
}

#[test]
fn a_put_rebased_onto_a_main_that_took_its_link_out_is_refused() -> Result<()> {
    let tree = fixture_clone("orphan-rebase-unlinked")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    std::fs::create_dir_all(tree.join("projects"))?;
    std::fs::write(
        tree.join("projects/plan.md"),
        "---\ntype: index\n---\n# Plan\n\n[[decisions/planned]]\n",
    )?;
    git(&tree, &["add", "projects/plan.md"])?;
    commit(&tree, "plan links a future record")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    merge_during_the_push(&tree, "projects/plan.md", "---\ntype: index\n---\n# Plan\n")?;
    let incoming = git(&bare, &["rev-parse", "refs/heads/incoming"])?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/planned.md", &good_record(), "rebased"),
    )?;
    let head = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan"]);
    let finding = answer
        .field("findings")?
        .as_array()
        .and_then(|findings| findings.first())
        .context("orphan finding")?;
    assert_eq!(finding.get("path"), Some(&json!("decisions/planned.md")));
    assert_eq!(head, incoming);
    Ok(())
}

#[test]
fn a_linked_existing_orphan_cannot_be_unlinked_again() -> Result<()> {
    let tree = fixture_clone("orphan-link-then-drop")?;
    fetch_window(&tree)?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/stray.md"), good_record())?;
    git(&tree, &["add", "decisions/stray.md"])?;
    commit(&tree, "seed an unlinked record")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &[])?;
    let linked = "---\ntype: index\n---\n# Index\n\n[[decisions/stray]]\n";
    let initial = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("index.md", linked, "link"),
    )?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let unlinked = "---\ntype: index\n---\n# Index\n";
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("index.md", unlinked, "unlink"),
    )?;
    let after = git(&bare, &["rev-parse", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(initial.status, 200, "{}", initial.body);
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan"]);
    let finding = answer
        .field("findings")?
        .as_array()
        .and_then(|items| items.first())
        .context("orphan finding")?;
    assert_eq!(finding.get("path"), Some(&json!("decisions/stray.md")));
    assert_eq!(before, after);
    Ok(())
}

fn page(links: &str) -> String {
    format!("---\ntype: index\n---\n# Page\n\n{links}\n")
}

#[test]
fn an_unreadable_base_can_be_repaired_and_the_next_put_lands() -> Result<()> {
    let tree = fixture_clone("unreadable-base-repair")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let root = tree.parent().context("fixture root")?;
    let other = root.join("outside-repair");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside-repair",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(other.join("decisions/bad.md"), [0xff, 0xfe])?;
    git(&other, &["add", "decisions/bad.md"])?;
    commit(&other, "add unreadable record")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    let before = git(&bare, &["rev-parse", "main"])?;
    let refused = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("decisions/bad.md", &good_record()),
            ("decisions/unlinked-on-repair.md", &good_record()),
        ]),
    )?;
    let after_refusal = git(&bare, &["rev-parse", "main"])?;
    let restored = std::fs::read(tree.join("decisions/bad.md"))?;
    let unlinked_exists = tree.join("decisions/unlinked-on-repair.md").exists();
    let first = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/bad.md", &good_record(), "repair"),
    )?;
    let page = page("[[decisions/after-repair]]");
    let second = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", &page),
            ("decisions/after-repair.md", &good_record()),
        ]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(refused.status, 422, "{}", refused.body);
    assert_eq!(finding_kinds(&refused), vec!["orphan"]);
    assert_eq!(after_refusal, before);
    assert_eq!(restored, [0xff, 0xfe]);
    assert!(!unlinked_exists, "the refused new record remained on disk");
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(second.status, 200, "{}", second.body);
    Ok(())
}

#[test]
fn a_repair_rebased_onto_unreadable_main_lands_and_the_next_put_lands() -> Result<()> {
    let tree = fixture_clone("unreadable-rebase-repair")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let root = tree.parent().context("fixture root")?;
    let other = root.join("outside-repair");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside-repair",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(other.join("decisions/bad.md"), [0xff, 0xfe])?;
    git(&other, &["add", "decisions/bad.md"])?;
    commit(&other, "add unreadable record")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    merge_during_the_push(
        &tree,
        "notes/merged-on-repair.md",
        "---\ntype: index\n---\n# Merged\n",
    )?;
    let first = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/bad.md", &good_record(), "repair"),
    )?;
    let page = page("[[decisions/after-repair]]");
    let second = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("index.md", &page),
            ("decisions/after-repair.md", &good_record()),
        ]),
    )?;
    let files = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "{}", first.body);
    assert_eq!(second.status, 200, "{}", second.body);
    assert!(
        files
            .lines()
            .any(|path| path == "notes/merged-on-repair.md"),
        "{files}"
    );
    Ok(())
}

#[test]
fn a_refused_rebased_repair_keeps_the_unreadable_base_and_answers_422() -> Result<()> {
    let tree = fixture_clone("unreadable-rebase-refused")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let root = tree.parent().context("fixture root")?;
    let other = root.join("outside-repair");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside-repair",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::create_dir_all(other.join("projects"))?;
    std::fs::write(other.join("decisions/bad.md"), [0xff, 0xfe])?;
    std::fs::write(
        other.join("projects/plan.md"),
        page("[[decisions/planned]]"),
    )?;
    git(&other, &["add", "."])?;
    commit(&other, "seed an unreadable base")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    merge_during_the_push(&tree, "projects/plan.md", &page(""))?;
    let record = good_record();
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("decisions/bad.md", &record),
            ("decisions/planned.md", &record),
        ]),
    )?;
    let restored = std::fs::read(tree.join("decisions/bad.md"))?;
    let planned_exists = tree.join("decisions/planned.md").exists();
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    assert_eq!(finding_kinds(&answer), vec!["orphan"]);
    let findings = answer.field("findings")?.as_array().context("findings")?;
    assert!(
        findings
            .iter()
            .any(|finding| finding.get("path") == Some(&json!("decisions/planned.md"))),
        "{findings:?}"
    );
    assert_eq!(restored, [0xff, 0xfe]);
    assert!(!planned_exists, "the refused record remained on disk");
    Ok(())
}

#[test]
fn an_unreadable_base_is_logged_once_with_its_tree_path_hidden() -> Result<()> {
    let tree = fixture_clone("unreadable-base-log")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let root = tree.parent().context("fixture root")?;
    let log_path = root.join("server-stderr");
    let server = Server::start_with_stderr(
        &tree,
        &["--pull-interval", "3600"],
        std::fs::File::create(&log_path)?,
    )?;
    let other = root.join("outside-repair");
    git(
        root,
        &[
            "clone",
            "--quiet",
            bare.to_str().context("bare path")?,
            "outside-repair",
        ],
    )?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(other.join("decisions/bad.md"), [0xff, 0xfe])?;
    git(&other, &["add", "decisions/bad.md"])?;
    commit(&other, "add unreadable record")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/bad.md", &good_record(), "repair"),
    )?;
    drop(server);
    let log = std::fs::read_to_string(log_path)?;
    let tree_path = tree.to_string_lossy().into_owned();
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 200, "{}", answer.body);
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.starts_with("orphan base could not load: "))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines.first().context("missing base-load log")?;
    assert!(line.contains("<tree>/decisions/bad.md"), "{line}");
    assert!(
        line.contains("stream did not contain valid UTF-8"),
        "{line}"
    );
    assert!(!line.contains(&tree_path), "{line}");
    Ok(())
}

#[test]
fn an_old_folder_note_collision_without_added_paths_uses_the_unwritten_detail() -> Result<()> {
    let tree = fixture_clone("old-folder-collision")?;
    fetch_window(&tree)?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("folder_notes = [\"index.md\"]\n{config}"),
    )?;
    std::fs::create_dir_all(tree.join("x"))?;
    std::fs::create_dir_all(tree.join("projects"))?;
    std::fs::write(tree.join("x.md"), good_record())?;
    std::fs::write(tree.join("x/index.md"), page(""))?;
    std::fs::write(tree.join("projects/p.md"), page("[[x.md.md]]"))?;
    git(&tree, &["add", "."])?;
    commit(&tree, "seed a collision")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = Server::start(&tree, &[])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("projects/p.md", &page(""), "unlink"),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    let findings = answer.field("findings")?.as_array().context("findings")?;
    let detail = findings
        .iter()
        .find(|item| item.get("path") == Some(&json!("x.md")))
        .and_then(|item| item.get("detail"))
        .and_then(Value::as_str)
        .context("x.md finding")?;
    assert!(
        detail.contains("This write does not write x.md"),
        "{detail}"
    );
    Ok(())
}

#[test]
fn an_unreachable_name_is_not_confused_with_an_unrelated_ambiguous_target() -> Result<()> {
    let tree = fixture_clone("unrelated-ambiguity")?;
    fetch_window(&tree)?;
    let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("folder_notes = [\"index.md\"]\n{config}"),
    )?;
    git(&tree, &["add", "ctx.toml"])?;
    commit(&tree, "enable folder notes")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = Server::start(&tree, &[])?;
    let index = page("[[foo.md.md]]\n[[foo/index.md.md]]");
    let record = good_record();
    let folder = page("");
    let answer = server.post_as(
        "ada@example.com",
        BATCH,
        &batch(&[
            ("foo.md", &record),
            ("foo/index.md", &folder),
            (" foo.md", &record),
            ("index.md", &index),
        ]),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    let findings = answer.field("findings")?.as_array().context("findings")?;
    let detail = findings
        .iter()
        .find(|item| item.get("path") == Some(&json!(" foo.md")))
        .and_then(|item| item.get("detail"))
        .and_then(Value::as_str)
        .context("spaced record finding")?;
    assert!(
        detail.contains("Give  foo.md another file name"),
        "{detail}"
    );
    Ok(())
}

#[test]
fn a_link_to_another_record_does_not_make_the_orphan_reachable() -> Result<()> {
    let tree = fixture_clone("ordinary-link-wrong-record")?;
    fetch_window(&tree)?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/probe.md"), good_record())?;
    std::fs::write(tree.join("index.md"), page("[[decisions/probe]]"))?;
    git(&tree, &["add", "."])?;
    commit(&tree, "seed a named record")?;
    git(&tree, &["push", "--quiet", "origin", "main"])?;
    let server = Server::start(&tree, &[])?;
    let answer = server.post_as(
        "ada@example.com",
        PUT,
        &put_body("decisions/probe#1.md", &good_record(), "wrong-target"),
    )?;
    drop(server);
    remove_fixture(&tree)?;
    assert_eq!(answer.status, 422, "{}", answer.body);
    let finding = answer
        .field("findings")?
        .as_array()
        .and_then(|items| items.first())
        .context("orphan finding")?;
    let detail = finding
        .get("detail")
        .and_then(Value::as_str)
        .context("orphan detail")?;
    assert!(
        detail.contains("Give decisions/probe#1.md another file name"),
        "{detail}"
    );
    Ok(())
}
