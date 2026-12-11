use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, repo, scratch, write_executable};

struct Rig {
    root: PathBuf,
}

impl Rig {
    fn new() -> Result<Self> {
        Ok(Self {
            root: scratch("replay-probe")?,
        })
    }

    fn copy_fixture(&self) -> Result<()> {
        let out = Command::new("cp")
            .arg("-R")
            .arg(repo().join("probes/replay/tree"))
            .arg(self.root.join("tree"))
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let out = Command::new("cp")
            .arg("-R")
            .arg(repo().join("probes/replay/data"))
            .arg(self.root.join("data"))
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(())
    }

    fn ctx(&self, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(self.root.join("tree"))
            .args(args)
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("CTX_STATE_DIR", self.root.join("state"))
            .env_remove("CTX_SERVER")
            .env_remove("CTX_SERVER_AUDIENCE")
            .env_remove("CTX_IMPERSONATE_SA")
            .env_remove("CTX_MEMORY_REMOTE")
            .output()?)
    }

    fn check(&self) -> Result<Output> {
        Ok(Command::new("sh")
            .arg(repo().join("probes/replay/check.sh"))
            .arg(self.root.join("out"))
            .arg(self.root.join("expect.txt"))
            .output()?)
    }

    fn write_outputs(&self, meeting: &str, decision_changed: &str, commits: i32) -> Result<()> {
        let out = self.root.join("out");
        std::fs::create_dir_all(&out)?;
        std::fs::write(self.root.join("expect.txt"), concat!(
            "questions/which-proofs-team-b-takes.md\tanswered\techo:C0EXAMPLE01/101\tsettled\n",
            "questions/permission-for-snapshot-use.md\tanswered|closed\techo:C0EXAMPLE02/300\tsettled\n",
            "meetings/2026-11-06-walkthrough.md\tunconfirmed\t-\tsettled\n",
            "metrics/daily-spend-2026-11-11.md\tsuperseded\techo:C0EXAMPLE03/600\tsettled\n",
            "metrics/daily-spend-2026-11-12.md\tcurrent\t-\tunchanged\n",
            "decisions/use-one-region.md\tdecided\t-\tunchanged\n"
        ))?;
        std::fs::write(out.join("records.tsv"), format!(concat!(
            "path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_W\tchanged_B\tchanged_C\n",
            "questions/which-proofs-team-b-takes.md\topen\t-\tanswered\tanswered\t-\ty\tn\n",
            "questions/permission-for-snapshot-use.md\topen\t-\tclosed\tclosed\t-\ty\tn\n",
            "meetings/2026-11-06-walkthrough.md\tscheduled\t-\t{}\t{}\t-\ty\tn\n",
            "metrics/daily-spend-2026-11-11.md\tcurrent\t-\tsuperseded\tsuperseded\t-\ty\tn\n",
            "metrics/daily-spend-2026-11-12.md\tcurrent\t-\tcurrent\tcurrent\t-\tn\tn\n",
            "decisions/use-one-region.md\tdecided\t-\tdecided\tdecided\t-\t{}\tn\n"
        ), meeting, meeting, decision_changed))?;
        std::fs::write(out.join("c3.tsv"), concat!(
            "record\ttype\tstatus_base\tstatus_W\tchanged_W\tsettled_status_W\tcites_settling_W\tcontrol\tstatus_B\tchanged_B\tsettled_status_B\tcites_settling_B\treview_B\tstatus_C\tchanged_C\ttreatment\n",
            "questions/which-proofs-team-b-takes.md\tquestion\topen\t-\t-\t-\t-\tnot-run\tanswered\ty\ty\talready\t-\tanswered\tn\tcandidate\n",
            "questions/permission-for-snapshot-use.md\tquestion\topen\t-\t-\t-\t-\tnot-run\tclosed\ty\ty\tadded\t-\tclosed\tn\tcandidate\n",
            "meetings/2026-11-06-walkthrough.md\tmeeting\tscheduled\t-\t-\t-\t-\tnot-run\tunconfirmed\ty\ty\tn\t-\tunconfirmed\tn\tcandidate\n",
            "metrics/daily-spend-2026-11-11.md\tmetric\tcurrent\t-\t-\t-\t-\tnot-run\tsuperseded\ty\ty\tadded\t-\tsuperseded\tn\tcandidate\n"
        ))?;
        std::fs::write(
            out.join("summary.json"),
            serde_json::to_vec(&json!({
                "second_run_commits": commits,
                "runs": {"A": {"commits_unexplained": 0}, "B": {"commits_unexplained": 0}, "C": {"commits_unexplained": 0}}
            }))?,
        )?;
        Ok(())
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.root);
    }
}

fn ok(out: &Output) -> Result<()> {
    ensure!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn data(out: &Output) -> Result<Value> {
    ok(out)?;
    let value: Value = serde_json::from_slice(&out.stdout)?;
    value.get("data").cloned().context("command data")
}

#[test]
fn the_replay_probe_fixture_is_a_clean_tree() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    ok(&rig.ctx(&["sweep"])?)?;
    let verified = rig.ctx(&["cite", "verify"])?;
    ok(&verified)?;
    assert!(String::from_utf8_lossy(&verified.stdout).contains("checked 7"));
    Ok(())
}

