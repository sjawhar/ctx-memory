//! `ctx thread --unit <key>`: the one input the thread ingest builds for a thread. Each fixture
//! writes its windows straight into a data directory, so every field a source stores (stream,
//! author, author id, title, text) is the test's own.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, Context as _, Result};
use serde_json::{json, Value};
use sha2::Digest as _;

#[path = "thread_unit/joins.rs"]
mod joins;

static NEXT: AtomicUsize = AtomicUsize::new(0);

/// One source of each built-in kind the joins read, and a GitHub person with an agent login
/// pattern, so the eligibility rule drops an agent's message.
const CONFIG: &str = r#"version = 1
id = "unit-test"

[[sources]]
id = "slack"
kind = "slack"

[[sources]]
id = "github"
kind = "github"
person_login = "ada"
agent_logins = ["*-agent"]

[[sources]]
id = "gmail"
kind = "gmail"

[[sources]]
id = "drive"
kind = "drive"

[[sources]]
id = "calendar"
kind = "calendar"
"#;

struct Fixture {
    root: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fixture {
    fn new() -> Result<Self> {
        let root = std::env::temp_dir().join(format!(
            "ctx-thread-unit-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root)?;
        let fixture = Self { root };
        fs::create_dir_all(fixture.tree())?;
        fs::create_dir_all(fixture.data().join("windows"))?;
        fs::create_dir_all(fixture.state())?;
        fs::write(fixture.tree().join("ctx.toml"), CONFIG)?;
        fs::write(
            fixture.tree().join("rules.md"),
            "---\ntype: rules\n---\n# Rules\n",
        )?;
        Ok(fixture)
    }

    fn tree(&self) -> PathBuf {
        self.root.join("tree")
    }

    fn data(&self) -> PathBuf {
        self.root.join("data")
    }

    fn state(&self) -> PathBuf {
        self.root.join("state")
    }

    fn record(&self, path: &str, text: &str) -> Result<()> {
        let file = self.tree().join(path);
        fs::create_dir_all(file.parent().context("a record has a directory")?)?;
        fs::write(file, text)?;
        Ok(())
    }

    fn file(&self, path: &str, text: &str) -> Result<()> {
        fs::write(self.tree().join(path), text)?;
        Ok(())
    }

    /// Gives the tree a context source: a program that ignores what it is asked and prints
    /// `items` items of about 600 bytes each, for the thread's messages' word `word`.
    fn context_source(&self, items: usize) -> Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        let program = self.root.join("context-stub");
        fs::write(
            &program,
            format!(
                "#!/bin/sh\ncat > /dev/null\npad=$(printf '%0190d' 0)\nprintf '{{\"items\":['\ni=0\nwhile [ $i -lt {items} ]; do\n  [ $i -gt 0 ] && printf ','\n  printf '{{\"ref\":\"OPS-%d\",\"title\":\"%s\",\"status\":\"%s\"}}' $i \"$pad\" \"$pad\"\n  i=$((i+1))\ndone\nprintf ']}}'\n"
            ),
        )?;
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755))?;
        let config = fs::read_to_string(self.tree().join("ctx.toml"))?;
        fs::write(
            self.tree().join("ctx.toml"),
            format!(
                "{config}\n[context_source]\ncommand = ['{}']\ncallers = ['cycle@example.com']\nkey_pattern = 'wor[d]'\n",
                program.display()
            ),
        )?;
        Ok(())
    }

    /// Writes a completed window `id` holding `records`, each `(source id, record)`.
    fn window(&self, id: &str, records: &[(&str, Value)]) -> Result<()> {
        let dir = self.data().join("windows").join(id);
        fs::create_dir_all(&dir)?;
        let at = window_time(id)?;
        fs::write(
            dir.join("manifest.json"),
            json!({
                "version": 1, "window": id, "generated_at": at, "window_end": at,
                "sources": {}, "warnings": [], "exit_status": "ok"
            })
            .to_string(),
        )?;
        let mut lines = String::new();
        for (source, record) in records {
            lines.push_str(&json!({ "source": source, "record": record }).to_string());
            lines.push('\n');
        }
        fs::write(dir.join("records.jsonl"), lines)?;
        fs::write(dir.join("rendered.md"), "# Window\n")?;
        Ok(())
    }

