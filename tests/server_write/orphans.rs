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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Beside,
    Onto,
    NameCapture,
    FolderBeside,
    FolderAdded,
    Hash,
    Pipe,
    TrailingSpace,
    LeadingSpace,
}

struct Detail {
    path: &'static str,
    contains: &'static [&'static str],
    exact: Option<String>,
}

struct Rename {
    from: &'static str,
    to: &'static str,
    refusal: &'static str,
    also_linked: &'static [&'static str],
}

struct Case {
    name: &'static str,
    seed: Vec<(&'static str, String)>,
    edits: Vec<(&'static str, String)>,
    delete: Option<&'static str>,
    folder_notes: bool,
    details: Vec<Detail>,
    rename: Option<Rename>,
    linked_after_fallback: &'static [&'static str],
    ambiguity_after_fallback: Option<(&'static str, &'static str)>,
    focus: Option<Focus>,
}

fn page(links: &str) -> String {
    format!("---\ntype: index\n---\n# Page\n\n{links}\n")
}

fn linked_record(links: &str) -> String {
    format!("{}\n{links}\n", good_record())
}

fn detail(path: &'static str, contains: &'static [&'static str]) -> Detail {
    Detail {
        path,
        contains,
        exact: None,
    }
}

fn collision_detail(path: &'static str, matches: &str, added: &str) -> Detail {
    Detail {
        path,
        contains: &[],
        exact: Some(format!("no page links to {path} once this write is in, so `ctx sweep` would report it under ORPHANS. The ordinary link to it, `[[{path}]]`, is ambiguous because a folder note shares its stem: it matches {matches}. Give {added}, which this write adds, another file name, change every link to it in this call, and write the call again.")),
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "the case table lists distinct graph shapes"
)]
fn cases() -> Vec<Case> {
    let case = |name, seed, edits, delete| Case {
        name,
        seed,
        edits,
        delete,
        folder_notes: false,
        details: Vec::new(),
        rename: None,
        linked_after_fallback: &[],
        ambiguity_after_fallback: None,
        focus: None,
    };
    let setup = || {
        vec![
            ("projects/p.md", page("[[decisions/x]]")),
            ("decisions/x.md", good_record()),
        ]
    };
    vec![
        case(
            "lone",
            vec![],
            vec![("decisions/n.md", good_record())],
            None,
        ),
        case(
            "with-linker",
            vec![],
            vec![
                ("decisions/n.md", good_record()),
                ("index.md", page("[[decisions/n]]")),
            ],
            None,
        ),
        case(
            "pair",
            vec![],
            vec![
                (
                    "decisions/orphan-left.md",
                    linked_record("[[decisions/orphan-right]]"),
                ),
                (
                    "decisions/orphan-right.md",
                    linked_record("[[decisions/orphan-left]]"),
                ),
            ],
            None,
        ),
        case(
            "self-link",
            vec![],
            vec![("decisions/n.md", linked_record("[[decisions/n]]"))],
            None,
        ),
        case(
            "drop-link",
            setup(),
            vec![("projects/p.md", page(""))],
            None,
        ),
        Case {
            details: vec![detail(
                "decisions/x.md",
                &["This write does not write decisions/x.md", "Keep that link"],
            )],
            ..case(
                "rename-leaves-old",
                setup(),
                vec![
                    ("decisions/y.md", good_record()),
                    ("projects/p.md", page("[[decisions/y]]")),
                ],
                None,
            )
        },
        case(
            "nested-rules",
            vec![],
            vec![(
                "sub/rules.md",
                "---\ntype: rules\n---\n# Nested rules\n".to_owned(),
            )],
            None,
        ),
        case(
            "name-link",
            vec![("projects/p.md", page(""))],
            vec![
                ("decisions/Lonely-Name.md", good_record()),
                ("projects/p.md", page("[[lonely-name]]")),
            ],
            None,
        ),
        Case {
            details: vec![
                detail(
                    "decisions/target.md",
                    &[
                        "This write does not write decisions/target.md",
                        "choose another file name",
                        "[[decisions/target.md]]",
                    ],
                ),
                detail("notes/target.md", &["Write it in the same call"]),
            ],
            linked_after_fallback: &["decisions/target.md", "notes/target.md"],
            ambiguity_after_fallback: Some(("projects/q.md", "target")),
            focus: Some(Focus::NameCapture),
            ..case(
                "name-capture",
                vec![
                    ("projects/q.md", page("[[target]]")),
                    ("decisions/target.md", good_record()),
                ],
                vec![("notes/target.md", good_record())],
                None,
            )
        },
        Case {
            focus: Some(Focus::Beside),
            ..case(
                "beside-orphan",
                vec![("decisions/stray.md", good_record())],
                vec![
                    ("decisions/n.md", good_record()),
                    ("index.md", page("[[decisions/n]]")),
                ],
                None,
            )
        },
        Case {
            focus: Some(Focus::Onto),
            ..case(
                "onto-orphan",
                vec![("decisions/stray.md", good_record())],
                vec![("decisions/stray.md", linked_record("New text."))],
                None,
            )
        },
        case("delete-linker", setup(), vec![], Some("projects/p.md")),
        Case {
            folder_notes: true,
            details: vec![collision_detail("foo.md", "foo/index.md, foo.md", "foo.md")],
            rename: Some(Rename {
                from: "foo.md",
                to: "foo-record.md",
                refusal: "ambiguous because a folder note shares its stem",
                also_linked: &["index.md"],
            }),
            focus: Some(Focus::FolderBeside),
            ..case(
                "folder-note-beside",
                vec![
                    (
                        "rules.md",
                        "---\ntype: rules\n---\n# Rules\n\n[[index]]\n".to_owned(),
                    ),
                    ("index.md", page("[[foo/index.md]]")),
                    ("foo/index.md", page("")),
                ],
                vec![("foo.md", good_record())],
                None,
            )
        },
        Case {
            folder_notes: true,
            details: vec![
                collision_detail("index.md", "index/index.md, index.md", "index/index.md"),
                detail("index/index.md", &["Write it in the same call"]),
            ],
            rename: Some(Rename {
                from: "index/index.md",
                to: "index/overview.md",
                refusal: "ambiguous because a folder note shares its stem",
                also_linked: &["index.md"],
            }),
            focus: Some(Focus::FolderAdded),
            ..case(
                "folder-note-added",
                vec![(
                    "rules.md",
                    "---\ntype: rules\n---\n# Rules\n\n[[index]]\n".to_owned(),
                )],
                vec![("index/index.md", page(""))],
                None,
            )
        },
        Case {
            folder_notes: true,
            details: vec![
                collision_detail("x.md", "x/index.md, x.md", "x.md"),
                detail("x/index.md", &["This write does not write x/index.md"]),
            ],
            rename: Some(Rename {
                from: "x.md",
                to: "x-record.md",
                refusal: "ambiguous because a folder note shares its stem",
                also_linked: &[],
            }),
            ..case(
                "folder-note-existing",
                vec![("projects/q.md", page("[[x]]")), ("x/index.md", page(""))],
                vec![("x.md", good_record())],
                None,
            )
        },
        Case {
            folder_notes: true,
            details: vec![detail(
                "x.md",
                &[
                    "ambiguous because a folder note shares its stem",
                    "x.md",
                    "x/index.md",
                    "one of",
                ],
            )],
            rename: Some(Rename {
                from: "x.md",
                to: "x-record.md",
                refusal: "ambiguous because a folder note shares its stem",
                also_linked: &[],
            }),
            ..case(
                "folder-note-both-added",
                vec![],
                vec![("x.md", good_record()), ("x/index.md", page(""))],
                None,
            )
        },
        Case {
            details: vec![detail("decisions/probe#1.md", &["another file name"])],
            rename: Some(Rename {
                from: "decisions/probe#1.md",
                to: "decisions/renamed-probe.md",
                refusal: "another file name",
                also_linked: &[],
            }),
            focus: Some(Focus::Hash),
            ..case(
                "unreachable-hash",
                vec![],
                vec![("decisions/probe#1.md", good_record())],
                None,
            )
        },
        Case {
            details: vec![detail("decisions/probe|1.md", &["another file name"])],
            rename: Some(Rename {
                from: "decisions/probe|1.md",
                to: "decisions/renamed-probe.md",
                refusal: "another file name",
                also_linked: &[],
            }),
            focus: Some(Focus::Pipe),
            ..case(
                "unreachable-pipe",
                vec![],
                vec![("decisions/probe|1.md", good_record())],
                None,
            )
        },
        Case {
            details: vec![detail("decisions/probe-trail .md", &["another file name"])],
            rename: Some(Rename {
                from: "decisions/probe-trail .md",
                to: "decisions/renamed-probe.md",
                refusal: "another file name",
                also_linked: &[],
            }),
            focus: Some(Focus::TrailingSpace),
            ..case(
                "unreachable-trailing",
                vec![],
                vec![("decisions/probe-trail .md", good_record())],
                None,
            )
        },
        Case {
            details: vec![detail(" probe-lead.md", &["another file name"])],
            rename: Some(Rename {
                from: " probe-lead.md",
                to: "decisions/renamed-probe.md",
                refusal: "another file name",
                also_linked: &[],
            }),
            focus: Some(Focus::LeadingSpace),
            ..case(
                "unreachable-leading",
                vec![],
                vec![(" probe-lead.md", good_record())],
                None,
            )
        },
    ]
}

fn put_files(root: &std::path::Path, files: &[(&str, String)]) -> Result<()> {
    for (path, text) in files {
        let destination = root.join(path);
        std::fs::create_dir_all(destination.parent().context("file parent")?)?;
        std::fs::write(destination, text)?;
    }
    Ok(())
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for entry in std::fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_name() == ".git" {
            continue;
        }
        let destination = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &destination)?;
        } else if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), destination)?;
        }
    }
    Ok(())
}

