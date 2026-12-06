//! C1's check: `ctx eligible --check` judges stored windows against the eligibility rule and a
//! list of expectations, and `scripts/eligibility-check` runs it on a copy of a data directory.

#[path = "support/mod.rs"]
mod support;

#[path = "eligibility_check/readiness.rs"]
mod readiness;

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

    /// `ctx eligible --from WINDOW --check` and `arguments` on the share itself.
    fn check(&self, arguments: &[&str]) -> Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(self.path("tree"))
            .args(["eligible", "--from", WINDOW, "--check"])
            .args(arguments)
            .env("CTX_DATA_DIR", self.path("share"))
            .env("CTX_STATE_DIR", self.path("state"))
            .env_remove("CTX_EXCLUDE")
            .output()
            .context("running ctx eligible --check")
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
    let records = fixture
        .path("share/windows")
        .join(WINDOW)
        .join("records.jsonl");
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

#[test]
fn a_delta_pointer_without_a_record_is_unknown_and_pending_refuses_it() -> Result<()> {
    let fixture = Fixture::new("missing-record", true)?;
    let path = fixture
        .path("share/windows")
        .join(WINDOW)
        .join("records.jsonl");
    let records = std::fs::read_to_string(&path)?;
    std::fs::write(
        &path,
        records
            .lines()
            .filter(|line| !line.contains(PERSON_COMMENT))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n",
    )?;
    let command = |args: &[&str]| -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(fixture.path("tree"))
            .args(args)
            .env("CTX_DATA_DIR", fixture.path("share"))
            .env("CTX_STATE_DIR", fixture.path("state"))
            .env_remove("CTX_EXCLUDE")
            .output()?)
    };
    let rows = command(&["--json", "eligible", "--window", WINDOW])?;
    let answer: Value = serde_json::from_slice(&rows.stdout)?;
    let missing = answer
        .pointer("/data/windows/0/messages")
        .and_then(Value::as_array)
        .context("eligible rows")?
        .iter()
        .find(|row| row["pointer"] == PERSON_COMMENT)
        .context("missing pointer row")?;
    assert_eq!(missing["verdict"], "unknown");
    assert_eq!(missing["reason"], "missing-record");
    let checked = fixture.check(&[])?;
    assert_eq!(checked.status.code(), Some(1), "{}", stdout(&checked));
    assert!(
        stdout(&checked).starts_with("UNKNOWN:"),
        "{}",
        stdout(&checked)
    );
    let pending = command(&["pending"])?;
    assert!(!pending.status.success(), "{}", stdout(&pending));
    assert!(
        format!(
            "{}{}",
            stdout(&pending),
            String::from_utf8_lossy(&pending.stderr)
        )
        .contains(PERSON_COMMENT),
        "{pending:?}"
    );
    Ok(())
}

#[test]
fn writing_a_delta_prints_only_eligible_messages_but_stores_every_message() -> Result<()> {
    let fixture = Fixture::new("delta-write-filter", false)?;
    let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
        .arg("--memory")
        .arg(fixture.path("tree"))
        .args([
            "--json",
            "--content-net",
            "delta",
            "--window",
            WINDOW,
            "--write",
        ])
        .env("CTX_DATA_DIR", fixture.path("share"))
        .env("CTX_STATE_DIR", fixture.path("state"))
        .env_remove("CTX_EXCLUDE")
        .output()?;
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
    let stored: Value = serde_json::from_slice(&std::fs::read(
        fixture
            .path("share/windows")
            .join(WINDOW)
            .join("delta.json"),
    )?)?;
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

#[derive(Clone, Copy, Debug)]
enum FillFacts {
    Complete,
    Budget,
    Unanswered,
    RestBudget,
    Incomplete,
    ThrottledListing,
    UnidentifiedRepository,
    UnreadWatch,
    /// Code-owner requests on a base branch whose rules cannot be read.
    BranchRules,
    /// Code-owner requests whose head lacks the required check, and whose commit statuses
    /// GitHub does not answer.
    RequiredStatuses,
    /// Code-owner requests whose head GitHub answers is not the pull request's head.
    NoHeadFacts,
    /// Requests to the person that no timeline event asked for.
    NoRequestEvent,
    /// An issues listing that leaves the installation's rate limit under the floor.
    RateLimit,
    /// An issues listing GitHub refuses to protect its rate limit.
    Throttled,
}

impl FillFacts {
    /// Whether the fill reads the heads of code-owner requests, a second fact query.
    const fn reads_heads(self) -> bool {
        matches!(self, Self::RequiredStatuses | Self::NoHeadFacts)
    }
}

/// The head of every pull request a real fill reads.
const FILL_HEAD: &str = "1111111111111111111111111111111111111111";

/// The head GitHub answers for a pull request at `oid`, whose one check, `check`, passed.
fn fill_head(oid: &str, check: &str, at: &str) -> Value {
    let page = json!({"hasNextPage": false, "hasPreviousPage": false});
    json!({
        "headRefOid": oid,
        "latestOpinionatedReviews": {"pageInfo": page, "nodes": []},
        "commits": {"nodes": [{"commit": {"oid": oid, "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": false, "endCursor": null},
            "nodes": [{"__typename": "CheckRun", "name": check, "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": at, "isRequired": true}],
        }}}}]},
    })
}