    fn marker(&self, window: &str) -> Result<()> {
        fs::write(
            self.data().join("marker.json"),
            json!({
                "version": 1, "window": window, "advanced_at": "2026-12-01T00:00:00Z",
                "by": "test"
            })
            .to_string(),
        )?;
        Ok(())
    }

    /// Writes the thread ledger's entry for `key` as the server writes it.
    fn ledger(&self, key: &str, covered_through: &str) -> Result<()> {
        let dir = self.data().join("threads").join("ledger");
        fs::create_dir_all(&dir)?;
        let name = format!("{:x}.json", sha2::Sha256::digest(key.as_bytes()));
        fs::write(
            dir.join(name),
            json!({
                "version": 1, "thread_key": key, "thread_version": "v",
                "extractor_version": "x", "covered_through": covered_through,
                "outcome": "unchanged", "commit": null, "reason": null, "by": "test",
                "at": "2026-12-01T00:00:00Z"
            })
            .to_string(),
        )?;
        Ok(())
    }

    fn ctx(&self, arguments: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--json")
            .arg("--memory")
            .arg(self.tree())
            .args(arguments)
            .env("CTX_STATE_DIR", self.state())
            .env("CTX_DATA_DIR", self.data())
            .env_remove("CTX_SERVER")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_MEMORY")
            .env_remove("CTX_MEMORY_REMOTE")
            .output()?)
    }

    /// The unit `ctx thread --unit <key>` answers, and what it printed on standard error.
    fn unit(&self, key: &str, extra: &[&str]) -> Result<(Value, String)> {
        let mut arguments = vec!["thread", "--unit", key];
        arguments.extend_from_slice(extra);
        let output = self.ctx(&arguments)?;
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.code() != Some(0) {
            bail!(
                "ctx thread --unit {key} exited {:?}: {}{stderr}",
                output.status.code(),
                String::from_utf8_lossy(&output.stdout)
            );
        }
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        Ok((answer.get("data").cloned().context("data")?, stderr))
    }
}

/// `20261102T100000Z-0000` as `2026-11-02T10:00:00Z`.
fn window_time(id: &str) -> Result<String> {
    let stamp = id.get(..16).context("a window id starts with its time")?;
    let part = |range: std::ops::Range<usize>| stamp.get(range).context("window time");
    Ok(format!(
        "{}-{}-{}T{}:{}:{}Z",
        part(0..4)?,
        part(4..6)?,
        part(6..8)?,
        part(9..11)?,
        part(11..13)?,
        part(13..15)?
    ))
}

fn message(pointer: &str, stream: &str, ts: &str, author: &str, text: &str) -> Value {
    json!({ "pointer": pointer, "stream": stream, "ts": ts, "author": author, "text": text })
}

fn with(mut record: Value, fields: &Value) -> Value {
    if let (Some(record), Some(fields)) = (record.as_object_mut(), fields.as_object()) {
        for (name, value) in fields {
            record.insert(name.clone(), value.clone());
        }
    }
    record
}

fn array<'v>(value: &'v Value, name: &str) -> Result<&'v Vec<Value>> {
    value
        .get(name)
        .and_then(Value::as_array)
        .with_context(|| format!("{name} in {value}"))
}

