//! C1's check: `ctx eligible --check` judges stored windows against the eligibility rule and a
//! list of expectations, and `scripts/eligibility-check` runs it on a copy of a data directory.

#[path = "support/mod.rs"]
mod support;

#[path = "eligibility_check/readiness.rs"]
mod readiness;

#[path = "eligibility_check/real_fill.rs"]
mod real_fill;

#[path = "eligibility_check/repeats.rs"]
mod repeats;

#[path = "eligibility_check/rest_budget.rs"]
mod rest_budget;

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

const WINDOW: &str = "20261025T120000Z-0000";
const PERSON_COMMENT: &str = "github:example-org/tasks#7/comment/11";
const PLAIN_BOT_COMMENT: &str = "github:example-org/tasks#7/comment/13";
const READY: &str = "github:example-org/tasks#58/review-request/1796534880";

/// One message of the share's window: pointer, label, author, account kind, text, raw.
type Message = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Value,
);

fn messages(with_ready: bool) -> Vec<Message> {
    let mut messages = vec![
        (
            PERSON_COMMENT,
            "comment",
            "ada",
            "User",
            "looks fine",
            json!({"author_type": "User"}),
        ),
        (
            "github:example-org/tasks#7/comment/12",
            "comment",
            "example-reviewer[bot]",
            "Bot",
            "@example-person please take a look",
            json!({"author_type": "Bot"}),
        ),
        (
            PLAIN_BOT_COMMENT,
            "comment",
            "example-reviewer[bot]",
            "Bot",
            "lint passed",
            json!({"author_type": "Bot"}),
        ),
        (
            "github:example-org/tasks@d56570d",
            "commit",
            "ada",
            "User",
            "fix",
            Value::Null,
        ),
    ];
    if with_ready {
        messages.push((
            READY,
            "review-request",
            "example-implementer[bot]",
            "Bot",
            "Ready for @example-person's review",
            json!({"kind": "ready", "actor": "example-implementer[bot]", "actor_type": "Bot",
                "requested": "example-person", "as_code_owner": true, "head": "head",
                "code_owner_required": true,
                "review_requests": [{"reviewer":"example-person","team":false,"as_code_owner":true}],
                "reviews": [{"author":"example-reviewer[bot]","state":"APPROVED","commit":"head"}]}),
        ));
    }
    messages
}