fn cli_sweep(root: &std::path::Path) -> Result<Value> {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--json")
        .arg("--memory")
        .arg(root)
        .arg("sweep")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .output()?;
    serde_json::from_slice(&output.stdout).context("decoding sweep output")
}

fn orphan_paths(result: &Value) -> Result<Vec<String>> {
    result
        .pointer("/data/orphans")
        .and_then(Value::as_array)
        .context("sweep orphans")?
        .iter()
        .map(|path| {
            path.as_str()
                .map(str::to_owned)
                .context("orphan path string")
        })
        .collect()
}

fn run_table_case(case: &Case, fallback: bool) -> Result<()> {
    let tree = fixture_clone(&format!("orphan-table-{}", case.name))?;
    fetch_window(&tree)?;
    if case.folder_notes {
        let config = std::fs::read_to_string(tree.join("ctx.toml"))?;
        std::fs::write(
            tree.join("ctx.toml"),
            format!("folder_notes = [\"index.md\"]\n{config}"),
        )?;
    }
    if !case.seed.is_empty() || case.folder_notes {
        put_files(&tree, &case.seed)?;
        git(&tree, &["add", "."])?;
        commit(&tree, "seed a graph")?;
        git(&tree, &["push", "--quiet", "origin", "main"])?;
    }
    let root = tree.parent().context("fixture root")?;
    let copy = root.join("candidate");
    copy_tree(&tree, &copy)?;
    let before = orphan_paths(&cli_sweep(&copy)?)?;
    put_files(&copy, &case.edits)?;
    if let Some(path) = case.delete {
        std::fs::remove_file(copy.join(path))?;
    }
    let after = orphan_paths(&cli_sweep(&copy)?)?;
    let expected: Vec<_> = if case.delete.is_some() {
        Vec::new()
    } else {
        after
            .iter()
            .filter(|path| !before.contains(path))
            .cloned()
            .collect()
    };
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let request = |server: &Server| -> Result<_> {
        if let Some(path) = case.delete {
            server.post_as(
                "ada@example.com",
                "/v1/records/delete",
                &json!({"path":path, "session":"table"}),
            )
        } else if case.edits.len() == 1 {
            let (path, text) = case.edits.first().context("one edit")?;
            server.post_as("ada@example.com", PUT, &put_body(path, text, "table"))
        } else {
            let records: Vec<_> = case
                .edits
                .iter()
                .map(|(path, text)| (*path, text.as_str()))
                .collect();
            server.post_as("ada@example.com", BATCH, &batch(&records))
        }
    };
    let answer = request(&server)?;
    let findings = answer
        .body
        .get("findings")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut actual = Vec::new();
    for finding in &findings {
        assert_eq!(
            finding.get("kind"),
            Some(&json!("orphan")),
            "{}: {finding}",
            case.name
        );
        actual.push(
            finding
                .get("path")
                .and_then(Value::as_str)
                .context("finding path")?
                .to_owned(),
        );
    }
    assert_eq!(
        answer.status,
        if expected.is_empty() { 200 } else { 422 },
        "{}: {}",
        case.name,
        answer.body
    );
    assert_eq!(actual, expected, "{}", case.name);
    assert_case_details(case, &findings)?;
    if answer.status == 200 {
        let sweep_reply = server.command(&["--json", "sweep"])?;
        let value: Value = serde_json::from_str(sweep_reply.text("stdout")?)?;
        assert_eq!(orphan_paths(&value)?, after, "{}", case.name);
    } else if fallback {
        check_fallback(case, &server, &actual)?;
    }
    drop(server);
    remove_fixture(&tree)?;
    Ok(())
}

