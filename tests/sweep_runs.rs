mod support;

use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new(label: &str, runs: Vec<Value>) -> Result<Self> {
        let root = support::scratch(label)?;
        fs::write(
            root.join("runs.json"),
            serde_json::to_vec(&Value::from(runs))?,
        )?;
        support::write_executable(
            &root.join("gh"),
            r#"#!/bin/sh
set -eu
case "$1 $2" in
  'run list')
    [ "$*" = 'run list --repo example/tree --workflow sweep.yml --branch main --created 2026-12-12..2026-12-13 --limit 1000 --json databaseId,createdAt,headSha,conclusion,status' ] || exit 64
    cat "$FAKE_ROOT/runs.json" ;;
  'run view')
    [ "$4 $5 $6" = '--repo example/tree --log-failed' ] || exit 64
    cat "$FAKE_ROOT/log-$3" ;;
  *) exit 64 ;;
esac
"#,
        )?;
        Ok(Self { root })
    }

    fn log(&self, id: u32, text: &str) -> Result<()> {
        fs::write(self.root.join(format!("log-{id}")), text)?;
        Ok(())
    }

    fn real_log(&self, orphan: bool) -> Result<String> {
        let tree = self.root.join("tree");
        fs::create_dir_all(&tree)?;
        fs::write(tree.join("ctx.toml"), "version = 1\nid = \"test\"\n")?;
        fs::write(tree.join("rules.md"), "---\ntype: rules\n---\n[[index]]\n")?;
        fs::write(
            tree.join("index.md"),
            "---\ntype: index\n---\n[[missing]]\n",
        )?;
        if orphan {
            fs::write(tree.join("orphan.md"), "---\ntype: note\n---\nOrphan.\n")?;
        }
        let output = Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(&tree)
            .arg("sweep")
            .env_remove("CTX_SERVER")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_IMPERSONATE_SA")
            .output()?;
        assert_eq!(output.status.code(), Some(1));
        let text = String::from_utf8(output.stdout)?;
        assert!(text.contains("GAPS — links with no file"), "{text}");
        if orphan {
            assert!(
                text.contains("ORPHANS — no document links here (1)"),
                "{text}"
            );
        } else {
            assert!(!text.contains("ORPHANS"), "{text}");
        }
        let mut log = String::new();
        for line in text.lines() {
            writeln!(
                log,
                "sweep\tRun sweep\t2026-12-12T00:00:00.0000000Z \u{1b}[1m{line}\u{1b}[0m"
            )?;
        }
        Ok(log)
    }

    fn run(&self) -> Result<Output> {
        Command::new("bash")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/sweep-runs"))
            .args([
                "--repo",
                "example/tree",
                "--workflow",
                "sweep.yml",
                "--branch",
                "main",
                "--from",
                "2026-12-12T00:00:00Z",
                "--to",
                "2026-12-13T00:00:00Z",
            ])
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.root.display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("FAKE_ROOT", &self.root)
            .output()
            .context("running sweep-runs")
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn run(id: u32, time: &str, conclusion: &str, status: &str) -> Value {
    json!({"databaseId": id, "createdAt": time, "headSha": "1234567890abcdef", "conclusion": conclusion, "status": status})
}

fn failed(id: u32) -> Value {
    run(id, "2026-12-12T12:00:00Z", "failure", "completed")
}
fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn a_window_with_one_orphan_run_exits_1_and_names_its_paths() -> Result<()> {
    let rig = Rig::new("sweep-orphan", vec![failed(1)])?;
    rig.log(1, &rig.real_log(true)?)?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("run 1 2026-12-12T12:00:00Z 12345678 red-orphans 1: orphan.md"),
        "{text}"
    );
    assert!(
        text.contains("runs 1, passed 0, red-orphans 1, red-other 0"),
        "{text}"
    );
    Ok(())
}

#[test]
fn a_window_of_passed_runs_exits_0() -> Result<()> {
    let rig = Rig::new(
        "sweep-passed",
        vec![run(1, "2026-12-12T12:00:00Z", "success", "completed")],
    )?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("runs 1, passed 1, red-orphans 0"), "{text}");
    Ok(())
}

#[test]
fn an_empty_window_is_unknown_not_clean() -> Result<()> {
    let rig = Rig::new("sweep-empty", vec![])?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("UNKNOWN: no run in the window"), "{text}");
    assert!(!text.contains("red-orphans 0"), "{text}");
    Ok(())
}

#[test]
fn an_unreadable_log_is_unknown() -> Result<()> {
    let rig = Rig::new("sweep-unread", vec![failed(7)])?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("unread 1"), "{text}");
    assert!(text.contains("UNKNOWN: 1 logs could not be read"), "{text}");
    Ok(())
}

#[test]
fn a_gap_only_run_is_red_other() -> Result<()> {
    let rig = Rig::new("sweep-gap", vec![failed(9)])?;
    rig.log(9, &rig.real_log(false)?)?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("red-other 1"), "{text}");
    Ok(())
}

#[test]
fn a_failed_download_is_red_no_sweep_and_exits_0() -> Result<()> {
    let rig = Rig::new("sweep-download", vec![failed(11)])?;
    rig.log(11, "download failed\n")?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("red-no-sweep 1"), "{text}");
    Ok(())
}

#[test]
fn runs_outside_the_window_are_not_counted() -> Result<()> {
    let rig = Rig::new(
        "sweep-bounds",
        vec![
            run(1, "2026-12-11T23:59:59Z", "failure", "completed"),
            run(2, "2026-12-12T00:00:00Z", "success", "completed"),
            run(3, "2026-12-13T00:00:00Z", "failure", "completed"),
        ],
    )?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(text.contains("runs 1, passed 1, red-orphans 0"), "{text}");
    Ok(())
}

#[test]
fn a_full_list_is_unknown_even_if_all_runs_pass() -> Result<()> {
    let rig = Rig::new(
        "sweep-limit",
        (1..=1000)
            .map(|id| run(id, "2026-12-12T12:00:00Z", "success", "completed"))
            .collect(),
    )?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(
        text.contains("UNKNOWN: the list may be cut at 1000 runs"),
        "{text}"
    );
    Ok(())
}

#[test]
fn unfinished_and_cancelled_runs_are_counted_separately() -> Result<()> {
    let rig = Rig::new(
        "sweep-unfinished",
        vec![
            run(1, "2026-12-12T12:00:00Z", "", "in_progress"),
            run(2, "2026-12-12T12:00:00Z", "cancelled", "completed"),
            run(3, "2026-12-12T12:00:00Z", "skipped", "completed"),
        ],
    )?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(0), "{text}");
    assert!(
        text.contains("not-run 2, not-finished 1, unread 0"),
        "{text}"
    );
    Ok(())
}

#[test]
fn a_completed_run_with_no_conclusion_is_unknown() -> Result<()> {
    let rig = Rig::new(
        "sweep-no-conclusion",
        vec![run(1, "2026-12-12T12:00:00Z", "", "completed")],
    )?;
    let output = rig.run()?;
    let text = text(&output);
    assert_eq!(output.status.code(), Some(2), "{text}");
    assert!(text.contains("unread 1"), "{text}");
    Ok(())
}