/// A scratch share holding `WINDOW`, and a tree whose GitHub source names `example-person`.
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(label: &str, with_ready: bool) -> Result<Self> {
        let root = support::scratch(label)?;
        let tree = root.join("tree");
        std::fs::create_dir_all(&tree)?;
        std::fs::write(tree.join("ctx.toml"), config())?;
        let dir = root.join("share/windows").join(WINDOW);
        std::fs::create_dir_all(&dir)?;
        let end = "2026-10-25T12:00:00Z";
        std::fs::write(
            dir.join("manifest.json"),
            json!({"version": 1, "window": WINDOW, "generated_at": end, "window_end": end,
                "sources": {}, "warnings": [], "exit_status": "ok"})
            .to_string(),
        )?;
        let mut records = Vec::new();
        let mut new_messages = Vec::new();
        for (minute, (pointer, label, author, _, text, raw)) in
            messages(with_ready).into_iter().enumerate()
        {
            let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
            let ts = format!("2026-10-25T11:{minute:02}:00Z");
            records.push(
                json!({"source": "github", "record": {"pointer": pointer, "stream": stream,
                    "ts": ts, "label": label, "author": author, "text": text, "raw": raw}})
                .to_string(),
            );
            new_messages.push(json!({"pointer": pointer, "label": label, "ts": ts,
                "author": author, "is_reply": false, "thread": null, "excerpt": text,
                "matches": []}));
        }
        std::fs::write(dir.join("records.jsonl"), records.join("\n") + "\n")?;
        std::fs::write(dir.join("rendered.md"), "# window\n")?;
        std::fs::write(
            dir.join("delta.json"),
            json!({"version": 1, "window": WINDOW, "window_end": end, "generated_at": end,
                "previous_window": null, "new_messages": new_messages, "unreviewed": [],
                "closed_since_previous": [], "opened_since_previous": []})
            .to_string(),
        )?;
        Ok(Self { root })
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }

    fn write(&self, name: &str, text: &str) -> Result<PathBuf> {
        let path = self.root.join(name);
        std::fs::write(&path, text)?;
        Ok(path)
    }

    /// The file `name` of the share's window.
    fn window_file(&self, name: &str) -> PathBuf {
        self.path("share/windows").join(WINDOW).join(name)
    }

    /// Rewrites the window's `records.jsonl` with `edit`, which gets its lines as JSON.
    fn edit_records(&self, edit: impl FnOnce(&mut Vec<Value>) -> Result<()>) -> Result<()> {
        let path = self.window_file("records.jsonl");
        let mut records = fs::read_to_string(&path)?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        edit(&mut records)?;
        let text = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, text + "\n")?;
        Ok(())
    }

    /// Rewrites the new messages of the window's `delta.json` with `edit`, which gets them as
    /// JSON.
    fn edit_messages(&self, edit: impl FnOnce(&mut Vec<Value>) -> Result<()>) -> Result<()> {
        let path = self.window_file("delta.json");
        let mut delta: Value = serde_json::from_slice(&fs::read(&path)?)?;
        edit(
            delta
                .get_mut("new_messages")
                .and_then(Value::as_array_mut)
                .context("the delta's messages")?,
        )?;
        fs::write(&path, delta.to_string())?;
        Ok(())
    }

    /// `ctx` and `arguments` on the share itself.
    fn ctx(&self, arguments: &[&str]) -> Result<Output> {
        self.ctx_command()
            .args(arguments)
            .output()
            .context("running ctx")
    }

    /// `ctx eligible --from WINDOW --check` and `arguments` on the share itself.
    fn check(&self, arguments: &[&str]) -> Result<Output> {
        self.ctx_command()
            .args(["eligible", "--from", WINDOW, "--check"])
            .args(arguments)
            .output()
            .context("running ctx eligible --check")
    }

    fn ctx_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
        command
            .arg("--memory")
            .arg(self.path("tree"))
            .env("CTX_DATA_DIR", self.path("share"))
            .env("CTX_STATE_DIR", self.path("state"))
            .env_remove("CTX_EXCLUDE");
        command
    }

    /// `scripts/eligibility-check` on the share, with `CTX_BIN` and `arguments` after the
    /// required ones, and `path` as `PATH` when given.
    fn driver(&self, ctx_bin: &Path, arguments: &[&str], path: Option<&Path>) -> Result<Output> {
        self.driver_command(ctx_bin, arguments, path)
            .output()
            .context("running scripts/eligibility-check")
    }

    fn driver_command(&self, ctx_bin: &Path, arguments: &[&str], path: Option<&Path>) -> Command {
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/eligibility-check");
        let mut command = Command::new(script);
        command
            .arg("--share")
            .arg(self.path("share"))
            .args(["--from", WINDOW])
            .arg("--tree")
            .arg(self.path("tree"))
            .arg("--config")
            .arg(self.path("tree/ctx.toml"))
            .arg("--work")
            .arg(self.path("work"))
            .arg("--out")
            .arg(self.path("out"))
            .args(arguments)
            .env("CTX_BIN", ctx_bin)
            .env_remove("CTX_EXCLUDE");
        if let Some(path) = path {
            command.env("PATH", path);
        }
        command
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn config() -> &'static str {
    "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n"
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// Whether `record`, a line of the window's `records.jsonl`, is the record of `pointer`.
fn is_record_of(record: &Value, pointer: &str) -> bool {
    record.pointer("/record/pointer").and_then(Value::as_str) == Some(pointer)
}

/// `record` as a context record: one a fetch wrote for a reply's sake, which is no new message.
fn as_context(record: &mut Value) -> Result<()> {
    record
        .get_mut("record")
        .and_then(Value::as_object_mut)
        .context("a record line")?
        .insert("context".to_owned(), json!(true));
    Ok(())
}

/// A stand-in for `ctx` that logs each call's arguments to `log`, answers `fetch` with
/// `fetch_script` (a shell snippet that sees the call count in `$n`), and runs the real binary
/// for anything else.
fn fake_ctx(dir: &Path, log: &Path, fetch_script: &str) -> Result<PathBuf> {
    let path = dir.join("fake-ctx");
    let real = env!("CARGO_BIN_EXE_ctx");
    let log = log.display();
    support::write_executable(
        &path,
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{log}'\ncase \" $* \" in\n*' fetch '*)\n  n=$(grep -c ' fetch ' '{log}')\n{fetch_script}\n  exit 0 ;;\nesac\nexec '{real}' \"$@\"\n"
        ),
    )?;
    Ok(path)
}

/// The calls the fake `ctx` logged, none when it was never run.
fn logged(log: &Path) -> Result<Vec<String>> {
    let text = match std::fs::read_to_string(log) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", log.display())),
    };
    Ok(text.lines().map(str::to_owned).collect())
}

