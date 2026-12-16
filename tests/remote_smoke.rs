mod support;

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use support::{fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

#[test]
fn the_write_smoke_passes_against_a_server_that_refuses_orphans() -> Result<()> {
    let tree = fixture_clone("remote-smoke")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let server = Server::start(
        &tree,
        &[
            "--local-listen",
            "127.0.0.1:0",
            "--local-caller",
            "Ada Example <ada@example.com>",
            "--pull-interval",
            "3600",
        ],
    )?;
    let output = Command::new("sh")
        .args(["scripts/remote-smoke.sh", "--write"])
        .env("CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
        .env("CTX_SERVER", format!("http://{}", server.local_address()?))
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("GCE_METADATA_HOST")
        .env_remove("CTX_IAM_CREDENTIALS_URL")
        .env_remove("CTX_SESSION")
        .env_remove("OMP_SESSION_ID")
        .env_remove("PI_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("HTTP_PROXY")
        .env_remove("http_proxy")
        .env_remove("HTTPS_PROXY")
        .env_remove("https_proxy")
        .env_remove("ALL_PROXY")
        .env_remove("all_proxy")
        .env_remove("NO_PROXY")
        .env_remove("no_proxy")
        .output()?;
    let files = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let commits = git(&bare, &["rev-list", "--reverse", &format!("{start}..main")])?;
    let paths: Result<Vec<Vec<String>>> = commits
        .lines()
        .map(|commit| {
            git(&bare, &["show", "--format=", "--name-only", commit])
                .map(|files| files.lines().map(str::to_owned).collect())
        })
        .collect();
    drop(server);
    remove_fixture(&tree)?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("write round trip finished"), "{stdout}");
    assert!(stdout.contains("refused smoke/remote-"), "{stdout}");
    assert!(
        stdout.contains("orphan — no page links to smoke/remote-"),
        "{stdout}"
    );
    assert!(
        stdout.contains("gap — "),
        "the lone removal was not refused: {stdout}"
    );
    assert!(
        !files.lines().any(|path| path.starts_with("smoke/")),
        "{files}"
    );
    let paths = paths?;
    assert_eq!(paths.len(), 3, "{paths:?}");
    let first = paths.first().context("pair commit")?;
    assert_eq!(first.len(), 2, "{first:?}");
    let primary = first
        .iter()
        .find(|path| {
            path.starts_with("smoke/remote-")
                && std::path::Path::new(path)
                    .extension()
                    .is_some_and(|ext| ext == "md")
                && !path.ends_with("-pair.md")
        })
        .context("primary smoke record")?;
    let stem = primary
        .strip_suffix(".md")
        .context("primary markdown suffix")?;
    let pair = format!("{stem}-pair.md");
    assert_eq!(first, &[pair.clone(), primary.clone()]);
    assert_eq!(paths.get(1), Some(&vec![primary.clone()]));
    // The pair links only itself, so it goes in one change: one commit removes both.
    assert_eq!(paths.get(2), Some(&vec![pair, primary.clone()]));
    Ok(())
}
#[test]
fn the_write_smoke_fails_when_a_lone_put_lands_and_removes_it() -> anyhow::Result<()> {
    let root = support::scratch("remote-smoke-cleanup")?;
    let fake = root.join("ctx");
    support::write_executable(
        &fake,
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$CALL_LOG"
if [ "$1" = record ] && [ "$2" = show ] && [ "$SHOW_EXISTS" = no ]; then exit 1; fi
if [ "$1" = record ] && [ "$2" = rm ] && [ "$FAIL_REMOVE" = yes ]; then exit 3; fi
exit 0
"#,
    )?;
    for (show_exists, fail_remove) in [("yes", "no"), ("no", "no"), ("yes", "yes")] {
        let log = root.join(format!("calls-{show_exists}-{fail_remove}"));
        let output = std::process::Command::new("scripts/remote-smoke.sh")
            .arg("--write")
            .env("CTX_BIN", &fake)
            .env("CTX_SERVER", "https://example.run.app")
            .env("CALL_LOG", &log)
            .env("SHOW_EXISTS", show_exists)
            .env("FAIL_REMOVE", fail_remove)
            .output()?;
        let stderr = String::from_utf8(output.stderr)?;
        let calls = std::fs::read_to_string(&log)?;
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(stderr.contains("was not refused as orphan"), "{stderr}");
        let put = calls
            .lines()
            .position(|line| line.starts_with("record put smoke/remote-"))
            .context("lone put")?;
        let removal = calls.lines().position(|line| {
            line.starts_with("record rm smoke/remote-") && line.ends_with("-lone.md")
        });
        if show_exists == "yes" {
            assert!(removal.is_some_and(|position| position > put), "{calls}");
            if fail_remove == "yes" {
                assert!(
                    stderr.contains("could not remove smoke/remote-"),
                    "{stderr}"
                );
                assert!(!stderr.contains("removed smoke/remote-"), "{stderr}");
            } else {
                assert!(stderr.contains("removed smoke/remote-"), "{stderr}");
            }
        } else {
            assert!(
                !calls
                    .lines()
                    .any(|line| line == "record rm" || line.starts_with("record rm ")),
                "{calls}"
            );
        }
    }
    support::remove_scratch(&root)?;
    Ok(())
}

/// A stand-in for ctx that only appends the arguments of each call to `$CALL_LOG`.
const LOGGING_CTX: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$CALL_LOG"
"#;

/// Runs the smoke script with `fake` as ctx, against `server` or with `CTX_SERVER` unset.
fn smoke_with_stand_in(
    fake: &Path,
    log: &Path,
    args: &[&str],
    server: Option<&str>,
) -> Result<Output> {
    let mut command = Command::new("scripts/remote-smoke.sh");
    command.args(args).env("CTX_BIN", fake).env("CALL_LOG", log);
    match server {
        Some(server) => command.env("CTX_SERVER", server),
        None => command.env_remove("CTX_SERVER"),
    };
    Ok(command.output()?)
}

/// The calls a read-only run with `args` makes to the stand-in. It shows the stand-in logs
/// every call the script makes, so an absent log after another run means ctx never ran.
fn read_only_calls(fake: &Path, log: &Path, args: &[&str]) -> Result<String> {
    let output = smoke_with_stand_in(fake, log, args, Some("https://example.run.app"))?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(output.status.success(), "{stderr}");
    Ok(std::fs::read_to_string(log)?)
}

#[test]
fn help_prints_the_usage_and_runs_nothing() -> Result<()> {
    let root = support::scratch("remote-smoke-help")?;
    let fake = root.join("ctx");
    support::write_executable(&fake, LOGGING_CTX)?;
    assert_eq!(
        read_only_calls(&fake, &root.join("calls-control"), &[])?,
        "protocol\nrules\nsearch renewal\npending\n"
    );
    let cases: [&[&str]; 4] = [
        &["--help"],
        &["-h"],
        &["--write", "--help"],
        &["renewal", "-h"],
    ];
    for (case, args) in cases.into_iter().enumerate() {
        for server in [Some("https://example.run.app"), None] {
            let log = root.join(format!("calls-{case}-{}", server.is_some()));
            let output = smoke_with_stand_in(&fake, &log, args, server)?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            let context = format!("{args:?} with CTX_SERVER {server:?}\n{stdout}\n{stderr}");
            assert_eq!(output.status.code(), Some(0), "{context}");
            assert!(stdout.starts_with("Usage: "), "{context}");
            assert!(stdout.contains("--write"), "{context}");
            assert!(stderr.is_empty(), "{context}");
            assert!(
                !log.exists(),
                "{context}\nctx ran:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
    }
    support::remove_scratch(&root)?;
    Ok(())
}

#[test]
fn a_bad_argument_exits_2_with_the_usage_and_runs_nothing() -> Result<()> {
    let root = support::scratch("remote-smoke-bad-argument")?;
    let fake = root.join("ctx");
    support::write_executable(&fake, LOGGING_CTX)?;
    assert_eq!(
        read_only_calls(&fake, &root.join("calls-control"), &["probe"])?,
        "protocol\nrules\nsearch probe\npending\n"
    );
    let cases: [(&[&str], &str); 5] = [
        (&["--bogus"], "remote-smoke: unknown option --bogus"),
        (&["-x"], "remote-smoke: unknown option -x"),
        (
            &["--write", "--bogus"],
            "remote-smoke: unknown option --bogus",
        ),
        (
            &["renewal", "--bogus"],
            "remote-smoke: unknown option --bogus",
        ),
        (
            &["renewal", "probe"],
            "remote-smoke: more than one query: renewal, probe",
        ),
    ];
    for (case, (args, error)) in cases.into_iter().enumerate() {
        for server in [Some("https://example.run.app"), None] {
            let log = root.join(format!("calls-{case}-{}", server.is_some()));
            let output = smoke_with_stand_in(&fake, &log, args, server)?;
            let stdout = String::from_utf8(output.stdout)?;
            let stderr = String::from_utf8(output.stderr)?;
            let context = format!("{args:?} with CTX_SERVER {server:?}\n{stdout}\n{stderr}");
            assert_eq!(output.status.code(), Some(2), "{context}");
            assert!(stdout.is_empty(), "{context}");
            assert!(
                stderr.starts_with(&format!("{error}\nUsage: ")),
                "{context}"
            );
            assert!(stderr.contains("--write"), "{context}");
            assert!(
                !log.exists(),
                "{context}\nctx ran:\n{}",
                std::fs::read_to_string(&log).unwrap_or_default()
            );
        }
    }
    support::remove_scratch(&root)?;
    Ok(())
}

#[test]
fn write_after_the_query_runs_the_write_round_trip() -> Result<()> {
    let root = support::scratch("remote-smoke-write-after-query")?;
    let fake = root.join("ctx");
    support::write_executable(&fake, LOGGING_CTX)?;
    let log = root.join("calls");
    let output = smoke_with_stand_in(
        &fake,
        &log,
        &["probe", "--write"],
        Some("https://example.run.app"),
    )?;
    let stderr = String::from_utf8(output.stderr)?;
    let calls = std::fs::read_to_string(&log)?;
    // The stand-in accepts every put, so the run stops at the lone put that must be refused.
    assert_eq!(output.status.code(), Some(1), "{stderr}\n{calls}");
    assert!(stderr.contains("was not refused as orphan"), "{stderr}");
    assert!(calls.lines().any(|line| line == "search probe"), "{calls}");
    assert!(
        calls
            .lines()
            .any(|line| line.starts_with("record put smoke/remote-")),
        "{calls}"
    );
    support::remove_scratch(&root)?;
    Ok(())
}
