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
                "thread_key": key, "thread_version": "v", "extractor_version": "x",
                "covered_through": covered_through, "outcome": "unchanged", "commit": null,
                "reason": null, "at": "2026-12-01T00:00:00Z"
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

/// A production unit over its cap keeps the first message, the newest, every new message,
/// every message a record cites and the newest others, and counts what it leaves out. With no
/// ledger entry the messages after the marker are the new ones. Control: a unit that dropped the
/// new reply, which is not the newest, fails.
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
/// record cites. Control: a replay unit over its cap that trims nothing fails.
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

fn slack_post(channel: &str, ts: &str, at: &str, author: &str, id: &str, text: &str) -> Value {
    with(
        message(&format!("slack:{channel}/{ts}"), channel, at, author, text),
        &json!({ "author_id": id }),
    )
}

fn commitment(status: &str, due: &str, cites: &str) -> String {
    format!(
        "---\ntype: commitment\nstatus: {status}\nowner: Ana\nwhat: Post the update.\ndue: {due}\nsource: {cites}\n---\nPromised in {cites}.\n"
    )
}

/// Join 1: a record that cites a post its author wrote in the same channel, and names a day on
/// or before the new message's, is a candidate. Another day before, another author, another
/// channel, a closed record and the thirteenth by newest cited post are not.
#[allow(
    clippy::too_many_lines,
    reason = "one fixture of fourteen records, each a case the join must take or leave"
)]
#[test]
fn join_one_finds_the_same_authors_record_in_the_same_channel_on_or_after_its_day() -> Result<()> {
    let f = Fixture::new()?;
    let post = |ts: &str, at: &str, author: &str, id: &str| {
        slack_post("C0EXAMPLE02", ts, at, author, id, "An update.")
    };
    let mut old = vec![
        (
            "slack",
            post("1793000200.000100", "2026-10-20T10:00:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000150.000100", "2026-10-20T09:50:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000001.000100", "2026-10-20T08:00:00Z", "Ana", "U0ANA"),
        ),
        (
            "slack",
            post("1793000300.000100", "2026-10-20T10:30:00Z", "Bo", "U0BO"),
        ),
        (
            "slack",
            slack_post(
                "C0EXAMPLE03",
                "1793000400.000100",
                "2026-10-20T09:00:00Z",
                "Ana",
                "U0ANA",
                "Elsewhere.",
            ),
        ),
    ];
    let a = |ts: &str| format!("slack:C0EXAMPLE02/{ts}");
    f.record(
        "commitments/due-today.md",
        &commitment("open", "2026-10-30", &a("1793000200.000100")),
    )?;
    f.record(
        "commitments/due-earlier.md",
        &commitment("open", "2026-10-29", &a("1793000150.000100")),
    )?;
    f.record(
        "commitments/due-tomorrow.md",
        &commitment("open", "2026-10-31", &a("1793000200.000100")),
    )?;
    f.record(
        "commitments/other-author.md",
        &commitment("open", "2026-10-29", &a("1793000300.000100")),
    )?;
    f.record(
        "commitments/other-channel.md",
        &commitment("open", "2026-10-29", "slack:C0EXAMPLE03/1793000400.000100"),
    )?;
    f.record(
        "commitments/closed.md",
        &commitment("completed", "2026-10-29", &a("1793000150.000100")),
    )?;
    f.record(
        "commitments/past-the-cap.md",
        &commitment("open", "2026-10-29", &a("1793000001.000100")),
    )?;
    let mut expected = vec![
        "commitments/due-today.md".to_owned(),
        "commitments/due-earlier.md".to_owned(),
    ];
    for n in (1..=10).rev() {
        let ts = format!("1793000{:03}.000100", n * 10);
        let at = format!("2026-10-20T09:{:02}:00Z", n * 4);
        old.push(("slack", post(&ts, &at, "Ana", "U0ANA")));
        let path = format!("commitments/filler-{n:02}.md");
        f.record(&path, &commitment("open", "2026-10-29", &a(&ts)))?;
        expected.push(path);
    }
    f.window("20261021T100000Z-0000", &old)?;
    f.marker("20261021T100000Z-0000")?;
    let new = "slack:C0EXAMPLE02/1793372400.000100";
    f.window(
        "20261030T160000Z-0000",
        &[(
            "slack",
            slack_post(
                "C0EXAMPLE02",
                "1793372400.000100",
                "2026-10-30T15:00:00Z",
                "Ana",
                "U0ANA",
                "Today's update: done.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(new, &[])?;
    assert_eq!(paths(&unit, "candidates")?, expected, "{unit}");
    for candidate in array(&unit, "candidates")? {
        assert_eq!(
            candidate.pointer("/found_by/0"),
            Some(&json!({ "join": "author", "message": new })),
            "{candidate}"
        );
    }
    Ok(())
}

/// Join 2: a new message that names an item a record cites — `owner/repo#N`, a GitHub link, a
/// Slack link, or a key a record's `tracked_by` names — makes that record a candidate.
#[test]
fn join_two_finds_the_records_of_the_items_a_new_message_names() -> Result<()> {
    let f = Fixture::new()?;
    f.window(
        "20261102T100000Z-0000",
        &[
            (
                "github",
                github(ISSUE, "issue", "2026-11-01T09:00:00Z", "ada", "A crash."),
            ),
            (
                "github",
                github(
                    "github:example-org/gears#9",
                    "issue",
                    "2026-11-01T09:00:00Z",
                    "ada",
                    "Gears.",
                ),
            ),
            (
                "slack",
                slack_post(
                    "C0EXAMPLE04",
                    "1793000500.000100",
                    "2026-11-01T09:00:00Z",
                    "Bo",
                    "U0BO",
                    "A plan.",
                ),
            ),
        ],
    )?;
    let question = |source: &str, extra: &str| {
        format!("---\ntype: question\nstatus: open\nquestion: Is it done?\nsource: {source}\n{extra}---\nAsked.\n")
    };
    f.record("questions/widgets.md", &question(ISSUE, ""))?;
    f.record(
        "questions/gears.md",
        &question("github:example-org/gears#9", ""),
    )?;
    f.record(
        "questions/plan.md",
        &question("slack:C0EXAMPLE04/1793000500.000100", ""),
    )?;
    f.record(
        "questions/tracked.md",
        &question(
            "slack:C0EXAMPLE04/1793000500.000100",
            "tracked_by: [\"EXAMPLE-42\"]\n",
        ),
    )?;
    f.record(
        "questions/unnamed.md",
        &question("github:example-org/gears#10", ""),
    )?;
    let new = "slack:C0EXAMPLE05/1793372400.000100";
    f.window(
        "20261103T100000Z-0000",
        &[(
            "slack",
            slack_post(
                "C0EXAMPLE05",
                "1793372400.000100",
                "2026-11-03T09:00:00Z",
                "Bo",
                "U0BO",
                "Fixed example-org/widgets#7; see https://github.com/example-org/gears/issues/9 and https://example.slack.com/archives/C0EXAMPLE04/p1793000500000100 (EXAMPLE-42).",
            ),
        )],
    )?;
    let (unit, _) = f.unit(new, &[])?;
    let mut found = paths(&unit, "candidates")?;
    found.sort();
    assert_eq!(
        found,
        vec![
            "questions/gears.md".to_owned(),
            "questions/plan.md".to_owned(),
            "questions/tracked.md".to_owned(),
            "questions/widgets.md".to_owned(),
        ],
        "{unit}"
    );
    for candidate in array(&unit, "candidates")? {
        assert_eq!(
            candidate.pointer("/found_by/0/join"),
            Some(&json!("reference"))
        );
    }
    Ok(())
}

const EVENT_28: &str = "gcal:primary/stand0series_20261028T173000Z";
const EVENT_30: &str = "gcal:primary/stand0series_20261030T173000Z";
const TRANSCRIPTS: &str = "shared-drive:0AEXAMPLETRANSCRIPTS";

fn event(pointer: &str, start: &str, end: &str, title: &str) -> Value {
    with(
        message(
            pointer,
            "primary",
            start,
            "Ada",
            &format!("When: {start} to {end}\nAttendees: ada@example.com, grace@example.com"),
        ),
        &json!({
            "label": "primary",
            "title": title,
            "raw": { "start": { "dateTime": start }, "end": { "dateTime": end } }
        }),
    )
}

fn notes(id: &str, stream: &str, at: &str, title: &str, text: &str) -> Value {
    with(
        message(&format!("drive:{id}"), stream, at, "Ada", text),
        &json!({ "label": "drive", "title": title }),
    )
}

/// Row 44's text: a byte-order mark, then a line no notes pattern matches.
const NOTES_TEXT: &str =
    "\u{feff}Rate these notes before you go\nWeekly sync notes: the release is on track.";

/// A recurring standup: the 28th's record holds three decisions with no outcome, the 27th's
/// rows all carry outcomes, the 25 September record is past 30 days, and the 30th has its own
/// record, which names its event. Its events are stored, the 30th's after the marker.
fn standup(f: &Fixture) -> Result<()> {
    f.window(
        "20261028T180000Z-0000",
        &[
            (
                "calendar",
                event(
                    EVENT_28,
                    "2026-10-28T17:30:00Z",
                    "2026-10-28T17:45:00Z",
                    "Weekly sync ",
                ),
            ),
            (
                "calendar",
                event(
                    "gcal:primary/stand0series_20261027T173000Z",
                    "2026-10-27T17:30:00Z",
                    "2026-10-27T17:45:00Z",
                    "Weekly sync ",
                ),
            ),
        ],
    )?;
    f.marker("20261028T180000Z-0000")?;
    f.window(
        "20261030T170000Z-0000",
        &[(
            "calendar",
            event(
                EVENT_30,
                "2026-10-30T17:30:00Z",
                "2026-10-30T17:45:00Z",
                "Weekly sync ",
            ),
        )],
    )?;
    f.window(
        "20261031T170000Z-0000",
        &[(
            "calendar",
            event(
                "gcal:primary/stand0series_20261031T173000Z",
                "2026-10-31T17:30:00Z",
                "2026-10-31T17:45:00Z",
                "Weekly sync ",
            ),
        )],
    )?;
    f.record(
        "meetings/2026-10-28-weekly-sync.md",
        &format!("---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-10-28\ndate: 2026-10-28\nattendees: [ada, grace]\nattendees_source: {EVENT_28}\n---\n# Weekly sync\n\n## Decisions\n\n1. Ship the widget on Friday.\n2. Keep the old parser one more week.\n3. Ask the partner for the test logs.\n"),
    )?;
    f.record(
        "meetings/2026-10-27-weekly-sync.md",
        "---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-10-27\ndate: 2026-10-27\nattendees: [ada]\nsource: gcal:primary/stand0series_20261027T173000Z\n---\n# Weekly sync\n\n## Decisions\n\n1. Rename the gear module.\n   Outcome 2026-10-28: done (gcal:primary/stand0series_20261028T173000Z)\n\n## Actions\n\n| Owner | Action |\n| --- | --- |\n| Ada | Write the notes ; outcome 2026-10-28: written (gcal:primary/stand0series_20261028T173000Z) |\n",
    )?;
    f.record(
        "meetings/2026-09-25-weekly-sync.md",
        "---\ntype: meeting\nstatus: held\ntitle: Weekly sync 2026-09-25\ndate: 2026-09-25\nattendees: [ada]\nsource: gcal:primary/stand0series_20260925T173000Z\n---\n# Weekly sync\n\n## Decisions\n\n1. Start the widget.\n",
    )?;
    f.record(
        "meetings/2026-10-30-weekly-sync.md",
        &format!("---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-30\ndate: 2026-10-30\nattendees: [ada, grace]\nevent: {EVENT_30}\n---\n# Weekly sync\n"),
    )?;
    f.file(
        "extract.toml",
        &format!("[meetings]\ntranscript_streams = [\"{TRANSCRIPTS}\"]\n"),
    )?;
    Ok(())
}

fn series_candidates(unit: &Value) -> Result<Vec<(String, String)>> {
    array(unit, "candidates")?
        .iter()
        .map(|candidate| {
            let path = candidate
                .get("path")
                .and_then(Value::as_str)
                .context("path")?;
            let found = candidate.pointer("/found_by/0").context("found_by")?;
            assert_eq!(found.get("join"), Some(&json!("series")), "{candidate}");
            assert_eq!(found.get("event"), Some(&json!(EVENT_30)), "{candidate}");
            let meeting = found
                .get("meeting")
                .and_then(Value::as_str)
                .context("meeting")?;
            Ok((path.to_owned(), meeting.to_owned()))
        })
        .collect()
}

fn own_and_earlier() -> Vec<(String, String)> {
    vec![
        (
            "meetings/2026-10-30-weekly-sync.md".to_owned(),
            "own".to_owned(),
        ),
        (
            "meetings/2026-10-28-weekly-sync.md".to_owned(),
            "earlier".to_owned(),
        ),
    ]
}

/// Join 3 on row 44's shape: Gemini notes through stream `drive`, whose `title` field holds a
/// doubled space and whose `text` starts with a byte-order mark and another line, match the
/// stored event whose `title` field ends in a space and that starts two minutes later. The
/// candidates are that event's own record and the 28th's, which holds open rows; not the 27th's,
/// whose rows all carry outcomes, nor the one older than 30 days. The same notes through `meet`
/// and through a shared drive match too.
#[test]
fn join_three_matches_gemini_notes_in_row_44s_shape_from_any_drive_stream() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let title = "Weekly sync  - 2026/10/30 10:28 PDT - Notes by Gemini";
    let streams = ["drive", "meet", "shared-drive:0AEXAMPLEDRIVE"];
    let mut stored = Vec::new();
    for (n, stream) in streams.iter().enumerate() {
        stored.push((
            "drive",
            notes(
                &format!("1notes{n}00000000000000000000"),
                stream,
                "2026-10-30T18:05:00Z",
                title,
                NOTES_TEXT,
            ),
        ));
    }
    f.window("20261030T190000Z-0000", &stored)?;
    for (n, stream) in streams.iter().enumerate() {
        let (unit, _) = f.unit(&format!("drive:1notes{n}00000000000000000000"), &[])?;
        assert_eq!(
            series_candidates(&unit)?,
            own_and_earlier(),
            "{stream}: {unit}"
        );
    }
    let (unit, _) = f.unit(&format!("drive:1notes{}00000000000000000000", 0), &[])?;
    let rows = array(
        array(&unit, "candidates")?
            .get(1)
            .context("the 28th's record")?,
        "rows",
    )?;
    assert_eq!(
        rows,
        &vec![
            json!({ "id": "d1", "text": "Ship the widget on Friday.", "open": true }),
            json!({ "id": "d2", "text": "Keep the old parser one more week.", "open": true }),
            json!({ "id": "d3", "text": "Ask the partner for the test logs.", "open": true }),
        ]
    );
    Ok(())
}

/// A notes pattern in the first line of the text, under a title that is not one, matches no
/// event: only the stored `title` field is read.
#[test]
fn join_three_reads_the_title_field_not_the_text() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261030T190000Z-0000",
        &[(
            "drive",
            notes(
                "1untitled0000000000000000000",
                "drive",
                "2026-10-30T18:05:00Z",
                "Untitled document",
                "Weekly sync - 2026/10/30 10:28 PDT - Notes by Gemini\nThe release is on track.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1untitled0000000000000000000"), &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    Ok(())
}

/// A meeting transcript (a message of a stream `extract.toml` names) matches the event whose
/// span holds its start, and a Calendar event message is its own event: its own record cites it,
/// so only the earlier series record is a candidate.
#[test]
fn join_three_fires_for_a_transcript_and_for_a_calendar_event() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.window(
        "20261030T190000Z-0000",
        &[(
            "drive",
            notes(
                "1transcript00000000000000000",
                TRANSCRIPTS,
                "2026-10-30T17:35:00Z",
                "Standup transcript",
                "Ada: the release is on track.",
            ),
        )],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1transcript00000000000000000"), &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    let (unit, _) = f.unit(EVENT_30, &[])?;
    assert_eq!(
        paths(&unit, "records")?,
        vec!["meetings/2026-10-30-weekly-sync.md".to_owned()]
    );
    assert_eq!(
        series_candidates(&unit)?,
        vec![(
            "meetings/2026-10-28-weekly-sync.md".to_owned(),
            "earlier".to_owned()
        )],
        "{unit}"
    );
    Ok(())
}

/// Each zone of `GEMINI_ZONES` reads its fixed offset: notes stamped 17:28 UTC in that zone's
/// local time match the 30th's event. `IST` names three zones, so notes stamped in it match no
/// event and the unit read says so. Control: a table that guessed an offset for `IST` matches.
#[test]
fn each_gemini_zone_reads_its_offset_and_ist_matches_no_event() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    let zones = [
        ("UTC", "17:28"),
        ("GMT", "17:28"),
        ("BST", "18:28"),
        ("CET", "18:28"),
        ("CEST", "19:28"),
        ("EST", "12:28"),
        ("EDT", "13:28"),
        ("CST", "11:28"),
        ("CDT", "12:28"),
        ("MST", "10:28"),
        ("MDT", "11:28"),
        ("PST", "09:28"),
        ("PDT", "10:28"),
        ("IST", "22:58"),
    ];
    let mut stored = Vec::new();
    for (zone, local) in zones {
        stored.push((
            "drive",
            notes(
                &format!("1zone{zone:0<4}0000000000000000000"),
                "drive",
                "2026-10-30T18:05:00Z",
                &format!("Weekly sync - 2026/10/30 {local} {zone} - Notes by Gemini"),
                NOTES_TEXT,
            ),
        ));
    }
    f.window("20261030T190000Z-0000", &stored)?;
    for (zone, _) in zones {
        let key = format!("drive:1zone{zone:0<4}0000000000000000000");
        let (unit, stderr) = f.unit(&key, &[])?;
        if zone == "IST" {
            assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
            assert_eq!(
                unit.get("zone_misses"),
                Some(&json!([{ "message": key, "zone": "IST" }]))
            );
            assert!(
                stderr.contains(&format!("{key} join 3: zone IST not in GEMINI_ZONES")),
                "{stderr}"
            );
        } else {
            assert_eq!(
                series_candidates(&unit)?,
                own_and_earlier(),
                "{zone}: {unit}"
            );
        }
    }
    Ok(())
}

/// The notes match their event within 60 minutes of its start, and no event further off: notes
/// stamped 59 minutes before the 30th's start match it, 61 minutes before match none, and the
/// 31st's instance of the series is never theirs.
#[test]
fn gemini_notes_match_their_event_within_sixty_minutes_and_no_other() -> Result<()> {
    let f = Fixture::new()?;
    standup(&f)?;
    f.record(
        "meetings/2026-10-31-weekly-sync.md",
        "---\ntype: meeting\nstatus: scheduled\ntitle: Weekly sync 2026-10-31\ndate: 2026-10-31\nattendees: [ada]\nevent: gcal:primary/stand0series_20261031T173000Z\n---\n# Weekly sync\n",
    )?;
    f.window(
        "20261030T190000Z-0000",
        &[
            (
                "drive",
                notes(
                    "1early590000000000000000000",
                    "drive",
                    "2026-10-30T18:05:00Z",
                    "Weekly sync - 2026/10/30 09:31 PDT - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
            (
                "drive",
                notes(
                    "1early610000000000000000000",
                    "drive",
                    "2026-10-30T18:05:00Z",
                    "Weekly sync - 2026/10/30 09:29 PDT - Notes by Gemini",
                    NOTES_TEXT,
                ),
            ),
        ],
    )?;
    let (unit, _) = f.unit(&format!("drive:{}", "1early590000000000000000000"), &[])?;
    assert_eq!(series_candidates(&unit)?, own_and_earlier(), "{unit}");
    let (unit, _) = f.unit(&format!("drive:{}", "1early610000000000000000000"), &[])?;
    assert_eq!(array(&unit, "candidates")?, &Vec::<Value>::new(), "{unit}");
    Ok(())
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
/// tree has none.
#[test]
fn the_rules_answer_carries_extract_toml() -> Result<()> {
    let f = Fixture::new()?;
    let rules = |f: &Fixture| -> Result<Value> {
        let output = f.ctx(&["rules"])?;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let answer: Value = serde_json::from_slice(&output.stdout)?;
        answer.pointer("/data/extract").cloned().context("extract")
    };
    assert_eq!(rules(&f)?, Value::Null);
    f.file(
        "extract.toml",
        "[tiers]\nemail_domains = [\"example.com\"]\n\n[[rules]]\nname = \"farm\"\npattern = \"^Build request\"\n",
    )?;
    assert_eq!(
        rules(&f)?,
        json!({
            "tiers": { "email_domains": ["example.com"] },
            "rules": [{ "name": "farm", "pattern": "^Build request" }]
        })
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