const REQUEST_LINE: &str = r#"{"event":"review-request","item":"github:example-org/tasks#58","to":"person","verdict":"ready","why":"ready"}"#;

/// The line `ctx fetch` logs to standard error for facts it left unread, its fields in the
/// order the source writes them.
fn unread_line(stream: Option<&str>, reason: &str, count: Option<u32>, retryable: bool) -> String {
    let stream = stream.map_or_else(|| "null".to_owned(), |stream| format!("\"{stream}\""));
    let count = count.map_or_else(|| "null".to_owned(), |count| count.to_string());
    format!(
        r#"{{"event":"facts-unread","stream":{stream},"reason":"{reason}","count":{count},"retryable":{retryable}}}"#
    )
}

#[test]
fn the_check_passes_when_every_expectation_holds() -> Result<()> {
    let fixture = Fixture::new("check-passes", true)?;
    let kept = fixture.write("kept.txt", &format!("{PERSON_COMMENT}\n"))?;
    let ready = fixture.write("ready.txt", "github:example-org/tasks#58\n")?;
    let requests = fixture.write("requests.jsonl", &format!("{REQUEST_LINE}\n"))?;
    let output = fixture.check(&[
        "--expect-kept",
        &kept.display().to_string(),
        "--expect-ready",
        &ready.display().to_string(),
        "--requests",
        &requests.display().to_string(),
    ])?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    for check in [
        "no-commit-kept",
        "bots-kept-only-for-the-person",
        "mentions-kept",
        "expected-kept",
        "expected-ready",
        "requests-not-stored",
    ] {
        assert!(
            printed
                .lines()
                .any(|line| line == format!("{check}: passed")),
            "{printed}"
        );
    }
    assert!(printed.contains("summary: all checks passed"), "{printed}");
    for login in ["ada", "example-reviewer", "example-implementer"] {
        assert!(!printed.contains(login), "{printed}");
    }
    Ok(())
}

#[test]
fn a_wrongly_dropped_expected_pointer_fails_the_check() -> Result<()> {
    let fixture = Fixture::new("check-dropped", true)?;
    let kept = fixture.write("kept.txt", &format!("{PLAIN_BOT_COMMENT}\n"))?;
    let output = fixture.check(&["--expect-kept", &kept.display().to_string()])?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains(&format!("wrongly dropped {PLAIN_BOT_COMMENT}")),
        "{printed}"
    );
    Ok(())
}

/// GitHub's notification mail of `sender`'s comment on a thread the person opened
/// (`X-GitHub-Reason: author`), as the Gmail source `mail` stores it, at `ts`.
fn own_thread_mail(pointer: &str, sender: &str, ts: &str) -> Value {
    let id = pointer.trim_start_matches("gmail:");
    json!({"source": "mail", "record": {"pointer": pointer, "stream": "inbox", "ts": ts,
        "label": "gmail", "author": "notifications@github.com",
        "thread": format!("gmail:thread/{id}"),
        "title": "Re: [example-org/tools] A crash on start (Issue #12)",
        "text": "Closed as completed.",
        "raw": {"id": id, "threadId": id, "payload": {"headers": [
            {"name": "X-GitHub-Reason", "value": "author"},
            {"name": "X-GitHub-Sender", "value": sender}]}}}})
}

/// A tree whose Gmail source rules GitHub's notification mail keeps a person's comment on a
/// thread the person opened, so `--expect-kept` naming that mail passes. Control: the same mail
/// from a bot fails the expectation.
#[test]
fn a_persons_comment_on_the_persons_own_thread_is_expected_kept() -> Result<()> {
    let pointer = "gmail:aaaaaaaaaaaaaaaa";
    let ts = "2026-10-25T11:30:00Z";
    let dropped = format!("wrongly dropped {pointer}");
    for (sender, code, line) in [
        ("ada", 0, "expected-kept: passed"),
        ("example-implementer[bot]", 1, dropped.as_str()),
    ] {
        let fixture = Fixture::new("check-own-thread", false)?;
        fixture.write(
            "tree/ctx.toml",
            &format!(
                "{}\n[[sources]]\nid = \"mail\"\nkind = \"gmail\"\ngithub_notification_rule = \"eligible-only\"\n",
                config()
            ),
        )?;
        fixture.edit_records(|records| {
            records.push(own_thread_mail(pointer, sender, ts));
            Ok(())
        })?;
        fixture.edit_messages(|messages| {
            messages.push(json!({"pointer": pointer, "label": "gmail", "ts": ts,
                "author": "notifications@github.com", "is_reply": false, "thread": null,
                "excerpt": "Closed as completed.", "matches": []}));
            Ok(())
        })?;
        let kept = fixture.write("kept.txt", &format!("{pointer}\n"))?;
        let output = fixture.check(&["--expect-kept", &kept.display().to_string()])?;
        let printed = stdout(&output);
        assert_eq!(output.status.code(), Some(code), "{sender}: {printed}");
        assert!(
            printed.lines().any(|found| found.trim() == line),
            "{sender}: {printed}"
        );
    }
    Ok(())
}