fn check_fallback(case: &Case, server: &Server, actual: &[String]) -> Result<()> {
    let shown = server.command(&["--json", "record", "show", "index.md"])?;
    let value: Value = serde_json::from_str(shown.text("stdout")?)?;
    let text = value
        .pointer("/data/text")
        .and_then(Value::as_str)
        .context("index text")?;
    let hash = value
        .pointer("/data/sha256")
        .and_then(Value::as_str)
        .context("index hash")?;
    let mut index = case
        .edits
        .iter()
        .find(|(path, _)| *path == "index.md")
        .map_or_else(|| text.to_owned(), |(_, value)| value.clone());
    for path in actual {
        index.push_str("\n- [[");
        index.push_str(path);
        index.push_str("]]\n");
    }
    let mut records: Vec<_> = case
        .edits
        .iter()
        .filter(|(path, _)| *path != "index.md")
        .map(|(path, text)| json!({"path":path,"content":text}))
        .collect();
    records.push(json!({"path":"index.md","content":index,"expect_sha256":hash}));
    let second = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({"records":records,"session":"fallback"}),
    )?;
    if let Some(rename) = &case.rename {
        check_rename_fallback(case, rename, server, &second, text, hash)?;
    } else {
        assert_eq!(second.status, 200, "{}: {}", case.name, second.body);
    }
    if !case.linked_after_fallback.is_empty() || case.ambiguity_after_fallback.is_some() {
        let swept = server.command(&["--json", "sweep"])?;
        let value: Value = serde_json::from_str(swept.text("stdout")?)?;
        let orphans = orphan_paths(&value)?;
        for path in case.linked_after_fallback {
            assert!(!orphans.iter().any(|orphan| orphan == path), "{value}");
        }
        if let Some((from, target)) = case.ambiguity_after_fallback {
            let ambiguous = value
                .pointer("/data/ambiguous")
                .and_then(Value::as_array)
                .context("ambiguous findings")?;
            assert!(
                ambiguous
                    .iter()
                    .any(|item| item.get("from") == Some(&json!(from))
                        && item.get("target") == Some(&json!(target))),
                "{value}"
            );
        }
    }
    Ok(())
}

