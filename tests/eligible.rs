//! `ctx eligible` and the eligibility rule's reading of stored windows: the rows it reports are
//! what `ctx pending` lists, under the tree's own configuration.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context as _, Result};
use serde_json::Value;

static NEXT_TEST_DIR: AtomicUsize = AtomicUsize::new(0);

fn scratch() -> Result<PathBuf> {
    let suffix = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
    let root = std::env::temp_dir().join(format!(
        "ctx-memory-eligible-test-{}-{suffix}",
        std::process::id()
    ));
    std::fs::create_dir(&root).with_context(|| format!("creating {}", root.display()))?;
    Ok(root)
}

fn remove_scratch(path: &Path) -> Result<()> {
    std::fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

fn binary() -> std::process::Command {
    std::process::Command::new(env!("CARGO_BIN_EXE_ctx"))
}

/// The window `ctx eligible` tests read, and two later ones.
const ELIGIBLE_WINDOWS: [&str; 3] = [
    "20261025T120000Z-0000",
    "20261025T130000Z-0000",
    "20261025T140000Z-0000",
];

/// One message of a window: pointer, label, author, GitHub's kind of the author, and minute.
type Listed<'a> = (&'a str, &'a str, &'a str, &'a str, u32);

/// A person's comment, an agent's comment, and a commit.
const RULED_MESSAGES: [Listed<'static>; 3] = [
    (
        "github:example-org/tasks#7/comment/11",
        "comment",
        "ada",
        "User",
        1,
    ),
    (
        "github:example-org/tasks#7/comment/12",
        "comment",
        "example-reviewer[bot]",
        "Bot",
        2,
    ),
    (
        "github:example-org/tasks@d56570d",
        "commit",
        "ada",
        "User",
        3,
    ),
];

/// A tree whose GitHub source names `example-person`, with `ingest` as its `[ingest]` table.
fn eligible_tree(root: &Path, ingest: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[ingest]\n{ingest}\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n"),
    )?;
    Ok(tree)
}

/// Writes completed window `id` under `root/data`, whose records and delta list `messages`,
/// as a fetch before the eligibility rule wrote them.
fn eligible_window(root: &Path, id: &str, messages: &[Listed<'_>]) -> Result<()> {
    let dir = root.join("data/windows").join(id);
    std::fs::create_dir_all(&dir)?;
    let end = "2026-10-25T12:00:00Z";
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::json!({"version": 1, "window": id, "generated_at": end, "window_end": end,
            "sources": {}, "warnings": [], "exit_status": "ok"})
        .to_string(),
    )?;
    let mut records = Vec::new();
    let mut new_messages = Vec::new();
    for (pointer, label, author, kind, minute) in messages {
        let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
        let ts = format!("2026-10-25T11:{minute:02}:00Z");
        records.push(
            serde_json::json!({"source": "github", "record": {"pointer": pointer,
                "stream": stream, "ts": ts, "label": label, "author": author,
                "text": "a message", "raw": {"author_type": kind}}})
            .to_string(),
        );
        new_messages.push(
            serde_json::json!({"pointer": pointer, "label": label, "ts": ts,
            "author": author, "is_reply": false, "thread": null, "excerpt": "a message",
            "matches": []}),
        );
    }
    std::fs::write(dir.join("records.jsonl"), records.join("\n") + "\n")?;
    std::fs::write(dir.join("rendered.md"), "# window\n")?;
    std::fs::write(
        dir.join("delta.json"),
        serde_json::json!({"version": 1, "window": id, "window_end": end, "generated_at": end,
            "previous_window": null, "new_messages": new_messages, "unreviewed": [],
            "closed_since_previous": [], "opened_since_previous": []})
        .to_string(),
    )?;
    Ok(())
}

/// Runs `ctx --json` on `tree` with `root`'s state and data directories and `exclude` as
/// `CTX_EXCLUDE`, and returns its `data`.
fn eligible_ctx(tree: &Path, root: &Path, arguments: &[&str], exclude: &str) -> Result<Value> {
    let output = binary()
        .arg("--json")
        .arg("--memory")
        .arg(tree)
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_EXCLUDE", exclude)
        .env("CTX_SESSION", "test-session")
        .env_remove("CTX_SERVER")
        .output()
        .context("running ctx")?;
    anyhow::ensure!(
        output.status.success(),
        "ctx {arguments:?}: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let envelope: Value = serde_json::from_slice(&output.stdout)?;
    envelope.get("data").cloned().context("a data envelope")
}

/// Each `(field, field)` of the objects in the array at `path` of `value`.
fn pairs(value: &Value, path: &str, first: &str, second: &str) -> Vec<(String, String)> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .map(|item| {
                    let text = |field: &str| {
                        item.get(field)
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned()
                    };
                    (text(first), text(second))
                })
                .collect()
        })
}