#[test]
fn a_missing_ready_change_fails_the_check() -> Result<()> {
    let fixture = Fixture::new("check-not-ready", false)?;
    let ready = fixture.write("ready.txt", "github:example-org/tasks#58\n")?;
    let output = fixture.check(&["--expect-ready", &ready.display().to_string()])?;
    let printed = stdout(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("wrongly dropped github:example-org/tasks#58 (no request logged)"),
        "{printed}"
    );
    Ok(())
}

#[test]
fn check_flags_keep_the_command_local() -> Result<()> {
    let parsed = ctx_memory::cli::parse_argv(&[
        "eligible".to_owned(),
        "--from".to_owned(),
        "x".to_owned(),
        "--check".to_owned(),
    ])
    .map_err(|error| anyhow::anyhow!("{error}"))?;
    assert_eq!(parsed.command.remote(), ctx_memory::cli::Remote::Local);
    let plain =
        ctx_memory::cli::parse_argv(&["eligible".to_owned(), "--from".to_owned(), "x".to_owned()])
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    assert_eq!(plain.command.remote(), ctx_memory::cli::Remote::Forward);

    let tree = support::fixture_tree("check-remote")?;
    let server = support::Server::start(&tree, &[])?;
    let reply = server.command(&["eligible", "--from", "x", "--check"])?;
    drop(server);
    support::remove_fixture(&tree)?;
    assert_eq!(reply.status, 400, "unexpected body: {}", reply.body);
    assert!(
        reply.text("error")?.contains("is not a remote command"),
        "{}",
        reply.body
    );
    Ok(())
}

#[test]
fn the_driver_links_windows_and_leaves_the_share_unchanged() -> Result<()> {
    let fixture = Fixture::new("driver-links", true)?;
    let records = fixture.window_file("records.jsonl");
    let before = std::fs::read(&records)?;
    let output = fixture.driver(Path::new(env!("CARGO_BIN_EXE_ctx")), &["--no-fill"], None)?;
    let printed = stdout(&output);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{printed}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let linked = fixture.path("work/data/windows").join(WINDOW);
    assert!(
        std::fs::symlink_metadata(&linked).is_ok_and(|meta| meta.is_dir()),
        "the window is a real directory"
    );
    assert_eq!(
        std::fs::read_link(linked.join("records.jsonl"))?,
        records,
        "each file links the share's"
    );
    assert_eq!(std::fs::read(&records)?, before);
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(printed.contains(&report), "{printed}");
    for check in ["expected-kept", "expected-ready", "requests-not-stored"] {
        assert!(
            report.contains(&format!("{check}: not checked (no list given)")),
            "{report}"
        );
    }
    assert!(
        report.contains("not checked: expected-kept, expected-ready, requests-not-stored"),
        "{report}"
    );
    assert!(!report.contains("all checks passed"), "{report}");
    assert!(
        printed
            .trim_end()
            .lines()
            .last()
            .is_some_and(|line| line.starts_with("work used: ")),
        "{printed}"
    );
    Ok(())
}

#[test]
fn the_fill_runs_watch_waiting_then_until_the_budget_warning_stops() -> Result<()> {
    let fixture = Fixture::new("driver-fill", true)?;
    let log = fixture.path("calls.log");
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  if [ \"$n\" -le 2 ]; then echo '{}' >&2; echo '{REQUEST_LINE}' >&2; fi",
            unread_line(
                Some("github:example-org/tasks"),
                "graphql-budget",
                Some(2),
                true
            )
        ),
    )?;
    let output = fixture.driver(&ctx, &[], None)?;
    let calls = logged(&log)?;
    let fetches: Vec<&String> = calls
        .iter()
        .filter(|call| call.contains(" fetch "))
        .collect();
    assert_eq!(fetches.len(), 3, "{calls:?}");
    assert!(
        fetches
            .first()
            .is_some_and(|call| call.ends_with("fetch --source github --watch-waiting")),
        "{calls:?}"
    );
    assert!(
        fetches
            .iter()
            .skip(1)
            .all(|call| call.ends_with("fetch --source github")),
        "{calls:?}"
    );
    let requests = std::fs::read_to_string(fixture.path("out/requests.jsonl"))?;
    assert_eq!(requests.lines().count(), 2, "{requests}");
    assert!(
        calls.iter().any(|call| call.contains("--requests")),
        "{calls:?}"
    );
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    Ok(())
}