fn pointers(unit: &Value) -> Result<Vec<String>> {
    Ok(array(unit, "messages")?
        .iter()
        .filter_map(|message| message.get("pointer").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

fn paths(unit: &Value, part: &str) -> Result<Vec<String>> {
    Ok(array(unit, part)?
        .iter()
        .filter_map(|record| record.get("path").and_then(Value::as_str))
        .map(str::to_owned)
        .collect())
}

const ISSUE: &str = "github:example-org/widgets#7";
const REPO: &str = "github:example-org/widgets";

fn github(pointer: &str, label: &str, ts: &str, author: &str, text: &str) -> Value {
    with(
        message(pointer, REPO, ts, author, text),
        &json!({ "label": label }),
    )
}

/// The unit lists each message the eligibility rule keeps once, oldest first, and leaves out a
/// message an agent login wrote. Control: a unit that kept `build-agent`'s comment fails.
#[test]
fn the_unit_lists_each_eligible_message_once_oldest_first_and_no_agents() -> Result<()> {
    let f = Fixture::new()?;
    let reply = github(
        &format!("{ISSUE}/comment/301"),
        "comment",
        "2026-11-01T11:00:00Z",
        "grace",
        "I can reproduce it.",
    );
    f.window(
        "20261102T100000Z-0000",
        &[
            (
                "github",
                with(
                    github(
                        ISSUE,
                        "issue",
                        "2026-11-01T09:00:00Z",
                        "ada",
                        "The widget crashes on start.",
                    ),
                    &json!({ "title": "The widget crashes" }),
                ),
            ),
            ("github", reply.clone()),
            (
                "github",
                github(
                    &format!("{ISSUE}/comment/302"),
                    "comment",
                    "2026-11-01T10:00:00Z",
                    "build-agent",
                    "Automated triage: the crash is in start.",
                ),
            ),
            (
                "github",
                github(
                    &format!("{ISSUE}/comment/303"),
                    "comment",
                    "2026-11-01T10:30:00Z",
                    "ada",
                    "A fix is in progress.",
                ),
            ),
        ],
    )?;
    // The same comment delivered again, unchanged, is still one message.
    f.window("20261102T110000Z-0000", &[("github", reply)])?;
    let (unit, _) = f.unit(ISSUE, &[])?;
    assert_eq!(
        pointers(&unit)?,
        vec![
            ISSUE.to_owned(),
            format!("{ISSUE}/comment/303"),
            format!("{ISSUE}/comment/301"),
        ],
        "{unit}"
    );
    assert_eq!(unit.get("thread_key"), Some(&json!(ISSUE)));
    assert_eq!(unit.get("stored_messages"), Some(&json!(3)));
    let first = array(&unit, "messages")?.first().context("first message")?;
    assert_eq!(first.get("author_kind"), Some(&json!("person")));
    assert_eq!(first.get("title"), Some(&json!("The widget crashes")));
    assert_eq!(first.get("window"), Some(&json!("20261102T100000Z-0000")));
    Ok(())
}

const ROOT: &str = "slack:C0EXAMPLE01/1793000000.000100";

/// A Slack thread of a root and seven replies, each of about 2,000 estimated tokens, all in
/// `20261102T100000Z-0000`; `20261103T100000Z-0000` holds the third reply again, edited, so the
/// one new message after that window is not the newest. A question cites the second reply.
fn long_thread(f: &Fixture) -> Result<Vec<String>> {
    let body = "word ".repeat(920);
    let mut replies = Vec::new();
    let mut old = vec![(
        "slack",
        message(ROOT, "C0EXAMPLE01", "2026-11-01T09:00:00Z", "ana", &body),
    )];
    let reply = |pointer: &str, n: usize, text: &str| {
        with(
            message(
                pointer,
                "C0EXAMPLE01",
                &format!("2026-11-01T1{n}:00:00Z"),
                "bo",
                text,
            ),
            &json!({ "thread": ROOT }),
        )
    };
    for n in 1..=7 {
        let pointer = format!("slack:C0EXAMPLE01/17930001{n:02}.000100");
        old.push(("slack", reply(&pointer, n, &body)));
        replies.push(pointer);
    }
    f.window("20261102T100000Z-0000", &old)?;
    let third = replies.get(2).context("the third reply")?;
    f.window(
        "20261103T100000Z-0000",
        &[("slack", reply(third, 3, &format!("{body}edited")))],
    )?;
    let cited = replies.get(1).context("the second reply")?;
    f.record(
        "questions/cap.md",
        &format!(
            "---\ntype: question\nstatus: open\nquestion: Which reply holds the plan?\nquote: word word\nsource: {cited}\n---\nAsked in {cited}.\n"
        ),
    )?;
    Ok(replies)
}

/// A production unit over its cap keeps the first message, the newest, every new message, every
/// message a record cites and the newest others, and counts what it leaves out. With no ledger
/// entry the messages after the marker are the new ones. Control: a unit that dropped the new
/// reply, which is not the newest, fails.
#[test]
fn a_production_unit_over_its_cap_keeps_first_new_cited_and_newest() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    f.marker("20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(3)?, reply(7)?],
        "{unit}"
    );
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert_eq!(
        unit.get("omitted_from"),
        Some(&json!("2026-11-01T11:00:00Z"))
    );
    assert_eq!(unit.get("omitted_to"), Some(&json!("2026-11-01T16:00:00Z")));
    let new: Vec<bool> = array(&unit, "messages")?
        .iter()
        .map(|message| message.get("new") == Some(&json!(true)))
        .collect();
    assert_eq!(new, vec![false, false, true, false], "{unit}");
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000"))
    );
    Ok(())
}

/// A thread whose every message arrived in one window is trimmed like any other: a backfill
/// delivers a whole thread at once, and a replay of it must still fit the cap. Control: a cap
/// that kept every message of the thread's newest window keeps all eight and goes over.
#[test]
fn a_replay_of_a_one_window_thread_trims_it() -> Result<()> {
    let f = Fixture::new()?;
    one_window_thread(&f)?;
    f.marker("20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    // The cap bounds everything but the last message it takes, which it adds whole.
    let largest = array(&unit, "messages")?
        .iter()
        .map(|message| {
            serde_json::to_vec(message)
                .map(|json| json.len())
                .unwrap_or_default()
        })
        .max()
        .unwrap_or_default();
    let tokens = (serde_json::to_vec(&unit)?.len() * 10).div_ceil(23);
    assert!(
        tokens <= 9_500 + (largest * 10).div_ceil(23),
        "{tokens} estimated tokens"
    );
    Ok(())
}

/// A capped unit never covers less than the thread's ledger entry already did: what an earlier
/// extraction read stays read. With the entry at the 3rd, a large reply of the 4th trimmed and
/// a reply of the 5th kept, the unit covers through the 3rd.
#[test]
fn a_capped_unit_covers_no_less_than_its_ledger_entry() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let large = "slack:C0EXAMPLE01/1793000120.000100";
    let small = "slack:C0EXAMPLE01/1793000121.000100";
    let reply = |pointer: &str, at: &str, text: &str| {
        (
            "slack",
            with(
                message(pointer, "C0EXAMPLE01", at, "bo", text),
                &json!({ "thread": ROOT }),
            ),
        )
    };
    f.window(
        "20261104T100000Z-0000",
        &[reply(large, "2026-11-01T20:00:00Z", &"word ".repeat(3700))],
    )?;
    f.window(
        "20261105T100000Z-0000",
        &[reply(small, "2026-11-01T21:00:00Z", "The last word.")],
    )?;
    f.ledger(ROOT, "20261103T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let kept = pointers(&unit)?;
    assert!(!kept.contains(&large.to_owned()), "{unit}");
    assert!(kept.contains(&small.to_owned()), "{unit}");
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A root and seven replies of about 2,000 estimated tokens each, all delivered in one window,
/// as a backfill or a mail thread fetched at once arrives.
fn one_window_thread(f: &Fixture) -> Result<()> {
    let body = "word ".repeat(920);
    let mut stored = vec![(
        "slack",
        message(ROOT, "C0EXAMPLE01", "2026-11-01T09:00:00Z", "ana", &body),
    )];
    for n in 1..=7 {
        stored.push((
            "slack",
            with(
                message(
                    &format!("slack:C0EXAMPLE01/17930001{n:02}.000100"),
                    "C0EXAMPLE01",
                    &format!("2026-11-01T1{n}:00:00Z"),
                    "bo",
                    &body,
                ),
                &json!({ "thread": ROOT }),
            ),
        ));
    }
    f.window("20261102T100000Z-0000", &stored)
}

/// A thread's ledger entry, not the marker, says which messages are new: those in windows after
/// its `covered_through`. With neither, every message is new.
#[test]
fn the_ledger_entry_says_which_messages_are_new() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let new_count = |unit: &Value| -> Result<usize> {
        Ok(array(unit, "messages")?
            .iter()
            .filter(|message| message.get("new") == Some(&json!(true)))
            .count())
    };
    let (unit, _) = f.unit(ROOT, &[])?;
    assert_eq!(new_count(&unit)?, 8, "no marker and no entry: {unit}");
    f.ledger(ROOT, "20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &[])?;
    assert_eq!(new_count(&unit)?, 1, "{unit}");
    assert_eq!(
        unit.pointer("/ledger/covered_through"),
        Some(&json!("20261102T100000Z-0000"))
    );
    f.ledger(ROOT, "20261103T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &[])?;
    assert_eq!(new_count(&unit)?, 0, "{unit}");
    Ok(())
}

/// In a named replay every message is new, and the cap still trims the oldest messages no
/// record cites. The unit covers its newest kept window, which is the ledger boundary here.
/// Control: a replay unit over its cap that trims nothing fails.
#[test]
fn a_replay_unit_counts_every_message_new_and_still_trims_the_oldest() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    f.marker("20261103T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(6)?, reply(7)?],
        "{unit}"
    );
    assert_eq!(unit.get("omitted"), Some(&json!(4)), "{unit}");
    assert!(array(&unit, "messages")?
        .iter()
        .all(|message| message.get("new") == Some(&json!(true))));
    assert_eq!(unit.get("replay"), Some(&json!(true)));
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261103T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A replay that trims a message newer than the thread's ledger entry does not cover that
/// message's window: with the entry at the 2nd, the edited reply of the 3rd left out and a new
/// reply of the 4th kept, the unit covers through the 2nd only.
#[test]
fn a_replay_unit_covers_no_window_whose_new_message_it_trimmed() -> Result<()> {
    let f = Fixture::new()?;
    let replies = long_thread(&f)?;
    let eighth = "slack:C0EXAMPLE01/1793000108.000100";
    f.window(
        "20261104T100000Z-0000",
        &[(
            "slack",
            with(
                message(
                    eighth,
                    "C0EXAMPLE01",
                    "2026-11-01T18:00:00Z",
                    "bo",
                    &"word ".repeat(920),
                ),
                &json!({ "thread": ROOT }),
            ),
        )],
    )?;
    f.ledger(ROOT, "20261102T100000Z-0000")?;
    let (unit, _) = f.unit(ROOT, &["--replay", "--max-tokens", "9500"])?;
    let reply = |n: usize| replies.get(n - 1).cloned().context("reply");
    assert_eq!(
        pointers(&unit)?,
        vec![ROOT.to_owned(), reply(2)?, reply(7)?, eighth.to_owned()],
        "{unit}"
    );
    assert_eq!(
        unit.get("covered_through"),
        Some(&json!("20261102T100000Z-0000")),
        "{unit}"
    );
    Ok(())
}

/// A window that carries an old message again only as context for a new reply delivers no new
/// version of it: the root stays old, and its text, which names an item a record cites, brings
/// in no candidate. Control: the same windows without the context copy give the same unit.
#[test]
fn a_context_copy_of_an_old_root_is_not_new() -> Result<()> {
    let f = Fixture::new()?;
    let root = "slack:C0EXAMPLE07/1793001000.000100";
    let post = |pointer: &str, at: &str, text: &str| {
        with(
            message(pointer, "C0EXAMPLE07", at, "ana", text),
            &json!({ "thread": root }),
        )
    };
    let root_message = post(
        root,
        "2026-11-01T09:00:00Z",
        "The plan rests on example-org/gears#9.",
    );
    f.window(
        "20261102T100000Z-0000",
        &[
            ("slack", root_message.clone()),
            (
                "slack",
                post(
                    "slack:C0EXAMPLE07/1793001100.000100",
                    "2026-11-01T10:00:00Z",
                    "Agreed.",
                ),
            ),
        ],
    )?;
    f.record(
        "questions/gears.md",
        "---\ntype: question\nstatus: open\nquestion: Is gears ready?\nsource: github:example-org/gears#9\n---\nAsked.\n",
    )?;
    f.ledger(root, "20261102T100000Z-0000")?;
    f.window(
        "20261103T100000Z-0000",
        &[
            ("slack", with(root_message, &json!({ "context": true }))),
            (
                "slack",
                post(
                    "slack:C0EXAMPLE07/1793001200.000100",
                    "2026-11-02T10:00:00Z",
                    "Shipped.",
                ),
            ),
        ],
    )?;
    let (unit, _) = f.unit(root, &[])?;
    let new: Vec<(String, bool)> = array(&unit, "messages")?
        .iter()
        .map(|message| {
            (
                message
                    .get("pointer")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                message.get("new") == Some(&json!(true)),
            )
        })
        .collect();
    assert_eq!(
        new,
        vec![
            (root.to_owned(), false),
            ("slack:C0EXAMPLE07/1793001100.000100".to_owned(), false),
            ("slack:C0EXAMPLE07/1793001200.000100".to_owned(), true),
        ],
        "{unit}"
    );
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    Ok(())
}

/// Every record that cites the thread is listed with the `sha256` `ctx record show` gives, the
/// hash a write of it names as the text it read.
#[test]
fn every_citing_record_is_listed_with_its_record_show_sha256() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    f.record(
        "decisions/crlf.md",
        &format!("---\r\ntype: decision\r\nstatus: open\r\nstatement: Keep the plan.\r\nsource: {ROOT}\r\n---\r\nDecided in {ROOT} — ✓.\r\n"),
    )?;
    let (unit, _) = f.unit(ROOT, &[])?;
    let records = array(&unit, "records")?;
    assert_eq!(
        paths(&unit, "records")?,
        vec![
            "decisions/crlf.md".to_owned(),
            "questions/cap.md".to_owned()
        ]
    );
    for record in records {
        let path = record.get("path").and_then(Value::as_str).context("path")?;
        let output = f.ctx(&["record", "show", path])?;
        let shown: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(
            record.get("sha256"),
            shown.pointer("/data/sha256"),
            "{path}: {record}"
        );
    }
    let question = records.get(1).context("question")?;
    assert_eq!(question.get("type"), Some(&json!("question")));
    assert_eq!(question.get("status"), Some(&json!("open")));
    assert_eq!(
        question.get("question"),
        Some(&json!("Which reply holds the plan?"))
    );
    assert_eq!(
        question.pointer("/first_source/pointer"),
        Some(&json!("slack:C0EXAMPLE01/1793000102.000100"))
    );
    assert_eq!(
        question.pointer("/first_source/quote"),
        Some(&json!("word word"))
    );
    Ok(())
}

/// A commit a record cites has no unit of its own, so its excerpt is always in `cited`, even
/// when the other cited messages fill the cited budget.
#[test]
fn a_commit_a_record_cites_is_always_in_cited() -> Result<()> {
    let f = Fixture::new()?;
    let commit = "github:example-org/widgets@d56570d1e2";
    let mut stored = vec![
        (
            "github",
            github(
                ISSUE,
                "issue",
                "2026-11-01T09:00:00Z",
                "ada",
                "The widget crashes.",
            ),
        ),
        (
            "github",
            github(
                commit,
                "commit",
                "2026-10-01T09:00:00Z",
                "grace",
                "Fix the start crash.",
            ),
        ),
    ];
    let mut cites = vec![ISSUE.to_owned(), commit.to_owned()];
    let long = "context ".repeat(400);
    for n in 0..25 {
        let pointer = format!("slack:C0EXAMPLE09/17930002{n:02}.000100");
        stored.push((
            "slack",
            message(
                &pointer,
                "C0EXAMPLE09",
                &format!("2026-11-01T10:{n:02}:00Z"),
                "bo",
                &long,
            ),
        ));
        cites.push(pointer);
    }
    f.window("20261102T100000Z-0000", &stored)?;
    f.record(
        "questions/fix.md",
        &format!(
            "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: {ISSUE}\n---\n{}\n",
            cites.join("\n")
        ),
    )?;
    let (unit, _) = f.unit(ISSUE, &[])?;
    let given: Vec<&str> = array(&unit, "cited")?
        .iter()
        .filter_map(|entry| entry.get("pointer").and_then(Value::as_str))
        .collect();
    assert!(given.contains(&commit), "{unit}");
    assert!(
        unit.get("cited_omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "the cited budget was not reached: {unit}"
    );
    Ok(())
}

/// A message the eligibility rule drops in a thread it keeps others of, such as an agent's
/// comment on a person's issue, has a unit of its own, so its excerpt counts against the cited
/// budget like any other: the oldest, it is the one left out.
#[test]
fn an_agent_message_in_a_kept_thread_counts_against_the_cited_budget() -> Result<()> {
    let f = Fixture::new()?;
    let gears = "github:example-org/gears#3";
    let agent = "github:example-org/gears#3/comment/401";
    let mut stored = vec![
        (
            "github",
            github(
                ISSUE,
                "issue",
                "2026-11-01T09:00:00Z",
                "ada",
                "The widget crashes.",
            ),
        ),
        (
            "github",
            github(
                gears,
                "issue",
                "2026-09-01T08:00:00Z",
                "ada",
                "Gears stall.",
            ),
        ),
        (
            "github",
            github(
                agent,
                "comment",
                "2026-09-01T09:00:00Z",
                "build-agent",
                "Automated triage: the gears stall in start.",
            ),
        ),
    ];
    let mut cites = vec![ISSUE.to_owned(), agent.to_owned()];
    let long = "context ".repeat(400);
    for n in 0..25 {
        let pointer = format!("slack:C0EXAMPLE09/17930002{n:02}.000100");
        stored.push((
            "slack",
            message(
                &pointer,
                "C0EXAMPLE09",
                &format!("2026-11-01T10:{n:02}:00Z"),
                "bo",
                &long,
            ),
        ));
        cites.push(pointer);
    }
    f.window("20261102T100000Z-0000", &stored)?;
    f.record(
        "questions/fix.md",
        &format!(
            "---\ntype: question\nstatus: open\nquestion: Does the fix hold?\nsource: {ISSUE}\n---\n{}\n",
            cites.join("\n")
        ),
    )?;
    let (unit, _) = f.unit(ISSUE, &[])?;
    let given: Vec<&str> = array(&unit, "cited")?
        .iter()
        .filter_map(|entry| entry.get("pointer").and_then(Value::as_str))
        .collect();
    assert!(!given.contains(&agent), "{unit}");
    assert!(
        unit.get("cited_omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "the cited budget was not reached: {unit}"
    );
    Ok(())
}

fn slack_post(channel: &str, ts: &str, at: &str, author: &str, id: &str, text: &str) -> Value {
    with(
        message(&format!("slack:{channel}/{ts}"), channel, at, author, text),
        &json!({ "author_id": id }),
    )
}

/// A thread in a channel that current metric records cite lists each series there with its
/// newest value, so a new value reuses the series name.
#[test]
fn the_unit_lists_the_metric_series_of_its_channel() -> Result<()> {
    let f = Fixture::new()?;
    let post = |ts: &str, at: &str| {
        slack_post("C0EXAMPLE06", ts, at, "Bo", "U0BO", "Daily spend: 120 USD.")
    };
    f.window(
        "20261113T100000Z-0000",
        &[
            ("slack", post("1794400000.000100", "2026-11-11T09:00:00Z")),
            ("slack", post("1794500000.000100", "2026-11-12T09:00:00Z")),
            ("slack", post("1794600000.000100", "2026-11-13T09:00:00Z")),
        ],
    )?;
    let metric = |as_of: &str, value: u32, ts: &str| {
        format!("---\ntype: metric\nstatus: current\nname: daily spend\nvalue: {value}\nunit: USD\nas_of: {as_of}\nsource: slack:C0EXAMPLE06/{ts}\n---\nSpend.\n")
    };
    f.record(
        "metrics/daily-spend-2026-11-11.md",
        &metric("2026-11-11", 110, "1794400000.000100"),
    )?;
    f.record(
        "metrics/daily-spend-2026-11-12.md",
        &metric("2026-11-12", 115, "1794500000.000100"),
    )?;
    let (unit, _) = f.unit("slack:C0EXAMPLE06/1794600000.000100", &[])?;
    assert_eq!(
        unit.get("series"),
        Some(
            &json!([{ "name": "daily spend", "as_of": "2026-11-12", "value": 115, "unit": "USD" }])
        ),
        "{unit}"
    );
    Ok(())
}

/// `thread_version` is the same across two reads, changes with a new message and with an edited
/// one, and not with a change to a record that cites the thread.
#[test]
fn the_thread_version_moves_with_messages_and_not_with_records() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let version = || -> Result<Value> {
        let (unit, _) = f.unit(ROOT, &[])?;
        unit.get("thread_version")
            .cloned()
            .context("thread_version")
    };
    let first = version()?;
    assert_eq!(first.as_str().map(str::len), Some(64), "{first}");
    assert_eq!(version()?, first);
    f.record(
        "questions/cap.md",
        "---\ntype: question\nstatus: answered\nquestion: Which reply holds the plan?\nquote: word word\nsource: slack:C0EXAMPLE01/1793000102.000100\n---\nAnswered.\n",
    )?;
    assert_eq!(version()?, first, "a record change moved the version");
    f.window(
        "20261104T100000Z-0000",
        &[(
            "slack",
            with(
                message(
                    "slack:C0EXAMPLE01/1793000108.000100",
                    "C0EXAMPLE01",
                    "2026-11-03T09:00:00Z",
                    "ana",
                    "One more.",
                ),
                &json!({ "thread": ROOT }),
            ),
        )],
    )?;
    let second = version()?;
    assert_ne!(second, first, "a new message left the version");
    f.window(
        "20261105T100000Z-0000",
        &[(
            "slack",
            with(
                message(
                    "slack:C0EXAMPLE01/1793000108.000100",
                    "C0EXAMPLE01",
                    "2026-11-03T09:00:00Z",
                    "ana",
                    "One more, edited.",
                ),
                &json!({ "thread": ROOT }),
            ),
        )],
    )?;
    assert_ne!(version()?, second, "an edited message left the version");
    Ok(())
}

/// The rules answer carries the tree's `extract.toml` parsed, as `extract`, and `null` when the
/// tree has none. A file that does not parse leaves `rules` answering, with `extract` `null` and
/// `extract_error` saying why, and fails `thread --unit`, which reads it.
#[test]
fn the_rules_answer_carries_extract_toml() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let rules = |f: &Fixture| -> Result<Value> {
        let output = f.ctx(&["rules"])?;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        answer.get("data").cloned().context("data")
    };
    let answer = rules(&f)?;
    assert_eq!(answer.get("extract"), Some(&Value::Null));
    assert_eq!(answer.get("extract_error"), None, "{answer}");
    f.file(
        "extract.toml",
        "[tiers]\nemail_domains = [\"example.com\"]\n\n[[rules]]\nname = \"farm\"\npattern = \"^Build request\"\n",
    )?;
    assert_eq!(
        rules(&f)?.get("extract"),
        Some(&json!({
            "tiers": { "email_domains": ["example.com"] },
            "rules": [{ "name": "farm", "pattern": "^Build request" }]
        }))
    );
    f.file("extract.toml", "[meetings\ntranscript_streams = 3\n")?;
    let answer = rules(&f)?;
    assert_eq!(answer.get("extract"), Some(&Value::Null), "{answer}");
    assert!(
        answer
            .get("extract_error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains("extract.toml")),
        "{answer}"
    );
    let output = f.ctx(&["thread", "--unit", ROOT])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("extract.toml"),
        "{output:?}"
    );
    Ok(())
}

/// A key the store holds no message of is refused, rather than answered as an empty thread.
#[test]
fn a_thread_the_store_does_not_hold_is_refused() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    let output = f.ctx(&["thread", "--unit", "slack:C0EXAMPLE01/1700000000.000100"])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stdout).contains("holds no message of thread"),
        "{output:?}"
    );
    Ok(())
}

/// The context source's answer for the thread is part of the unit and counts inside its cap: a
/// long answer leaves old uncited messages out, so the whole unit stays under `--max-tokens`.
/// Control: a unit that counted the context outside the cap would keep every message and go
/// over it.
#[test]
fn a_long_context_answer_counts_inside_the_cap() -> Result<()> {
    let f = Fixture::new()?;
    long_thread(&f)?;
    f.marker("20261103T100000Z-0000")?;
    f.context_source(100)?;
    let (unit, _) = f.unit(ROOT, &["--max-tokens", "31000"])?;
    assert!(
        unit.pointer("/context/items")
            .and_then(Value::as_array)
            .is_some_and(|items| items.len() > 20),
        "{unit}"
    );
    assert_eq!(unit.get("context_withheld"), Some(&json!(false)));
    assert!(
        unit.get("omitted")
            .and_then(Value::as_u64)
            .is_some_and(|omitted| omitted > 0),
        "{unit}"
    );
    let tokens = (serde_json::to_vec(&unit)?.len() * 10).div_ceil(23);
    assert!(tokens <= 31_000, "{tokens} estimated tokens");
    Ok(())
}
