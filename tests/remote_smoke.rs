mod support;

use std::process::Command;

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
        !files.lines().any(|path| path.starts_with("smoke/")),
        "{files}"
    );
    let paths = paths?;
    assert_eq!(paths.len(), 4, "{paths:?}");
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
    assert_eq!(paths.get(2), Some(&vec![primary.clone()]));
    assert_eq!(paths.get(3), Some(&vec![pair]));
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