fn real_github_fill(facts: FillFacts) -> Result<(Fixture, Output)> {
    let fixture = Fixture::new("real-github-fill", true)?;
    let budget = if matches!(facts, FillFacts::Unanswered) || facts.reads_heads() {
        60
    } else {
        1
    };
    let rest_budget = if matches!(facts, FillFacts::RestBudget) {
        1
    } else {
        600
    };
    let installations: &[u64] = if matches!(facts, FillFacts::ThrottledListing) {
        &[1_000_002, 1_000_003]
    } else {
        &[1_000_002]
    };
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}installations = {installations:?}\nfacts_query_budget = {budget}\nrequest_budget = {rest_budget}\n",
            config()
        ),
    )?;
    let api = support::fake_http::FakeHttp::start()?;
    fill_listing(&api, installations, facts)?;
    if matches!(facts, FillFacts::UnreadWatch) {
        std::fs::create_dir_all(fixture.path("share/sources/github"))?;
        fixture.write("share/sources/github/watch.json", "{unreadable")?;
    }
    fill_issues(&api, facts)?;
    fill_facts(&api, facts)?;
    let end = if matches!(facts, FillFacts::Budget | FillFacts::Unanswered) {
        11
    } else {
        10
    };
    let mut seed = String::new();
    for number in 1..=end {
        writeln!(seed, "github:example-org/tasks#{number}")?;
    }
    let seed = fixture.write("seed.txt", &seed)?;
    let seed_text = seed.display().to_string();
    let fill = ["--fill-runs", "1"];
    let seeded = ["--fill-runs", "1", "--seed", seed_text.as_str()];
    let arguments = if matches!(facts, FillFacts::UnreadWatch) {
        fill.as_slice()
    } else {
        seeded.as_slice()
    };
    let output = fixture
        .driver_command(Path::new(env!("CARGO_BIN_EXE_ctx")), arguments, None)
        .env("CTX_GITHUB_API", api.url(""))
        .env(
            "CTX_CREDENTIAL_GITHUB_APP",
            support::fake_github::FakeGithub::app_credential(),
        )
        .env_remove("CTX_SECRET_GITHUB_APP")
        .env_remove("CTX_CREDENTIAL_GITHUB_APP_FILE")
        .env_remove("CTX_SECRET_GITHUB_TOKENS")
        .output()?;
    let expected = usize::from(!matches!(facts, FillFacts::UnreadWatch));
    assert_eq!(
        api.hits("/app/installations/1000002/access_tokens")?,
        expected,
        "{facts:?}"
    );
    assert_eq!(
        api.hits("/graphql")?,
        if matches!(facts, FillFacts::Unanswered) || facts.reads_heads() {
            2
        } else {
            expected
        },
        "{facts:?}"
    );
    Ok((fixture, output))
}