#[test]
fn the_negative_seed_writes_only_the_listed_items() -> Result<()> {
    let fixture = Fixture::new("driver-seed", true)?;
    let seed = fixture.write(
        "seed.txt",
        "github:example-org/tasks#58\ngithub:example-org/other#3\n",
    )?;
    let log = fixture.path("calls.log");
    let aside = fixture.path("watch-aside.json");
    let watch = fixture.path("work/data/sources/github/watch.json");
    // The first fetch runs the real `ctx fetch`, which seeds the watch list before it reads
    // the GitHub source (and fails there, with no credentials), and keeps a copy of the list.
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  if [ \"$n\" -eq 1 ]; then env -u CTX_CREDENTIAL_GITHUB_APP -u CTX_CREDENTIAL_GITHUB_APP_FILE -u CTX_SECRET_GITHUB_APP -u CTX_SECRET_GITHUB_TOKENS '{}' \"$@\" >/dev/null 2>&1; cat '{}' > '{}'; echo '{REQUEST_LINE}' >&2; fi",
            env!("CARGO_BIN_EXE_ctx"),
            watch.display(),
            aside.display()
        ),
    )?;
    let output = fixture.driver(&ctx, &["--seed", &seed.display().to_string()], None)?;
    let calls = logged(&log)?;
    let copied: Value = serde_json::from_str(&std::fs::read_to_string(&aside)?)?;
    assert_eq!(
        copied,
        json!({"version": 1, "items": {
            "github:example-org/other": [3],
            "github:example-org/tasks": [58],
        }})
    );
    let first = calls
        .iter()
        .find(|call| call.contains(" fetch "))
        .context("a fetch ran")?;
    assert!(
        first.ends_with(&format!(
            "fetch --source github --watch-items {}",
            seed.display()
        )),
        "{calls:?}"
    );
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    Ok(())
}

#[test]
fn the_seed_replaces_a_watch_list_copied_from_the_share() -> Result<()> {
    let shared = "{\"version\":1,\"items\":{\"github:example-org/old\":[9]}}\n";
    // Control: a share with no watch list. Then a share whose list names another item.
    for copied_list in [false, true] {
        let fixture = Fixture::new(
            if copied_list {
                "seed-copied-list"
            } else {
                "seed-no-list"
            },
            true,
        )?;
        if copied_list {
            std::fs::create_dir_all(fixture.path("share/sources/github"))?;
            fixture.write("share/sources/github/watch.json", shared)?;
        }
        let seed = fixture.write("seed.txt", "github:example-org/tasks#58\n")?;
        let log = fixture.path("calls.log");
        let aside = fixture.path("watch-aside.json");
        let watch = fixture.path("work/data/sources/github/watch.json");
        let ctx = fake_ctx(
            &fixture.root,
            &log,
            &format!(
                "  if [ \"$n\" -eq 1 ]; then env -u CTX_CREDENTIAL_GITHUB_APP -u CTX_CREDENTIAL_GITHUB_APP_FILE -u CTX_SECRET_GITHUB_APP -u CTX_SECRET_GITHUB_TOKENS '{}' \"$@\" >/dev/null 2>&1; cat '{}' > '{}'; echo '{REQUEST_LINE}' >&2; fi",
                env!("CARGO_BIN_EXE_ctx"),
                watch.display(),
                aside.display()
            ),
        )?;
        let output = fixture.driver(&ctx, &["--seed", &seed.display().to_string()], None)?;
        let copied: Value = serde_json::from_str(&std::fs::read_to_string(&aside)?)?;
        assert_eq!(
            copied,
            json!({"version": 1, "items": {"github:example-org/tasks": [58]}}),
            "copied_list={copied_list}"
        );
        if copied_list {
            assert_eq!(
                std::fs::read_to_string(fixture.path("share/sources/github/watch.json"))?,
                shared,
                "the share's list is never written"
            );
        }
        assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    }
    Ok(())
}

