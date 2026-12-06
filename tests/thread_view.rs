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
            "stored_messages": 2, "records": ["decisions/example.md"], "streams": ["C0EXAMPLE01"]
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
