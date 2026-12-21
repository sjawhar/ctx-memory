use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

static NEXT: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    root: PathBuf,
    tree: PathBuf,
    state: PathBuf,
    windows: Vec<String>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(tree: &Path, state: &Path, args: &[&str]) -> Result<Value> {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .args([
            "--json",
            "--memory",
            tree.to_str().context("UTF-8 tree path")?,
        ])
        .args(args)
        .env("CTX_STATE_DIR", state)
        .env_remove("CTX_DATA_DIR")
        .env("ECHO_THREAD_STATE", "1")
        .env(
            "PATH",
            format!("{}:{}", fixtures.display(), std::env::var("PATH")?),
        )
        .output()?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output: Value = serde_json::from_slice(&output.stdout)?;
    output.get("data").cloned().context("command data")
}

fn fixture(count: usize, page: usize, two_windows: bool) -> Result<Fixture> {
    let root = std::env::temp_dir().join(format!(
        "ctx-thread-view-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    fs::create_dir(&root)?;
    let tree = root.join("tree");
    fs::create_dir_all(tree.join("decisions"))?;
    let streams: Vec<_> = (1..=count).map(|n| format!("C0EXAMPLE{n:02}")).collect();
    fs::write(tree.join("ctx.toml"), format!("version = 1\nid = \"example\"\n[ingest]\npage_messages = {page}\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = {}\n", serde_json::to_string(&streams)?))?;
    fs::write(tree.join("decisions/example.md"), "---\ntype: decision\nstatus: open\nsource: echo:C0EXAMPLE01/record\ntier: 3\n---\nA decision.\n")?;
    let state = root.join("state");
    let mut fixture = Fixture {
        root,
        tree,
        state,
        windows: Vec::new(),
    };
    for end in if two_windows {
        vec!["2026-10-25T18:00:00Z", "2026-10-25T19:00:00Z"]
    } else {
        vec!["2026-10-25T18:00:00Z"]
    } {
        let data = run(
            &fixture.tree,
            &fixture.state,
            &["fetch", "--window-end", end],
        )?;
        fixture.windows.push(
            data.get("window")
                .and_then(Value::as_str)
                .context("completed window")?
                .to_owned(),
        );
    }
    Ok(fixture)
}

fn threads(value: &Value) -> Result<&Vec<Value>> {
    value
        .get("threads")
        .and_then(Value::as_array)
        .context("thread view")
}

#[test]
fn pending_threads_lists_each_thread_once_with_its_new_pointers_and_citing_records() -> Result<()> {
    let f = fixture(2, 500, true)?;
    let data = run(&f.tree, &f.state, &["pending", "--threads"])?;
    let threads = threads(&data)?;
    assert_eq!(threads.len(), 2, "{data}");
    let deliveries = threads
        .first()
        .context("first thread")?
        .get("delivered")
        .and_then(Value::as_array)
        .context("delivered versions")?;
    assert_ne!(deliveries.as_slice(), &[] as &[Value]);
    for delivery in deliveries {
        assert!(delivery
            .get("version")
            .and_then(Value::as_str)
            .is_some_and(|v| v.len() == 64));
        assert!(delivery
            .get("window")
            .and_then(Value::as_str)
            .is_some_and(|w| f.windows.iter().any(|v| v == w)));
    }
    assert_eq!(
        threads.first().and_then(Value::as_object).map(|thread| {
            let mut thread = thread.clone();
            thread.remove("delivered");
            Value::Object(thread)
        }),
        Some(json!({
            "thread_key": "echo:C0EXAMPLE01/record",
            "new_pointers": ["echo:C0EXAMPLE01/record", "echo:C0EXAMPLE01/reply"],
            "windows": f.windows,
            "records": ["decisions/example.md"],
            "stored_messages": 2,
            "streams": ["C0EXAMPLE01"]
        }))
    );
    assert_eq!(
        threads.get(1).and_then(|t| t.get("thread_key")),
        Some(&json!("echo:C0EXAMPLE02/record"))
    );
    assert_eq!(
        threads.get(1).and_then(|t| t.get("records")),
        Some(&json!([]))
    );
    Ok(())
}

#[test]
fn pending_without_the_flag_answers_no_threads() -> Result<()> {
    let f = fixture(2, 500, true)?;
    assert!(run(&f.tree, &f.state, &["pending"])?
        .get("threads")
        .is_none());
    Ok(())
}

#[test]
fn pending_threads_lists_only_the_page_the_answer_lists() -> Result<()> {
    let f = fixture(7, 3, false)?;
    let data = run(&f.tree, &f.state, &["pending", "--threads"])?;
    let listed: Vec<_> = data
        .pointer("/delta/new_messages")
        .and_then(Value::as_array)
        .context("listed messages")?
        .iter()
        .filter_map(|m| m.get("pointer").and_then(Value::as_str))
        .collect();
    let grouped: Vec<_> = threads(&data)?
        .iter()
        .flat_map(|t| {
            t.get("new_pointers")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
        })
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(listed.len(), 3);
    assert_eq!(grouped, listed);
    Ok(())
}

#[test]
fn delta_threads_lists_one_windows_threads() -> Result<()> {
    let f = fixture(2, 500, true)?;
    let w = f.windows.get(1).context("second window")?;
    let data = run(&f.tree, &f.state, &["delta", "--window", w, "--threads"])?;
    assert_eq!(data.get("window"), Some(&json!(w)));
    assert_eq!(
        data.get("new_messages")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    assert_eq!(threads(&data)?.len(), 2);
    assert_eq!(
        data.pointer("/threads/0/new_pointers"),
        Some(&json!(["echo:C0EXAMPLE01/reply"]))
    );
    assert_eq!(data.pointer("/threads/0/windows"), Some(&json!([w])));
    Ok(())
}

#[test]
fn thread_answers_the_key_count_and_citing_records_of_any_pointer_or_record() -> Result<()> {
    let f = fixture(2, 500, true)?;
    let data = run(
        &f.tree,
        &f.state,
        &[
            "thread",
            "echo:C0EXAMPLE01/reply",
            "--record",
            "decisions/example.md",
        ],
    )?;
    assert_eq!(
        data.pointer("/threads/0"),
        Some(&json!({
            "input": "echo:C0EXAMPLE01/reply", "thread_key": "echo:C0EXAMPLE01/record",
            "stored_messages": 2, "dropped_messages": 0, "records": ["decisions/example.md"],
            "streams": ["C0EXAMPLE01"], "titled": [],
        }))
    );
    assert_eq!(
        data.pointer("/threads/1/input"),
        Some(&json!("decisions/example.md"))
    );
    assert_eq!(
        data.pointer("/threads/1/thread_key"),
        Some(&json!("echo:C0EXAMPLE01/record"))
    );
    Ok(())
}

#[test]
fn open_threads_names_the_thread_keys_each_open_record_cites() -> Result<()> {
    let f = fixture(2, 500, true)?;
    let data = run(&f.tree, &f.state, &["open", "--threads"])?;
    assert_eq!(
        data.pointer("/items/0/threads"),
        Some(&json!(["echo:C0EXAMPLE01/record"]))
    );
    assert!(run(&f.tree, &f.state, &["open"])?
        .pointer("/items/0/threads")
        .is_none());
    Ok(())
}

#[test]
fn thread_records_include_closed_records_and_unstored_github_citations() -> Result<()> {
    let f = fixture(1, 500, true)?;
    fs::write(
        f.tree.join("decisions/closed.md"),
        "---\ntype: decision\nstatus: closed\nsource: echo:C0EXAMPLE01/reply\n---\nClosed.\n",
    )?;
    let data = run(&f.tree, &f.state, &["thread", "echo:C0EXAMPLE01/record"])?;
    assert_eq!(
        data.pointer("/threads/0/records"),
        Some(&json!(["decisions/closed.md", "decisions/example.md"]))
    );
    fs::write(
        f.tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
    )?;
    fs::write(
        f.tree.join("decisions/closed.md"),
        "---\ntype: decision\nstatus: closed\n---\nSee github:example-org/widgets#42/review/2.\n",
    )?;
    let data = run(
        &f.tree,
        &f.state,
        &["thread", "--record", "decisions/closed.md"],
    )?;
    assert_eq!(
        data.pointer("/threads/0/thread_key"),
        Some(&json!("github:example-org/widgets#42"))
    );
    Ok(())
}

const SCHEME_WINDOW: &str = "20261025T180000Z-0000";
const SCHEME_STREAM: &str = "github:example-org/tasks";

fn scheme_pointer(pointer: &str, scheme: &str) -> String {
    pointer.replacen("github:", &format!("{scheme}:"), 1)
}

fn scheme_record(
    scheme: &str,
    pointer: &str,
    stream: &str,
    label: &str,
    thread: Option<&str>,
) -> Value {
    json!({
        "source": if pointer.starts_with("mirror:") { "mirror" } else { "github" },
        "record": {
            "pointer": scheme_pointer(pointer, scheme), "stream": stream,
            "ts": "2026-10-25T17:00:00Z", "label": label, "author": "ada",
            "text": "an invented message", "raw": {"author_type": "User"},
            "thread": thread.map(|thread| scheme_pointer(thread, scheme)),
        },
    })
}

fn scheme_records(scheme: &str) -> Vec<Value> {
    let mut records: Vec<_> = [
        ("#58", "pull_request"),
        ("#58/comment/1", "comment"),
        ("#58/review/2", "APPROVED"),
        ("#58/review-comment/3", "review-comment"),
        ("#58/review-request/1792951800", "review-request"),
        ("#58/assigned/1792951800", "assigned"),
        ("#59", "issue"),
        ("#60/comment/1", "comment"),
        ("#60/comment/2", "comment"),
        ("@d56570d", "commit"),
    ]
    .into_iter()
    .map(|(suffix, label)| {
        scheme_record(
            scheme,
            &format!("github:example-org/tasks{suffix}"),
            SCHEME_STREAM,
            label,
            None,
        )
    })
    .collect();
    for (pointer, stream, thread) in [
        (
            "mirror:example-org/tasks#58/comment/1",
            "mirror:example-org/tasks",
            None,
        ),
        (
            "github:example-org/other#58/comment/99",
            SCHEME_STREAM,
            None,
        ),
        (
            "github:example-org/tasks#61/comment/1",
            SCHEME_STREAM,
            Some("github:example-org/tasks#62"),
        ),
    ] {
        records.push(scheme_record(scheme, pointer, stream, "comment", thread));
    }
    records
}

fn scheme_fixture(scheme: &str) -> Result<Fixture> {
    let root = std::env::temp_dir().join(format!(
        "ctx-thread-scheme-{scheme}-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let tree = root.join("tree");
    fs::create_dir_all(tree.join("decisions"))?;
    fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = 'example'\n[ingest]\npage_messages = 500\n\
             [[sources]]\nid = 'github'\nkind = 'github'\nscheme = '{scheme}'\n\
             [[sources]]\nid = 'mirror'\nkind = 'echo'\nscheme = 'mirror'\n"
        ),
    )?;
    for (name, status, citation) in [
        ("item", "open", "github:example-org/tasks#58/comment/1"),
        ("closed", "closed", "github:example-org/tasks#58/review/999"),
        ("comments", "open", "github:example-org/tasks#60/review/999"),
    ] {
        fs::write(
            tree.join(format!("decisions/{name}.md")),
            format!(
                "---\ntype: decision\nstatus: {status}\n---\nSee {}.\n",
                scheme_pointer(citation, scheme)
            ),
        )?;
    }
    let window = root.join("data/windows").join(SCHEME_WINDOW);
    fs::create_dir_all(&window)?;
    fs::write(
        window.join("manifest.json"),
        json!({
            "version": 1, "window": SCHEME_WINDOW,
            "generated_at": "2026-10-25T18:00:00Z", "window_end": "2026-10-25T18:00:00Z",
            "sources": {}, "warnings": [], "exit_status": "ok",
        })
        .to_string(),
    )?;
    let lines: Vec<_> = scheme_records(scheme)
        .iter()
        .map(Value::to_string)
        .collect();
    fs::write(
        window.join("records.jsonl"),
        format!("{}\n", lines.join("\n")),
    )?;
    fs::write(window.join("rendered.md"), "# window\n")?;
    let fixture = Fixture {
        state: root.join("state"),
        root,
        tree,
        windows: vec![SCHEME_WINDOW.to_owned()],
    };
    // A window the fetch did not publish has no delta, which `ctx pending` reads.
    scheme_run(&fixture, &["delta", "--window", SCHEME_WINDOW, "--write"])?;
    Ok(fixture)
}

fn scheme_run(f: &Fixture, args: &[&str]) -> Result<Value> {
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .env_clear()
        .current_dir(&f.root)
        .arg("--json")
        .arg("--memory")
        .arg(&f.tree)
        .args(args)
        .env("PATH", "/nonexistent")
        .env("TMPDIR", std::env::temp_dir())
        .env("CTX_STATE_DIR", &f.state)
        .env("CTX_DATA_DIR", f.root.join("data"))
        .env("XDG_CONFIG_HOME", f.root.join("config"))
        .output()?;
    assert!(
        output.status.success(),
        "thread groups differ: command {args:?}: {output:?}"
    );
    let output: Value = serde_json::from_slice(&output.stdout)?;
    output.get("data").cloned().context("thread command data")
}

fn scheme_groups(scheme: &str) -> BTreeMap<String, Vec<String>> {
    // Literal `github` grouping follows the pointer's repository, while a configured scheme
    // requires matching stream metadata, so a record of the stream whose pointer names another
    // repository joins no thread of the stream's items. Under `github` its key is the item its
    // pointer names; under a configured scheme the stream does not vouch for that item, so it
    // is the pointer.
    let mismatched = if scheme == "github" {
        "github:example-org/other#58"
    } else {
        "github:example-org/other#58/comment/99"
    };
    [
        (
            "github:example-org/tasks#58",
            vec![
                "github:example-org/tasks#58",
                "github:example-org/tasks#58/comment/1",
                "github:example-org/tasks#58/review/2",
                "github:example-org/tasks#58/review-comment/3",
                "github:example-org/tasks#58/review-request/1792951800",
                "github:example-org/tasks#58/assigned/1792951800",
            ],
        ),
        (
            "github:example-org/tasks#59",
            vec!["github:example-org/tasks#59"],
        ),
        (
            "github:example-org/tasks#60",
            vec![
                "github:example-org/tasks#60/comment/1",
                "github:example-org/tasks#60/comment/2",
            ],
        ),
        (
            "github:example-org/tasks@d56570d",
            vec!["github:example-org/tasks@d56570d"],
        ),
        (
            "mirror:example-org/tasks#58/comment/1",
            vec!["mirror:example-org/tasks#58/comment/1"],
        ),
        (mismatched, vec!["github:example-org/other#58/comment/99"]),
        (
            "github:example-org/tasks#62",
            vec!["github:example-org/tasks#61/comment/1"],
        ),
    ]
    .into_iter()
    .map(|(key, pointers)| {
        let mut pointers: Vec<_> = pointers
            .into_iter()
            .map(|pointer| scheme_pointer(pointer, scheme))
            .collect();
        pointers.sort();
        (scheme_pointer(key, scheme), pointers)
    })
    .collect()
}

fn scheme_citations(key: &str, scheme: &str) -> Vec<&'static str> {
    if key == scheme_pointer("github:example-org/tasks#58", scheme) {
        vec!["decisions/closed.md", "decisions/item.md"]
    } else if key == scheme_pointer("github:example-org/tasks#60", scheme) {
        vec!["decisions/comments.md"]
    } else {
        Vec::new()
    }
}

fn scheme_stream(key: &str) -> &'static str {
    if key.starts_with("mirror:") {
        "mirror:example-org/tasks"
    } else {
        SCHEME_STREAM
    }
}

fn scheme_persisted(f: &Fixture, scheme: &str) -> Result<Value> {
    let data = ctx_memory::config::DataDir::new(f.root.join("data"));
    let state = ctx_memory::config::StateDir::new(f.state.join("example"));
    let store =
        ctx_memory::store::Store::load(&data, &state, &ctx_memory::store::Keep::everything())?;
    let mut members = BTreeMap::new();
    let mut keys = BTreeMap::new();
    for (key, pointers) in scheme_groups(scheme) {
        let mut stored: Vec<_> = store
            .thread_records(&key)?
            .into_iter()
            .map(|record| record.pointer)
            .collect();
        stored.sort();
        members.insert(key, stored);
        for pointer in pointers {
            let (_, record) = store
                .get_sourced(&pointer)?
                .context("stored fixture record")?;
            keys.insert(
                pointer.clone(),
                json!({"key": store.thread_key_of(&pointer)?, "thread": record.thread}),
            );
        }
    }
    let unstored = scheme_pointer("github:example-org/tasks#58/review/999", scheme);
    let comments = scheme_pointer("github:example-org/tasks#60", scheme);
    Ok(json!({
        "members": members, "keys": keys,
        "public_unstored": ctx_memory::thread::key_in(&store, &unstored, None)?,
        "comments_root_present": store.get_sourced(&comments)?.is_some(),
    }))
}

fn scheme_expected_persisted(scheme: &str) -> Value {
    let groups = scheme_groups(scheme);
    let mut keys = BTreeMap::new();
    for (key, pointers) in &groups {
        for pointer in pointers {
            let explicit = pointer.ends_with("#61/comment/1").then_some(key);
            keys.insert(pointer, json!({"key": key, "thread": explicit}));
        }
    }
    let public_unstored = if scheme == "github" {
        "github:example-org/tasks#58".to_owned()
    } else {
        format!("{scheme}:example-org/tasks#58/review/999")
    };
    json!({
        "members": groups, "keys": keys, "public_unstored": public_unstored,
        "comments_root_present": false,
    })
}

fn sorted_strings(value: Option<&Value>) -> Result<Vec<String>> {
    let mut strings = value
        .and_then(Value::as_array)
        .context("a pointer list")?
        .iter()
        .map(|value| value.as_str().map(str::to_owned).context("a pointer"))
        .collect::<Result<Vec<_>>>()?;
    strings.sort();
    Ok(strings)
}

fn scheme_view(value: &Value) -> Result<BTreeMap<String, Value>> {
    threads(value)?
        .iter()
        .map(|thread| {
            let key = thread
                .get("thread_key")
                .and_then(Value::as_str)
                .context("a thread key")?;
            let delivered = thread
                .get("delivered")
                .and_then(Value::as_array)
                .context("thread deliveries")?;
            let mut pointers = delivered
                .iter()
                .map(|delivery| {
                    delivery
                        .get("pointer")
                        .and_then(Value::as_str)
                        .context("delivered pointer")
                })
                .collect::<Result<Vec<_>>>()?;
            pointers.sort_unstable();
            Ok((
                key.to_owned(),
                json!({
                    "new_pointers": sorted_strings(thread.get("new_pointers"))?,
                    "stored_messages": thread.get("stored_messages"),
                    "streams": thread.get("streams"), "records": thread.get("records"),
                    "windows": thread.get("windows"), "delivered_pointers": pointers,
                    "versions_valid": delivered.iter().all(|delivery| {
                        delivery.get("window") == Some(&json!(SCHEME_WINDOW))
                            && delivery.get("version").and_then(Value::as_str)
                                .is_some_and(|version| version.len() == 64)
                    }),
                }),
            ))
        })
        .collect()
}

fn scheme_expected_view(scheme: &str) -> BTreeMap<String, Value> {
    scheme_groups(scheme)
        .into_iter()
        .map(|(key, pointers)| {
            let view = json!({
                "new_pointers": pointers, "stored_messages": pointers.len(),
                "streams": [scheme_stream(&key)], "records": scheme_citations(&key, scheme),
                "windows": [SCHEME_WINDOW], "delivered_pointers": pointers,
                "versions_valid": true,
            });
            (key, view)
        })
        .collect()
}

fn scheme_inspection(scheme: &str) -> Value {
    let root = scheme_pointer("github:example-org/tasks#58", scheme);
    let comments = scheme_pointer("github:example-org/tasks#60", scheme);
    json!([
        {
            "input": format!("{root}/review/999"), "thread_key": root,
            "stored_messages": 6, "dropped_messages": 0, "streams": [SCHEME_STREAM],
            "records": ["decisions/closed.md", "decisions/item.md"], "titled": [],
        },
        {
            "input": comments, "thread_key": comments,
            "stored_messages": 2, "dropped_messages": 0, "streams": [SCHEME_STREAM],
            "records": ["decisions/comments.md"], "titled": [],
        },
        {
            "input": "decisions/closed.md", "thread_key": root,
            "stored_messages": 6, "dropped_messages": 0, "streams": [SCHEME_STREAM],
            "records": ["decisions/closed.md", "decisions/item.md"], "titled": [],
        },
    ])
}

fn scheme_open(value: &Value) -> Result<BTreeMap<String, Value>> {
    value
        .get("items")
        .and_then(Value::as_array)
        .context("open items")?
        .iter()
        .map(|item| {
            Ok((
                item.get("path")
                    .and_then(Value::as_str)
                    .context("open record path")?
                    .to_owned(),
                item.get("threads")
                    .cloned()
                    .context("open record threads")?,
            ))
        })
        .collect()
}

#[test]
fn configured_github_scheme_groups_item_records_and_unstored_citations() -> Result<()> {
    let unknown = "gh-alt:example-org/tasks#58/review/999";
    assert_eq!(
        ctx_memory::thread::key(unknown, None),
        unknown,
        "thread groups differ: public context-free key"
    );
    for scheme in ["github", "gh-alt"] {
        let f = scheme_fixture(scheme)?;
        let unstored = scheme_pointer("github:example-org/tasks#58/review/999", scheme);
        let root = scheme_pointer("github:example-org/tasks#60", scheme);
        let inspect = scheme_run(
            &f,
            &[
                "thread",
                &unstored,
                &root,
                "--record",
                "decisions/closed.md",
            ],
        )?;
        let pending = scheme_run(&f, &["pending", "--threads"])?;
        let delta = scheme_run(&f, &["delta", "--window", SCHEME_WINDOW, "--threads"])?;
        let open = scheme_run(&f, &["open", "--threads"])?;
        let actual = json!({
            "persisted": scheme_persisted(&f, scheme)?,
            "inspect": inspect.get("threads"),
            "pending": scheme_view(&pending)?, "delta": scheme_view(&delta)?,
            "open": scheme_open(&open)?,
        });
        let expected = json!({
            "persisted": scheme_expected_persisted(scheme),
            "inspect": scheme_inspection(scheme),
            "pending": scheme_expected_view(scheme), "delta": scheme_expected_view(scheme),
            "open": {
                "decisions/item.md": [scheme_pointer("github:example-org/tasks#58", scheme)],
                "decisions/comments.md": [scheme_pointer("github:example-org/tasks#60", scheme)],
            },
        });
        assert_eq!(actual, expected, "thread groups differ: {scheme}");
    }
    Ok(())
}