#[test]
fn the_real_cli_fact_budget_warning_makes_the_driver_unknown() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Budget)?;
    let fill = std::fs::read_to_string(fixture.path("out/fill-1.json"))?;
    assert!(fill.contains("GraphQL fact budget ran out"), "{fill}");
    assert!(!std::fs::read_to_string(fixture.path("out/fill-1.log"))?
        .contains("GraphQL fact budget ran out"));
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unanswered_fact_warning_makes_the_driver_unknown() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Unanswered)?;
    let fill = std::fs::read_to_string(fixture.path("out/fill-1.json"))?;
    assert!(fill.contains("did not answer the facts"), "{fill}");
    assert!(!std::fs::read_to_string(fixture.path("out/fill-1.log"))?
        .contains("did not answer the facts"));
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_complete_fact_fill_passes_the_driver() -> Result<()> {
    let (_, output) = real_github_fill(FillFacts::Complete)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    Ok(())
}

/// When a fill's items changed: an hour ago.
fn fill_time() -> String {
    (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339()
}

/// The issues listing of a fill: empty, or one issue that leaves the rate limit under the
/// floor, or a refusal to protect the rate limit.
fn fill_issues(api: &support::fake_http::FakeHttp, facts: FillFacts) -> Result<()> {
    let path = "/repos/example-org/tasks/issues";
    match facts {
        FillFacts::RateLimit => api.json_with_headers(
            path,
            200,
            &[
                ("x-ratelimit-remaining", "1"),
                ("x-ratelimit-resource", "core"),
            ],
            &json!([{"number": 1, "title": "Review the change", "state": "open",
                "user": {"login": "ada", "id": 1, "type": "User"}, "updated_at": fill_time(),
                "html_url": "https://github.com/example-org/tasks/issues/1"}])
            .to_string(),
        ),
        FillFacts::Throttled => api.json(path, 429, r#"{"message":"slow down"}"#),
        _ => api.json(path, 200, "[]"),
    }
}

/// What GitHub's GraphQL API answers a fill: the facts of items 1 to 10, then their heads
/// when the fill reads them, or a refusal when the fill is to leave facts unanswered.
fn fill_facts(api: &support::fake_http::FakeHttp, facts: FillFacts) -> Result<()> {
    let at = fill_time();
    let code_owner =
        matches!(facts, FillFacts::RestBudget | FillFacts::BranchRules) || facts.reads_heads();
    let mut aliases = serde_json::Map::new();
    let mut heads = serde_json::Map::new();
    for index in 0..10 {
        let mut item = fill_item(index + 1, &at, code_owner);
        if index == 0 && matches!(facts, FillFacts::Incomplete) {
            *item
                .pointer_mut("/reviewRequests/pageInfo/hasNextPage")
                .context("request page info")? = json!(true);
        }
        if matches!(facts, FillFacts::NoRequestEvent) {
            *item
                .pointer_mut("/timelineItems/nodes")
                .context("timeline")? = json!([]);
        }
        if facts.reads_heads() {
            *item.get_mut("baseRef").context("base ref")? = json!({"branchProtectionRule": {
                "requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}});
        }
        aliases.insert(format!("i{index}"), item);
        let head = if matches!(facts, FillFacts::RequiredStatuses) {
            fill_head(FILL_HEAD, "lint", &at)
        } else {
            fill_head("2222222222222222222222222222222222222222", "test", &at)
        };
        heads.insert(format!("i{index}"), head);
    }
    api.json(
        "/graphql",
        200,
        &json!({"data": {"repository": aliases}}).to_string(),
    )?;
    if facts.reads_heads() {
        api.then_json(
            "/graphql",
            200,
            &json!({"data": {"repository": heads}}).to_string(),
        )?;
    }
    if matches!(facts, FillFacts::Unanswered) {
        api.then_json(
            "/graphql",
            200,
            &json!({
                "data": null, "errors": [{"type": "FORBIDDEN", "message": "facts unavailable"}],
            })
            .to_string(),
        )?;
    }
    Ok(())
}

fn fill_item(number: u64, at: &str, code_owner: bool) -> Value {
    let reviewer = json!({"__typename": "User", "login": "example-person"});
    json!({
        "__typename": "PullRequest", "number": number, "state": "OPEN",
        "isDraft": false, "title": "Review the change",
        "url": format!("https://github.com/example-org/tasks/pull/{number}"),
        "headRefOid": FILL_HEAD,
        "baseRefName": "main", "baseRef": null, "reviewDecision": "REVIEW_REQUIRED",
        "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": []},
        "reviewRequests": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "asCodeOwner": code_owner, "requestedReviewer": reviewer,
        }]},
        "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "__typename": "ReviewRequestedEvent", "createdAt": at,
            "actor": {"__typename": "User", "login": "ada"}, "requestedReviewer": reviewer,
        }]},
    })
}