#[test]
fn an_unanswered_fact_query_makes_the_fill_unknown() -> Result<()> {
    let fixture = Fixture::new("driver-unknown", true)?;
    let log = fixture.path("calls.log");
    let ctx = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "  echo '{}' >&2",
            unread_line(
                Some("github:example-org/tasks"),
                "unanswered-query",
                Some(1),
                false
            )
        ),
    )?;
    let output = fixture.driver(&ctx, &[], None)?;
    let printed = stdout(&output);
    let calls = logged(&log)?;
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.lines().any(|line| line.starts_with("UNKNOWN: ")),
        "{printed}"
    );
    assert!(
        !calls.iter().any(|call| call.contains(" eligible ")),
        "{calls:?}"
    );
    Ok(())
}

#[test]
fn the_driver_prints_each_phase_with_its_time() -> Result<()> {
    let fixture = Fixture::new("driver-phases", true)?;
    let output = fixture.driver(Path::new(env!("CARGO_BIN_EXE_ctx")), &["--no-fill"], None)?;
    let printed = stdout(&output);
    for phase in ["link", "fill", "check"] {
        for event in ["started", "finished"] {
            let prefix = format!("eligibility-check: {phase} {event} ");
            let line = printed
                .lines()
                .find(|line| line.starts_with(&prefix))
                .with_context(|| format!("no {phase} {event} line: {printed}"))?;
            let time = line.trim_start_matches(&prefix);
            anyhow::ensure!(
                time.len() == 20
                    && time.ends_with('Z')
                    && chrono::DateTime::parse_from_rfc3339(time).is_ok(),
                "{line}"
            );
        }
    }
    Ok(())
}

#[test]
fn the_driver_runs_with_only_bash_and_coreutils() -> Result<()> {
    let fixture = Fixture::new("driver-path", true)?;
    let bin = fixture.path("bin");
    std::fs::create_dir_all(&bin)?;
    for tool in [
        "bash", "env", "cp", "ln", "mkdir", "du", "cat", "sort", "rm",
    ] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {tool}")])
            .output()?;
        let path = String::from_utf8_lossy(&found.stdout).trim().to_owned();
        anyhow::ensure!(!path.is_empty(), "{tool} is not installed");
        std::os::unix::fs::symlink(&path, bin.join(tool))?;
    }
    let output = fixture.driver(
        Path::new(env!("CARGO_BIN_EXE_ctx")),
        &["--no-fill"],
        Some(&bin),
    )?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn exhausting_fill_runs_is_unknown_and_does_not_run_the_check() -> Result<()> {
    let fixture = Fixture::new("fill-exhausted", true)?;
    let log = fixture.path("calls");
    let fake = fake_ctx(
        &fixture.root,
        &log,
        &format!(
            "echo '{}' >&2",
            unread_line(None, "graphql-budget", Some(1), true)
        ),
    )?;
    let output = fixture.driver(&fake, &["--fill-runs", "2"], None)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    let calls = logged(&log)?;
    assert_eq!(calls.len(), 2, "{calls:?}");
    assert!(
        calls.iter().all(|call| call.contains(" fetch ")),
        "{calls:?}"
    );
    Ok(())
}

/// A person's comment the deployment excludes, the oldest message of the window that
/// [`context_window`] plants.
const EXCLUDED_COMMENT: &str = "github:example-org/private#1/comment/21";

/// Plants in the fixture's window what `ctx context` must leave out: a bot's comment the rule
/// drops (OPS-13), a context record (OPS-10), an older own version (OPS-98) and a context copy
/// (OPS-99) of the person's comment, whose own line says OPS-11, and [`EXCLUDED_COMMENT`]
/// (OPS-21), which the delta lists first. The bot's comment that names the person (OPS-44) is
/// first in `records.jsonl`, though pending lists it after the person's.
fn context_window(fixture: &Fixture) -> Result<()> {
    let named_bot = "github:example-org/tasks#7/comment/12";
    fixture.edit_records(|records| {
        for (pointer, text) in [
            (PERSON_COMMENT, "looks fine, see OPS-11"),
            (named_bot, "@example-person please take a look at OPS-44"),
            (PLAIN_BOT_COMMENT, "lint passed for OPS-13"),
        ] {
            *records
                .iter_mut()
                .find(|record| is_record_of(record, pointer))
                .and_then(|record| record.pointer_mut("/record/text"))
                .context("the record's text")? = json!(text);
        }
        // The person's comment as it read before an edit, and as a context copy, both before
        // the line that stands for it.
        let at = records
            .iter()
            .position(|record| is_record_of(record, PERSON_COMMENT))
            .context("the person's record")?;
        let mut older = records.get(at).cloned().context("the person's record")?;
        *older
            .pointer_mut("/record/text")
            .context("the record's text")? = json!("see OPS-98");
        let mut copy = older.clone();
        *copy.pointer_mut("/record/text").context("the record's text")? = json!("see OPS-99");
        as_context(&mut copy)?;
        records.insert(at, copy);
        records.insert(at, older);
        let bot = records
            .iter()
            .position(|record| is_record_of(record, named_bot))
            .context("the bot's record")?;
        let moved = records.remove(bot);
        records.insert(0, moved);
        records.push(json!({"source": "github", "record": {
            "pointer": "github:example-org/tasks#7/comment/10", "stream": "github:example-org/tasks",
            "ts": "2026-10-25T10:00:00Z", "label": "comment", "author": "ada",
            "text": "the parent names OPS-10", "context": true, "raw": {"author_type": "User"}}}));
        records.push(json!({"source": "github", "record": {
            "pointer": EXCLUDED_COMMENT, "stream": "github:example-org/private",
            "ts": "2026-10-25T10:59:00Z", "label": "comment", "author": "ada",
            "text": "see OPS-21", "raw": {"author_type": "User"}}}));
        Ok(())
    })?;
    fixture.edit_messages(|messages| {
        messages.push(json!({"pointer": EXCLUDED_COMMENT, "label": "comment",
            "ts": "2026-10-25T10:59:00Z", "author": "ada", "is_reply": false, "thread": null,
            "excerpt": "see OPS-21", "matches": []}));
        Ok(())
    })
}