/// Each answer `ctx pending` gives while it lists window `id` a page at a time, oldest page
/// first, each page recorded with `ctx marker page` as a cycle records it before the next is
/// listed.
fn pending_pages(tree: &Path, root: &Path, id: &str, exclude: &str) -> Result<Vec<Value>> {
    let mut pages = Vec::new();
    for _ in 0..10 {
        let answer = eligible_ctx(tree, root, &["pending"], exclude)?;
        let last = answer
            .pointer("/windows/0/page/last")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let ends_at = answer
            .pointer("/windows/0/page/ends_at")
            .and_then(Value::as_str)
            .filter(|_| !last)
            .map(str::to_owned);
        pages.push(answer);
        let Some(ends_at) = ends_at else {
            break;
        };
        eligible_ctx(tree, root, &["marker", "page", id, &ends_at], exclude)?;
    }
    Ok(pages)
}

/// The `(ts, pointer)` pairs of each page `ctx pending` lists of window `id`, as
/// [`pending_pages`] reads them.
fn pages_of(
    tree: &Path,
    root: &Path,
    id: &str,
    exclude: &str,
) -> Result<Vec<Vec<(String, String)>>> {
    Ok(pending_pages(tree, root, id, exclude)?
        .iter()
        .map(|answer| pairs(answer, "/delta/new_messages", "ts", "pointer"))
        .collect())
}

/// The strings of the array at `path` of `value`.
fn strings(value: &Value, path: &str) -> Vec<String> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}

/// The `pointer` of each object in the array at `path` of `value`.
fn pointers(value: &Value, path: &str) -> Vec<String> {
    value
        .pointer(path)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|item| item.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// A person's comment, an agent's comment, a person's comment on a stream [`MIXED_EXCLUDE`]
/// names, a commit, and a later comment of the person.
const MIXED_MESSAGES: [Listed<'static>; 5] = [
    RULED_MESSAGES[0],
    RULED_MESSAGES[1],
    (
        "github:example-org/private#1/comment/21",
        "comment",
        "ada",
        "User",
        4,
    ),
    RULED_MESSAGES[2],
    (
        "github:example-org/tasks#7/comment/15",
        "comment",
        "ada",
        "User",
        5,
    ),
];

/// The `CTX_EXCLUDE` the tests of [`MIXED_MESSAGES`] set.
const MIXED_EXCLUDE: &str = "github:example-org/private#*";

/// The kept rows are exactly what `ctx pending` lists for the window, in its order, with the
/// same exclusion; a message `CTX_EXCLUDE` names is a row dropped as `excluded`. With pages of
/// one message, the pages `ctx pending` lists one by one, as `ctx marker page` records each,
/// list the kept rows, and the first page's boundary cuts the rows as it cuts pending's.
#[test]
fn eligible_kept_rows_are_what_pending_lists() -> Result<()> {
    let exclude = MIXED_EXCLUDE;
    let messages = MIXED_MESSAGES;
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, id, &messages)?;
    let kept = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--window", id, "--only", "kept"],
        exclude,
    );
    let every = eligible_ctx(&tree, &root, &["eligible", "--window", id], exclude);
    let pending = eligible_ctx(&tree, &root, &["pending"], exclude);
    remove_scratch(&root)?;
    let (kept, every, pending) = (kept?, every?, pending?);

    let kept_rows = pairs(&kept, "/windows/0/messages", "ts", "pointer");
    let pending_pairs = pairs(&pending, "/delta/new_messages", "ts", "pointer");
    assert_eq!(kept_rows, pending_pairs);
    assert_eq!(
        kept_rows
            .iter()
            .map(|(_, pointer)| pointer.as_str())
            .collect::<Vec<_>>(),
        vec![
            "github:example-org/tasks#7/comment/11",
            "github:example-org/tasks#7/comment/15"
        ]
    );
    assert!(
        pairs(&every, "/windows/0/messages", "pointer", "reason").contains(&(
            "github:example-org/private#1/comment/21".to_owned(),
            "excluded".to_owned()
        )),
        "{every}"
    );

    // Pages of one message, each recorded as a cycle records it.
    let root = scratch()?;
    let tree = eligible_tree(&root, "page_messages = 1")?;
    eligible_window(&root, id, &messages)?;
    let rows = eligible_ctx(&tree, &root, &["eligible", "--window", id], exclude);
    let pages = pages_of(&tree, &root, id, exclude);
    remove_scratch(&root)?;
    let (pages, rows) = (pages?, rows?);

    let union: Vec<(String, String)> = pages.iter().flatten().cloned().collect();
    assert_eq!(union, pending_pairs, "{pages:?}");
    let first_page = pages.first().cloned().unwrap_or_default();
    let boundary = first_page
        .last()
        .cloned()
        .context("the first page lists a message")?;
    for (ts, pointer, verdict) in rows
        .pointer("/windows/0/messages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|row| {
            let text = |field: &str| {
                row.get(field)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("ts"), text("pointer"), text("verdict"))
        })
    {
        if (ts.as_str(), pointer.as_str()) <= (boundary.0.as_str(), boundary.1.as_str())
            && verdict == "kept"
        {
            assert!(first_page.contains(&(ts, pointer)), "{first_page:?}");
        }
    }
    Ok(())
}