#[test]
fn the_real_cli_rest_budget_leaves_counted_unread_facts_and_fails_the_driver() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::RestBudget)?;
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    assert!(log.contains("\"why\":\"incomplete-facts\""), "{log}");
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("10 item(s); reason=rest-budget"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_incomplete_item_leaves_counted_unread_facts_and_fails_the_driver() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Incomplete)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("1 item(s); reason=incomplete-facts"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn an_exhausted_rest_feed_budget_cannot_pass_with_an_unknown_item_count() -> Result<()> {
    let fixture = Fixture::new("rest-feed-gap", true)?;
    let calls = fixture.path("calls.log");
    let fake = fake_ctx(
        &fixture.root,
        &calls,
        &format!(
            "echo 'warning: source github stream github:example-org/tasks: github:example-org/tasks: the run'\"'\"'s request budget ran out; the next fetch continues from the issues after #42'; echo '{}' >&2; echo '{REQUEST_LINE}' >&2",
            unread_line(Some("github:example-org/tasks"), "rest-budget", None, false)
        ),
    )?;
    let output = fixture.driver(&fake, &["--fill-runs", "1"], None)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=rest-budget"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

fn fill_listing(
    api: &support::fake_http::FakeHttp,
    installations: &[u64],
    facts: FillFacts,
) -> Result<()> {
    for installation in installations {
        api.json(
            &format!("/app/installations/{installation}/access_tokens"),
            201,
            &json!({
                "token": "ghs_fixture",
                "expires_at": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            })
            .to_string(),
        )?;
    }
    let mut repositories = vec![json!({
        "id": 1001, "full_name": "example-org/tasks", "default_branch": "main",
    })];
    if matches!(facts, FillFacts::UnidentifiedRepository) {
        repositories.push(json!({
            "full_name": "example-org/unidentified", "default_branch": "main",
        }));
    }
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": repositories.len(), "repositories": repositories,
        })
        .to_string(),
    )?;
    if matches!(facts, FillFacts::ThrottledListing) {
        api.then_json(
            "/installation/repositories",
            429,
            r#"{"message":"slow down"}"#,
        )?;
    }
    Ok(())
}