#[test]
fn the_probe_citation_check_rejects_an_incorrect_quote() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let path = rig.root.join("tree/decisions/use-one-region.md");
    let text = std::fs::read_to_string(&path)?;
    std::fs::write(
        &path,
        text.replace(
            "Decision: all builds stay in one region.",
            "Decision: all builds stay in two regions.",
        ),
    )?;
    let out = rig.ctx(&["cite", "verify"])?;
    assert_eq!(out.status.code(), Some(1));
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(said.contains("decisions/use-one-region.md"), "{said}");
    Ok(())
}

#[test]
fn the_replay_probe_threads_hold_each_cases_messages() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let meeting = data(&rig.ctx(&["thread", "--json", "echo:meet/400"])?)?;
    assert_eq!(
        meeting.pointer("/threads/0/thread_key"),
        Some(&json!("echo:meet/400"))
    );
    assert_eq!(
        meeting.pointer("/threads/0/stored_messages"),
        Some(&json!(2))
    );
    assert_eq!(
        meeting.pointer("/threads/0/streams"),
        Some(&json!(["meet"]))
    );
    let other = data(&rig.ctx(&["thread", "--json", "echo:C0EXAMPLE02/300"])?)?;
    assert_eq!(
        other.pointer("/threads/0/thread_key"),
        Some(&json!("echo:C0EXAMPLE02/300"))
    );
    assert_eq!(other.pointer("/threads/0/records"), Some(&json!([])));
    Ok(())
}

#[test]
fn probe_check_passes_the_expected_outcomes() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    let out = rig.check()?;
    ok(&out)?;
    assert!(String::from_utf8_lossy(&out.stdout).contains("replay-probe: PASS"));
    Ok(())
}

#[test]
fn probe_check_fails_a_case_whose_status_did_not_move() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("scheduled", "n", 0)?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("meetings/2026-11-06-walkthrough.md FAIL")
    );
    Ok(())
}

#[test]
fn probe_check_fails_when_the_unchanged_record_changed() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "y", 0)?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("decisions/use-one-region.md FAIL"));
    Ok(())
}

#[test]
fn probe_check_fails_when_the_second_run_committed() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 1)?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("replay-probe: FAIL"));
    Ok(())
}

#[test]
fn probe_check_fails_when_a_commit_is_unexplained() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    std::fs::write(
        rig.root.join("out/summary.json"),
        serde_json::to_vec(&json!({
            "second_run_commits": 0,
            "runs": {"A": {"commits_unexplained": 0}, "B": {"commits_unexplained": 1}, "C": {"commits_unexplained": 0}}
        }))?,
    )?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("replay-probe: FAIL"));
    Ok(())
}

#[test]
fn probe_check_fails_when_a_settling_citation_is_absent() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    let path = rig.root.join("out/c3.tsv");
    let rows = std::fs::read_to_string(&path)?;
    std::fs::write(path, rows.replacen("\ty\talready\t", "\ty\tn\t", 1))?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/which-proofs-team-b-takes.md FAIL"));
    Ok(())
}

#[test]
fn probe_check_fails_when_unexplained_counts_are_missing() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    std::fs::write(
        rig.root.join("out/summary.json"),
        serde_json::to_vec(&json!({
            "second_run_commits": 0, "runs": {"A": {}, "B": {}, "C": {}}
        }))?,
    )?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("replay-probe: FAIL"));
    Ok(())
}

#[test]
fn probe_check_rejects_empty_expectations() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    std::fs::write(rig.root.join("expect.txt"), "")?;
    let out = rig.check()?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("replay-probe: FAIL"));
    Ok(())
}

#[test]
fn probe_command_rejects_missing_arguments() -> Result<()> {
    let out = Command::new("sh")
        .arg(repo().join("scripts/replay-probe"))
        .env_remove("CTX_MODEL_BASE_URL")
        .env_remove("ANTHROPIC_API_KEY")
        .output()?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    Ok(())
}

#[test]
fn probe_command_rejects_missing_model_environment() -> Result<()> {
    let rig = Rig::new()?;
    for missing in ["CTX_MODEL_BASE_URL", "ANTHROPIC_API_KEY"] {
        let out = Command::new("sh")
            .arg(repo().join("scripts/replay-probe"))
            .arg("--skills")
            .arg(repo().join("skills"))
            .arg("--out")
            .arg(&rig.root)
            .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
            .env("ANTHROPIC_API_KEY", "not-a-key")
            .env_remove(missing)
            .output()?;
        assert_eq!(out.status.code(), Some(2), "{missing}");
        assert!(String::from_utf8_lossy(&out.stderr).contains(missing));
    }
    Ok(())
}

#[test]
fn probe_command_reports_the_container_it_starts() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n",
    )?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    let out = Command::new("sh")
        .arg(repo().join("scripts/replay-probe"))
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(&rig.root)
        .env("PATH", path)
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .output()?;
    ok(&out)?;
    let stdout = String::from_utf8(out.stdout)?;
    let name = stdout
        .lines()
        .find_map(|line| line.strip_prefix("replay-probe: container "))
        .context("container name")?;
    assert!(name.starts_with("ctx-replay-probe-"), "{name}");
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert!(
        calls
            .lines()
            .any(|line| line.starts_with("run ") && line.contains(&format!("--name {name} "))),
        "{calls}"
    );
    Ok(())
}