/// `ctx context` sends the context source the subjects of the messages `ctx pending` lists of a
/// window, under the rule and the exclusion as pending applies them, whether or not the window
/// is worked in pages, in pending's order, each message by the record that stands for it. A key
/// in a message the rule drops, in a context record, in an older own version of a listed
/// message or in a context copy of one, or in a message the deployment excludes, through
/// `ingest.exclude` or `CTX_EXCLUDE`, is never sent ([`context_window`]). Control: the keys in
/// the person's comment and in the bot's comment that names the person, which pending lists,
/// are, in that order, and with pages of one message the first page names the person's alone.
#[test]
fn ctx_context_sends_only_the_subjects_of_the_messages_pending_lists() -> Result<()> {
    let exclude = "github:example-org/private#*";
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for paged in [false, true] {
        for by_environment in [false, true] {
            let fixture = Fixture::new("context-subjects", false)?;
            let request = fixture.path("context-request.json");
            let stub = fixture.path("context-stub");
            support::write_executable(
                &stub,
                &format!(
                    "#!/bin/sh\ncat > '{}'\nprintf '%s' '{{\"items\":[]}}'\n",
                    request.display()
                ),
            )?;
            let page = if paged { "page_messages = 1\n" } else { "" };
            let exclusion = if by_environment {
                String::new()
            } else {
                format!("exclude = ['{exclude}']\n")
            };
            let ingest = format!("\n[ingest]\n{page}{exclusion}");
            let source = format!(
                "\n[context_source]\ncommand = ['{}']\ncallers = ['cycle@example.com']\nkey_pattern = 'OPS-[0-9]+'\n",
                stub.display()
            );
            fs::write(
                fixture.path("tree/ctx.toml"),
                format!("{}{ingest}{source}", config()),
            )?;
            context_window(&fixture)?;
            let mut command = fixture.ctx_command();
            if by_environment {
                command.env("CTX_EXCLUDE", exclude);
            }
            let output = command
                .args(["--json", "context", WINDOW])
                .output()
                .context("running ctx context")?;

            assert!(output.status.success(), "{output:?}");
            let sent: Value = serde_json::from_str(&fs::read_to_string(&request)?)?;
            // (paged, excluded through the environment, subjects sent)
            observed.push((
                paged,
                by_environment,
                sent.get("subjects").cloned().unwrap_or_default(),
            ));
            let subjects = if paged {
                json!(["OPS-11"])
            } else {
                json!(["OPS-11", "OPS-44"])
            };
            expected.push((paged, by_environment, subjects));
        }
    }
    assert_eq!(observed, expected);
    Ok(())
}

#[test]
fn writing_a_delta_prints_only_eligible_messages_but_stores_every_message() -> Result<()> {
    let fixture = Fixture::new("delta-write-filter", false)?;
    let output = fixture.ctx(&[
        "--json",
        "--content-net",
        "delta",
        "--window",
        WINDOW,
        "--write",
    ])?;
    assert!(output.status.success(), "{output:?}");
    let answer: Value = serde_json::from_slice(&output.stdout)?;
    let printed = answer
        .pointer("/data/new_messages")
        .and_then(Value::as_array)
        .context("printed messages")?;
    assert_eq!(printed.len(), 2, "{printed:?}");
    assert!(printed
        .iter()
        .all(|message| message["pointer"] != PLAIN_BOT_COMMENT));
    let stored: Value = serde_json::from_slice(&std::fs::read(fixture.window_file("delta.json"))?)?;
    assert_eq!(
        stored
            .get("new_messages")
            .and_then(Value::as_array)
            .context("stored messages")?
            .len(),
        4
    );
    Ok(())
}