#[test]
fn the_real_cli_throttled_listing_is_unknown_beside_a_readable_installation() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::ThrottledListing)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=unread-repository-listing"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unidentified_repository_is_unknown_beside_a_readable_repository() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::UnidentifiedRepository)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=missing-repository-id"),
        "{report}"
    );
    assert!(!report.contains("example-org/unidentified"), "{report}");
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unreadable_watch_reports_unknown_without_replacing_the_file() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::UnreadWatch)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        fixture.path("out/report.txt").is_file(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=unread-watch-list"),
        "{report}"
    );
    assert_eq!(
        std::fs::read(fixture.path("work/data/sources/github/watch.json"))?,
        b"{unreadable"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn every_unread_reason_the_real_cli_logs_makes_the_driver_unknown() -> Result<()> {
    let tasks = "github:example-org/tasks";
    for (facts, expected) in [
        (
            FillFacts::Budget,
            format!("{tasks}: 1 item(s); reason=graphql-budget"),
        ),
        (
            FillFacts::Incomplete,
            format!("{tasks}: 1 item(s); reason=incomplete-facts"),
        ),
        (
            FillFacts::UnidentifiedRepository,
            "item count unknown; reason=missing-repository-id".to_owned(),
        ),
        (
            FillFacts::NoHeadFacts,
            format!("{tasks}: 10 item(s); reason=no-head-facts"),
        ),
        (
            FillFacts::NoRequestEvent,
            format!("{tasks}: 10 item(s); reason=no-request-event"),
        ),
        (
            FillFacts::RestBudget,
            format!("{tasks}: 10 item(s); reason=rest-budget"),
        ),
        (
            FillFacts::RateLimit,
            format!("{tasks}: item count unknown; reason=rest-rate-limit"),
        ),
        (
            FillFacts::Throttled,
            format!("{tasks}: item count unknown; reason=rest-throttled"),
        ),
        (
            FillFacts::Unanswered,
            format!("{tasks}: 1 item(s); reason=unanswered-query"),
        ),
        (
            FillFacts::BranchRules,
            format!("{tasks}: 10 item(s); reason=unread-branch-rules"),
        ),
        (
            FillFacts::ThrottledListing,
            "item count unknown; reason=unread-repository-listing".to_owned(),
        ),
        (
            FillFacts::RequiredStatuses,
            format!("{tasks}: 10 item(s); reason=unread-required-statuses"),
        ),
        (
            FillFacts::UnreadWatch,
            "item count unknown; reason=unread-watch-list".to_owned(),
        ),
    ] {
        let (fixture, output) = real_github_fill(facts)?;
        let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
        assert_eq!(output.status.code(), Some(1), "{facts:?}: {report}");
        assert!(report.starts_with("UNKNOWN:"), "{facts:?}: {report}");
        assert!(
            report.lines().any(|line| line == expected),
            "{facts:?}: {report}"
        );
        assert!(!fixture.path("out/rows.jsonl").exists(), "{facts:?}");
    }
    Ok(())
}

#[test]
fn the_fill_decides_by_facts_unread_lines_and_never_by_warning_words() -> Result<()> {
    // Every warning the source words about unread facts, and one worded anew, on both
    // channels, with no facts-unread line: nothing is unread, and the check runs.
    let fixture = Fixture::new("prose-ignored", true)?;
    let prose = fixture.write(
        "prose.txt",
        "warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub facts unread: 2 item(s); reason=graphql-budget; the run's GraphQL fact budget ran out\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: the run's request budget ran out; the next fetch continues from the issues after #42\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: the run's request budget does not cover the rest of its issues; its cursor is held for the next fetch\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub's remaining rate limit is low; its cursor is held for the next fetch\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub refused the request to protect its rate limit; its cursor is held for the next fetch\n\
         warning: source github: GitHub facts unread: item count unknown; reason=unread-watch-list; no item facts are read this run\n\
         warning: source github: some facts were left for later, in words no driver knows\n",
    )?;
    let calls = fixture.path("calls.log");
    let fake = fake_ctx(
        &fixture.root,
        &calls,
        &format!(
            "cat '{}'; cat '{}' >&2; echo '{REQUEST_LINE}' >&2",
            prose.display(),
            prose.display()
        ),
    )?;
    let output = fixture.driver(&fake, &[], None)?;
    let fetches = logged(&calls)?
        .into_iter()
        .filter(|call| call.contains(" fetch "))
        .count();
    assert_eq!(fetches, 1);
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert!(!stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(fixture.path("out/rows.jsonl").exists());

    // Control: a facts-unread line the driver cannot read is unread facts, never retried.
    let fixture = Fixture::new("unreadable-line", true)?;
    let calls = fixture.path("calls.log");
    let fake = fake_ctx(
        &fixture.root,
        &calls,
        &format!(
            "echo '{{\"event\":\"facts-unread\",\"reason\":\"graphql-budget\"}}' >&2; echo '{REQUEST_LINE}' >&2"
        ),
    )?;
    let output = fixture.driver(&fake, &[], None)?;
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert!(
        report.contains("item count unknown; reason=unreadable-facts-unread-line"),
        "{report}"
    );
    assert_eq!(logged(&calls)?.len(), 1);
    assert!(!fixture.path("out/rows.jsonl").exists());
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