fn check_rename_fallback(
    case: &Case,
    rename: &Rename,
    server: &Server,
    second: &crate::support::Reply,
    text: &str,
    hash: &str,
) -> Result<()> {
    assert_eq!(second.status, 422, "{}: {}", case.name, second.body);
    let fallback_findings = second
        .field("findings")?
        .as_array()
        .context("fallback findings")?;
    assert!(
        fallback_findings.iter().any(|finding| finding
            .get("detail")
            .and_then(Value::as_str)
            .is_some_and(|detail| detail.contains(rename.refusal))),
        "{}: {}",
        case.name,
        second.body
    );
    let (old, renamed) = (rename.from, rename.to);
    let mut renamed_records: Vec<_> = case
        .edits
        .iter()
        .map(|(path, value)| {
            let new_path = if *path == old { renamed } else { *path };
            json!({"path":new_path,"content":value})
        })
        .collect();
    let mut renamed_index = text.to_owned();
    for (path, _) in &case.edits {
        let path = if *path == old { renamed } else { *path };
        renamed_index.push_str("\n- [[");
        renamed_index.push_str(path);
        renamed_index.push_str("]]\n");
    }
    renamed_records.push(json!({"path":"index.md","content":renamed_index,"expect_sha256":hash}));
    let third = server.post_as(
        "ada@example.com",
        BATCH,
        &json!({"records":renamed_records,"session":"renamed"}),
    )?;
    assert_eq!(third.status, 200, "{}: {}", case.name, third.body);
    let swept = server.command(&["--json", "sweep"])?;
    let value: Value = serde_json::from_str(swept.text("stdout")?)?;
    let orphans = orphan_paths(&value)?;
    assert!(
        !orphans.iter().any(|path| path == renamed),
        "{}: {orphans:?}",
        case.name
    );
    for path in rename.also_linked {
        assert!(
            !orphans.iter().any(|orphan| orphan == path),
            "{}: {orphans:?}",
            case.name
        );
    }
    Ok(())
}