/// The pointers the ingest runner needs a disposition for are what the eligibility rule keeps:
/// each window's `listed_pointers` in a `ctx pending` answer are that window's kept rows, in
/// their order, and with pages of one message the pages' `listed_pointers` together are the
/// kept rows, each page's being the messages its delta lists.
#[test]
fn eligible_kept_rows_are_the_pointers_pending_needs_a_disposition_for() -> Result<()> {
    let later: [Listed<'_>; 2] = [
        (
            "github:example-org/tasks#8/comment/31",
            "comment",
            "example-reviewer[bot]",
            "Bot",
            6,
        ),
        (
            "github:example-org/tasks#8/comment/32",
            "comment",
            "ada",
            "User",
            7,
        ),
    ];
    let (first, second) = (ELIGIBLE_WINDOWS[0], ELIGIBLE_WINDOWS[1]);
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, first, &MIXED_MESSAGES)?;
    eligible_window(&root, second, &later)?;
    let kept = [first, second].map(|id| {
        eligible_ctx(
            &tree,
            &root,
            &["eligible", "--window", id, "--only", "kept"],
            MIXED_EXCLUDE,
        )
    });
    let pending = eligible_ctx(&tree, &root, &["pending"], MIXED_EXCLUDE);
    remove_scratch(&root)?;
    let [kept_first, kept_second] = kept;
    let (kept_first, kept_second, pending) = (kept_first?, kept_second?, pending?);
    let kept_first = pointers(&kept_first, "/windows/0/messages");
    let kept_second = pointers(&kept_second, "/windows/0/messages");

    assert_eq!(
        kept_first,
        vec![
            "github:example-org/tasks#7/comment/11",
            "github:example-org/tasks#7/comment/15"
        ]
    );
    assert_eq!(kept_second, vec!["github:example-org/tasks#8/comment/32"]);
    let listed: Vec<(String, Vec<String>)> = pending
        .get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|window| {
            (
                window
                    .get("window")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                strings(window, "/listed_pointers"),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (first.to_owned(), kept_first.clone()),
            (second.to_owned(), kept_second),
        ],
        "{pending}"
    );

    // Pages of one message, each recorded as the runner records it.
    let root = scratch()?;
    let tree = eligible_tree(&root, "page_messages = 1")?;
    eligible_window(&root, first, &MIXED_MESSAGES)?;
    let pages = pending_pages(&tree, &root, first, MIXED_EXCLUDE);
    remove_scratch(&root)?;
    let pages = pages?;

    assert_eq!(pages.len(), 2, "{pages:?}");
    for page in &pages {
        assert_eq!(
            strings(page, "/windows/0/listed_pointers"),
            pointers(page, "/delta/new_messages"),
            "{page}"
        );
    }
    let union: Vec<String> = pages
        .iter()
        .flat_map(|page| strings(page, "/windows/0/listed_pointers"))
        .collect();
    assert_eq!(union, kept_first, "{pages:?}");
    Ok(())
}

/// A later comment of the person, which a fetch that read its issue twice, because the issue
/// changed while the fetch paged through GitHub's feed, stored twice in one window: two records
/// and two entries of its delta.
const TWICE: Listed<'static> = (
    "github:example-org/tasks#7/comment/15",
    "comment",
    "ada",
    "User",
    5,
);