/// Writes under `data` a completed window `id` fetched before the eligibility rule, whose
/// records and delta list a person's comment, a bot's comment and a commit.
fn window_before_the_rule(data: &Path, id: &str) -> Result<()> {
    let dir = data.join("windows").join(id);
    fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let end = "2026-10-25T12:00:00Z";
    fs::write(
        dir.join("manifest.json"),
        serde_json::json!({"version": 1, "window": id, "generated_at": end, "window_end": end,
            "sources": {}, "warnings": [], "exit_status": "ok"})
        .to_string(),
    )?;
    let messages = [
        (
            "github:example-org/tasks#7/comment/11",
            "comment",
            "ada",
            "User",
        ),
        (
            "github:example-org/tasks#7/comment/12",
            "comment",
            "example-reviewer[bot]",
            "Bot",
        ),
        ("github:example-org/tasks@d56570d", "commit", "ada", "User"),
    ];
    let mut records = String::new();
    let mut new_messages = Vec::new();
    for (pointer, label, author, kind) in messages {
        let stream = pointer.split(['#', '@']).next().unwrap_or(pointer);
        records.push_str(
            &serde_json::json!({"source": "github", "record": {"pointer": pointer,
                "stream": stream, "ts": "2026-10-25T11:00:00Z", "label": label,
                "author": author, "text": "a message", "raw": {"author_type": kind}}})
            .to_string(),
        );
        records.push('\n');
        new_messages.push(serde_json::json!({"pointer": pointer, "label": label,
            "ts": "2026-10-25T11:00:00Z", "author": author, "is_reply": false, "thread": null,
            "excerpt": "a message", "matches": []}));
    }
    fs::write(dir.join("records.jsonl"), records)?;
    fs::write(dir.join("rendered.md"), "# window\n")?;
    fs::write(
        dir.join("delta.json"),
        serde_json::json!({"version": 1, "window": id, "window_end": end, "generated_at": end,
            "previous_window": null, "new_messages": new_messages, "unreviewed": [],
            "closed_since_previous": [], "opened_since_previous": []})
        .to_string(),
    )?;
    Ok(())
}

/// `ctx delta` reads a window fetched before the rule through it: the bot's comment and the
/// commit are left out. Control: a tree without `person_login` lists all three.
#[test]
fn ctx_delta_leaves_out_ineligible_messages() -> Result<()> {
    let mut listed = Vec::new();
    for ruled in [true, false] {
        let root = support::scratch(&format!("delta-eligible-{ruled}"))?;
        let tree = root.join("tree");
        fs::create_dir(&tree)?;
        let rule = if ruled {
            "person_login = \"example-person\"\n"
        } else {
            ""
        };
        fs::write(
            tree.join("ctx.toml"),
            format!(
                concat!(
                    "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\n",
                    "kind = \"github\"\n{}"
                ),
                rule
            ),
        )?;
        let data_dir = root.join("data");
        window_before_the_rule(&data_dir, "20261025T120000Z-0000")?;
        let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .args(["--json", "--memory"])
            .arg(&tree)
            .args(["delta", "--window", "20261025T120000Z-0000"])
            .env("CTX_STATE_DIR", root.join("state"))
            .env("CTX_DATA_DIR", &data_dir)
            .env_remove("CTX_EXCLUDE")
            .output()
            .context("running ctx delta")?;
        fs::remove_dir_all(&root)?;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        let envelope: Value = serde_json::from_slice(&output.stdout)?;
        let pointers: Vec<String> = envelope
            .pointer("/data/new_messages")
            .and_then(Value::as_array)
            .context("the delta lists its new messages")?
            .iter()
            .filter_map(|message| message.get("pointer").and_then(Value::as_str))
            .map(str::to_owned)
            .collect();
        listed.push(pointers);
    }
    assert_eq!(
        listed,
        vec![
            vec!["github:example-org/tasks#7/comment/11".to_owned()],
            vec![
                "github:example-org/tasks#7/comment/11".to_owned(),
                "github:example-org/tasks#7/comment/12".to_owned(),
                "github:example-org/tasks@d56570d".to_owned(),
            ],
        ]
    );
    Ok(())
}