fn assert_case_details(case: &Case, findings: &[Value]) -> Result<()> {
    for expected in &case.details {
        let actual = findings
            .iter()
            .find(|finding| finding.get("path").and_then(Value::as_str) == Some(expected.path))
            .and_then(|finding| finding.get("detail"))
            .and_then(Value::as_str)
            .with_context(|| format!("{}: no finding for {}", case.name, expected.path))?;
        for fragment in expected.contains {
            assert!(actual.contains(fragment), "{}: {actual}", case.name);
        }
        if let Some(exact) = &expected.exact {
            assert_eq!(actual, exact, "{}", case.name);
        }
    }
    Ok(())
}

#[test]
fn the_index_fallback_lands_for_every_refused_table_case() -> Result<()> {
    for case in cases() {
        run_table_case(&case, true)?;
    }
    Ok(())
}

fn one_case(focus: Focus, fallback: bool) -> Result<()> {
    let case = cases()
        .into_iter()
        .find(|case| case.focus == Some(focus))
        .context("missing focused table case")?;
    run_table_case(&case, fallback)
}

#[test]
fn table_beside_orphan() -> Result<()> {
    one_case(Focus::Beside, false)
}

#[test]
fn table_onto_orphan() -> Result<()> {
    one_case(Focus::Onto, false)
}

#[test]
fn table_name_capture_fallback() -> Result<()> {
    one_case(Focus::NameCapture, true)
}

#[test]
fn table_folder_note_beside() -> Result<()> {
    one_case(Focus::FolderBeside, false)
}

#[test]
fn table_folder_note_added() -> Result<()> {
    one_case(Focus::FolderAdded, false)
}

#[test]
fn unreachable_name_hash_requires_rename() -> Result<()> {
    one_case(Focus::Hash, true)
}

#[test]
fn unreachable_name_pipe_requires_rename() -> Result<()> {
    one_case(Focus::Pipe, true)
}

#[test]
fn unreachable_name_trailing_space_requires_rename() -> Result<()> {
    one_case(Focus::TrailingSpace, true)
}

#[test]
fn unreachable_name_leading_space_requires_rename() -> Result<()> {
    one_case(Focus::LeadingSpace, true)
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