/// The rule keeps a message the window holds twice, and it is the window's newest kept message.
/// Every reader counts it once: `ctx pending` lists the window whole, the message once and no
/// page, and `ctx marker advance` passes the window. A `ctx marker page` that names it is
/// refused as the end of the window's last page, which the marker passes instead.
#[test]
fn a_kept_message_a_window_holds_twice_is_listed_once_and_the_marker_passes_it() -> Result<()> {
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(
        &root,
        id,
        &[RULED_MESSAGES[0], RULED_MESSAGES[1], TWICE, TWICE],
    )?;
    let pending = eligible_ctx(&tree, &root, &["pending"], "");
    let page = ctx_output(&tree, &root, &["marker", "page", id, TWICE.0]);
    let advance = eligible_ctx(&tree, &root, &["marker", "advance", id], "");
    remove_scratch(&root)?;
    let (pending, page, advance) = (pending?, page?, advance?);

    let kept = vec![RULED_MESSAGES[0].0.to_owned(), TWICE.0.to_owned()];
    assert_eq!(
        strings(&pending, "/windows/0/listed_pointers"),
        kept,
        "{pending}"
    );
    assert_eq!(pointers(&pending, "/delta/new_messages"), kept, "{pending}");
    assert_eq!(
        pending.pointer("/windows/0/new_messages"),
        Some(&serde_json::json!(2)),
        "{pending}"
    );
    assert_eq!(pending.pointer("/windows/0/page"), None, "{pending}");
    let refusal = String::from_utf8_lossy(&page.stderr);
    assert!(!page.status.success(), "{refusal}");
    assert!(refusal.contains("ends the last page"), "{refusal}");
    assert_eq!(
        advance.pointer("/marker/window"),
        Some(&serde_json::json!(id)),
        "{advance}"
    );
    Ok(())
}

/// The same with pages of one message, where the message the window holds twice ends a page
/// before the last: `ctx marker page` records that page, the next page lists the message after
/// it, and `ctx marker advance` passes the window after its last page.
#[test]
fn a_page_that_ends_with_a_message_a_window_holds_twice_is_recorded() -> Result<()> {
    let last: Listed<'static> = (
        "github:example-org/tasks#7/comment/16",
        "comment",
        "ada",
        "User",
        6,
    );
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "page_messages = 1")?;
    eligible_window(&root, id, &[RULED_MESSAGES[0], TWICE, TWICE, last])?;
    let pages = pending_pages(&tree, &root, id, "");
    let advance = eligible_ctx(&tree, &root, &["marker", "advance", id], "");
    remove_scratch(&root)?;
    let (pages, advance) = (pages?, advance?);

    assert_eq!(
        pages
            .iter()
            .map(|page| strings(page, "/windows/0/listed_pointers"))
            .collect::<Vec<_>>(),
        vec![
            vec![RULED_MESSAGES[0].0.to_owned()],
            vec![TWICE.0.to_owned()],
            vec![last.0.to_owned()],
        ],
        "{pages:?}"
    );
    assert_eq!(
        pages
            .last()
            .and_then(|page| page.pointer("/windows/0/page/last")),
        Some(&serde_json::json!(true)),
        "{pages:?}"
    );
    assert_eq!(
        advance.pointer("/marker/window"),
        Some(&serde_json::json!(id)),
        "{advance}"
    );
    Ok(())
}

#[test]
fn eligible_lists_each_message_of_a_window_with_its_verdict() -> Result<()> {
    let id = ELIGIBLE_WINDOWS[0];
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    eligible_window(&root, id, &RULED_MESSAGES)?;
    let every = eligible_ctx(&tree, &root, &["eligible", "--window", id], "");
    let dropped = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--window", id, "--only", "dropped"],
        "",
    );
    remove_scratch(&root)?;
    let (every, dropped) = (every?, dropped?);

    assert_eq!(
        pairs(&every, "/windows/0/messages", "verdict", "reason"),
        vec![
            ("kept".to_owned(), "person".to_owned()),
            ("dropped".to_owned(), "bot".to_owned()),
            ("dropped".to_owned(), "commit".to_owned()),
        ]
    );
    assert_eq!(
        every.pointer("/windows/0/kept"),
        Some(&serde_json::json!(1))
    );
    assert_eq!(
        every.pointer("/windows/0/dropped"),
        Some(&serde_json::json!(2))
    );
    assert_eq!(
        every.pointer("/windows/0/by_reason"),
        Some(&serde_json::json!({"person": 1, "commit": 1, "bot": 1}))
    );
    assert_eq!(
        dropped
            .pointer("/windows/0/messages")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(2)
    );
    Ok(())
}

