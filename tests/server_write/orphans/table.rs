use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{good_record, put_body};
use crate::support::{commit, fetch_window, fixture_clone, git, remove_fixture, Server};

use super::{batch, page, BATCH, PUT};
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