#[test]
fn eligible_counts_every_window_from_one() -> Result<()> {
    let root = scratch()?;
    let tree = eligible_tree(&root, "")?;
    for id in ELIGIBLE_WINDOWS {
        eligible_window(&root, id, &RULED_MESSAGES)?;
    }
    let ranged = eligible_ctx(
        &tree,
        &root,
        &[
            "eligible",
            "--from",
            ELIGIBLE_WINDOWS[1],
            "--until",
            ELIGIBLE_WINDOWS[2],
        ],
        "",
    );
    let all = eligible_ctx(
        &tree,
        &root,
        &["eligible", "--from", "20000101T000000Z-0000"],
        "",
    );
    remove_scratch(&root)?;
    let (ranged, all) = (ranged?, all?);

    let windows = |data: &Value| -> Vec<Value> {
        data.get("windows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    };
    assert_eq!(
        windows(&ranged)
            .iter()
            .map(|window| window.get("window").cloned().unwrap_or_default())
            .collect::<Vec<_>>(),
        vec![
            serde_json::json!(ELIGIBLE_WINDOWS[1]),
            serde_json::json!(ELIGIBLE_WINDOWS[2])
        ]
    );
    assert!(windows(&ranged)
        .iter()
        .all(|window| window.get("messages").is_none()));
    assert_eq!(windows(&all).len(), 3);
    assert!(windows(&all)
        .iter()
        .all(|window| window.get("kept") == Some(&serde_json::json!(1))));
    Ok(())
}

/// Runs `ctx` on `tree` with `root`'s state and data directories, whatever its exit code.
fn ctx_output(tree: &Path, root: &Path, arguments: &[&str]) -> Result<std::process::Output> {
    binary()
        .arg("--memory")
        .arg(tree)
        .args(arguments)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env_remove("CTX_EXCLUDE")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("CLOUD_RUN_JOB")
        .output()
        .context("running ctx")
}

/// A tree whose sources are `sources`, written as `ctx.toml` tables.
fn tree_with(root: &Path, sources: &str) -> Result<PathBuf> {
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n{sources}"),
    )?;
    Ok(tree)
}

/// The rule reads `github_notification_rule` alone of a Gmail source's settings: a setting the
/// Gmail source does not know fails that source's fetch, not every read of the windows, while
/// a rule it cannot read still refuses.
#[test]
fn the_rule_reads_only_the_notification_rule_of_a_gmail_source() -> Result<()> {
    let github =
        "[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n";
    for (gmail, readable) in [
        (
            "github_notification_rule = \"eligible-only\"\nnot_a_gmail_setting = 1\n",
            true,
        ),
        ("github_notification_rule = \"some\"\n", false),
    ] {
        let root = scratch()?;
        let tree = tree_with(
            &root,
            &format!("{github}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\n{gmail}"),
        )?;
        eligible_window(&root, ELIGIBLE_WINDOWS[0], &RULED_MESSAGES)?;
        let pending = ctx_output(&tree, &root, &["pending"]);
        remove_scratch(&root)?;
        let pending = pending?;
        let printed = format!(
            "{}{}",
            String::from_utf8_lossy(&pending.stdout),
            String::from_utf8_lossy(&pending.stderr)
        );
        assert_eq!(pending.status.success(), readable, "{gmail}: {printed}");
        if !readable {
            assert!(printed.contains("source mail"), "{printed}");
        }
    }
    Ok(())
}

/// `ctx fetch --watch-waiting` refuses a `person_login` the rule refuses, before it writes a
/// watch list.
#[test]
fn watch_waiting_refuses_an_empty_person_login() -> Result<()> {
    let root = scratch()?;
    let tree = tree_with(
        &root,
        "[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"\"\n",
    )?;
    eligible_window(&root, ELIGIBLE_WINDOWS[0], &RULED_MESSAGES)?;
    let fetched = ctx_output(
        &tree,
        &root,
        &["fetch", "--source", "github", "--watch-waiting"],
    );
    let watch = root.join("data/sources/github/watch.json").exists();
    remove_scratch(&root)?;
    let fetched = fetched?;
    let printed = String::from_utf8_lossy(&fetched.stderr);
    assert!(!fetched.status.success(), "{printed}");
    assert!(
        printed.contains("person_login must not be empty"),
        "{printed}"
    );
    assert!(!watch, "the refused seed wrote a watch list");
    Ok(())
}
