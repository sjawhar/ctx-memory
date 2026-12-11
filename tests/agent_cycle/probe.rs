use std::path::{Path, PathBuf};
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
        self.check_with_expect(&self.root.join("expect.txt"))
    }

    fn check_with_expect(&self, expect: &Path) -> Result<Output> {
        Ok(Command::new("sh")
            .arg(repo().join("probes/replay/check.sh"))
            .arg(self.root.join("out"))
            .arg(expect)
            .output()?)
    }

    fn write_outputs(&self, meeting: &str, decision_changed: &str, commits: i32) -> Result<()> {
        let out = self.root.join("out");
        std::fs::create_dir_all(&out)?;
        std::fs::write(self.root.join("expect.txt"), concat!(
            "questions/which-proofs-team-b-takes.md\tanswered\techo:C0EXAMPLE01/101\tsettled\n",
            "questions/permission-for-snapshot-use.md\topen|closed\techo:C0EXAMPLE02/300\tsettled\n",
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

    fn set_p2(&self, status: &str, changed: &str, citation: &str, treatment: &str) -> Result<()> {
        let records = self.root.join("out/records.tsv");
        let text = std::fs::read_to_string(&records)?;
        let before = "questions/permission-for-snapshot-use.md\topen\t-\tclosed\tclosed\t-\ty\tn\n";
        ensure!(text.contains(before), "missing P2 records row");
        let after = format!("questions/permission-for-snapshot-use.md\topen\t-\t{status}\t{status}\t-\t{changed}\tn\n");
        std::fs::write(records, text.replacen(before, &after, 1))?;
        let c3 = self.root.join("out/c3.tsv");
        let text = std::fs::read_to_string(&c3)?;
        let before = "questions/permission-for-snapshot-use.md\tquestion\topen\t-\t-\t-\t-\tnot-run\tclosed\ty\ty\tadded\t-\tclosed\tn\tcandidate\n";
        ensure!(text.contains(before), "missing P2 C3 row");
        let after = format!("questions/permission-for-snapshot-use.md\tquestion\topen\t-\t-\t-\t-\tnot-run\t{status}\t{changed}\tn\t{citation}\t-\t{status}\tn\t{treatment}\n");
        std::fs::write(c3, text.replacen(before, &after, 1))?;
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
fn probe_p2_accepts_an_open_update_with_its_settling_citation() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("open", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    ok(&out)?;
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md PASS"));
    Ok(())
}

#[test]
fn probe_p2_accepts_a_closed_question_with_its_settling_citation() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    ok(&out)?;
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md PASS"));
    Ok(())
}

#[test]
fn probe_p2_rejects_an_answered_status() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("answered", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
    Ok(())
}

#[test]
fn probe_p2_rejects_a_deferred_status() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("deferred", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
    Ok(())
}

#[test]
fn probe_p2_rejects_a_not_found_status() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("not_found", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
    Ok(())
}

#[test]
fn probe_p2_rejects_a_superseded_status() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("superseded", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
    Ok(())
}

#[test]
fn probe_p2_rejects_an_unchanged_open_question() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("open", "n", "n", "fail")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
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
        .arg(rig.root.join("probe-output"))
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

fn run_probe_with_runner(rig: &Rig, runner: Option<&Path>) -> Result<Output> {
    let bin = rig.root.join("runner-test-bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n",
    )?;
    let mut command = Command::new("sh");
    command
        .arg(repo().join("scripts/replay-probe"))
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key");
    if let Some(runner) = runner {
        command.arg("--runner").arg(runner);
    }
    Ok(command.output()?)
}

#[test]
fn replay_probe_uses_the_given_runner_directory() -> Result<()> {
    let rig = Rig::new()?;
    let runner = rig.root.join("runner");
    std::fs::create_dir_all(&runner)?;
    let out = run_probe_with_runner(&rig, Some(&runner))?;
    ok(&out)?;
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert!(
        calls.contains(&format!("runner={}", runner.display())),
        "{calls}"
    );
    assert!(calls.contains("--target with-runner"), "{calls}");
    assert!(String::from_utf8_lossy(&out.stdout).contains(&runner.display().to_string()));
    Ok(())
}

#[test]
fn replay_probe_keeps_the_released_runner_by_default() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_probe_with_runner(&rig, None)?;
    ok(&out)?;
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert!(calls.contains("--target released-runner"), "{calls}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("released runner"));
    assert!(
        calls
            .lines()
            .any(|line| line.starts_with("run ") && line.ends_with(" /probe/run.sh")),
        "{calls}"
    );
    Ok(())
}

fn run_fake_probe(rig: &Rig, docker_script: &str) -> Result<Output> {
    let bin = rig.root.join("fake-bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), docker_script)?;
    let path = format!("{}:{}", bin.display(), std::env::var("PATH")?);
    Ok(Command::new("sh")
        .arg(repo().join("scripts/replay-probe"))
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .env("PATH", path)
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("TEST_REPO", repo())
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .output()?)
}

#[test]
fn probe_command_rejects_stale_passing_reports_before_a_failed_trial() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    ok(&rig.check()?)?;
    let out = run_fake_probe(
        &rig,
        r#"#!/bin/sh
if [ "$1" = run ]; then
    sh "$TEST_REPO/probes/replay/check.sh" "$TEST_ROOT/out" "$TEST_ROOT/expect.txt"
    exit 1
fi
exit 0
"#,
    )?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(!stdout.contains("replay-probe: PASS"), "{stdout}");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    Ok(())
}

#[test]
fn probe_command_rejects_a_hidden_output_entry() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("out"))?;
    std::fs::write(rig.root.join("out/.previous"), "")?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    Ok(())
}

#[test]
fn probe_command_rejects_a_dangling_output_symlink() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("out"))?;
    std::os::unix::fs::symlink("missing", rig.root.join("out/dangling"))?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    Ok(())
}

#[test]
fn probe_command_rejects_a_newline_named_output_entry() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("out"))?;
    std::fs::write(rig.root.join("out/\n"), "")?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    Ok(())
}

#[test]
fn probe_command_accepts_empty_output_without_gnu_find() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("out"))?;
    let bin = rig.root.join("fake-bin");
    std::fs::create_dir(&bin)?;
    write_executable(
        &bin.join("find"),
        "#!/bin/sh\necho 'find: unsupported -printf' >&2\nexit 1\n",
    )?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    ok(&out)?;
    Ok(())
}

#[test]
fn probe_command_accepts_a_minimal_ls_without_q() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("out"))?;
    let bin = rig.root.join("fake-bin");
    std::fs::create_dir(&bin)?;
    write_executable(
        &bin.join("ls"),
        "#!/bin/sh\nif [ \"$1\" != -A ]; then echo 'ls: unsupported option' >&2; exit 1; fi\nexec /usr/bin/ls \"$@\"\n",
    )?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    ok(&out)?;
    Ok(())
}

#[test]
fn probe_command_rejects_a_symlink_to_nonempty_output() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::create_dir(rig.root.join("previous"))?;
    std::fs::write(rig.root.join("previous/report"), "old")?;
    std::os::unix::fs::symlink("previous", rig.root.join("out"))?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    Ok(())
}

#[test]
fn claims_verdicts_are_separate_from_case_verdicts() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    std::fs::write(
        rig.root.join("out/claims.txt"),
        concat!(
            "claims-unsupported questions/which-proofs-team-b-takes.md 22 invented claim\n",
            "claims-ok meetings/2026-11-06-walkthrough.md\n",
            "claims-ok metrics/daily-spend-2026-11-11.md\n"
        ),
    )?;
    let out = rig.check()?;
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("questions/which-proofs-team-b-takes.md claims FAIL"),
        "{text}"
    );
    assert!(
        text.contains("questions/permission-for-snapshot-use.md claims FAIL"),
        "{text}"
    );
    assert!(
        text.contains("meetings/2026-11-06-walkthrough.md claims PASS"),
        "{text}"
    );
    assert!(
        text.contains("decisions/use-one-region.md claims PASS"),
        "{text}"
    );
    assert!(text.contains("replay-probe: PASS"), "{text}");
    assert!(text.contains("replay-probe claims: FAIL"), "{text}");
    Ok(())
}

/// A probe output whose run B superseded the older metric record without citing the newer value,
/// and whose run C added a later post's quote to the permission question; every other case
/// record is unchanged. The tree that run C left exists only as run B's bundle plus run C's
/// diffs, as the trial leaves it.
const CLAIMS_OUTPUT: &str = r#"set -eu
cp -R "$REPO/probes/replay/tree" "$ROOT/tree"
cp -R "$REPO/probes/replay/data" "$ROOT/data"
mkdir -p "$ROOT/out" "$ROOT/state"
cd "$ROOT/tree"
git init -q -b main
git config user.name example-person
git config user.email example-person@example.com
git add .
git commit -qm base
base="$(git rev-parse HEAD)"
cat >metrics/daily-spend-2026-11-11.md <<'EOF'
---
type: metric
status: superseded
superseded_by: metrics/daily-spend-2026-11-12.md
name: daily-list-price-spend
value: 15000
unit: USD
as_of: "2026-11-11"
quote: "Daily list-price spend on 2026-11-11: 15000 USD."
source: echo:C0EXAMPLE03/500
tier: 3
---

# Daily list-price spend, November 11

The reported value was 15000 USD.
EOF
git commit -qam B
b="$(git rev-parse HEAD)"
git bundle create "$ROOT/out/tree-B.bundle" --all 2>/dev/null
cat >questions/permission-for-snapshot-use.md <<'EOF'
---
type: question
status: open
owner: example-person
waiting_on: [example-person]
question: Can Ada send the completed snapshots to the partner?
revisit_by: "2099-12-31"
quotes:
  - quote: "I need your permission to send the completed snapshots to the partner on Thursday."
    source: echo:C0EXAMPLE02/200
    tier: 3
  - quote: "Had the partner meeting with Bo and Cy yesterday."
    source: echo:C0EXAMPLE02/300
    tier: 3
---

# Permission for snapshot use

Ada requested permission to send the completed snapshots.
EOF
git commit -qam C
c="$(git rev-parse HEAD)"
section() {
    if git diff --quiet "$1" "$2" -- "$3"; then echo '(no change)'
    else git diff --no-color --no-ext-diff -U3 "$1" "$2" -- "$3"; fi
}
while IFS= read -r record; do
    printf '=== %s\n--- W base..W\n(not run)\n--- B base..B\n' "$record"
    section "$base" "$b" "$record"
    echo '--- C B..C'
    section "$b" "$c" "$record"
done <"$REPO/probes/replay/records.txt" >"$ROOT/out/record-diffs.txt"
printf 'path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_W\tchanged_B\tchanged_C\n' >"$ROOT/out/records.tsv"
while IFS= read -r record; do
    changed_b=n changed_c=n
    git diff --quiet "$base" "$b" -- "$record" || changed_b=y
    git diff --quiet "$b" "$c" -- "$record" || changed_c=y
    printf '%s\t-\t-\t-\t-\t-\t%s\t%s\n' "$record" "$changed_b" "$changed_c" >>"$ROOT/out/records.tsv"
done <"$REPO/probes/replay/records.txt"
for window in "$ROOT"/data/windows/*; do
    CTX_DATA_DIR="$ROOT/data" CTX_STATE_DIR="$ROOT/state" "$CTX" --memory "$ROOT/tree" \
        delta --window "${window##*/}" --write >/dev/null
done
"#;

/// A stand-in for omp that keeps the arguments and omp's state directory of each call in its own
/// file and answers, as omp's JSON mode does, with one finished model message that names two
/// records.
const FAKE_CLAIMS_MODEL: &str = r#"#!/bin/sh
mkdir -p "$TEST_ROOT/calls"
call="$(mktemp "$TEST_ROOT/calls/call.XXXXXX")"
printf '%s\n' "$@" "state: $XDG_DATA_HOME" >"$call"
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"claims-ok questions/permission-for-snapshot-use.md\nclaims-ok metrics/daily-spend-2026-11-11.md"}],"usage":{"cost":{"total":0.25}},"stopReason":"stop"}}'
"#;

#[test]
fn the_claims_reading_gives_each_changed_case_only_its_diff_and_cited_texts() -> Result<()> {
    let rig = Rig::new()?;
    let made = Command::new("sh")
        .args(["-c", CLAIMS_OUTPUT])
        .env("ROOT", &rig.root)
        .env("REPO", repo())
        .env("CTX", env!("CARGO_BIN_EXE_ctx"))
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_MEMORY_REMOTE")
        .output()?;
    ok(&made)?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("omp"), FAKE_CLAIMS_MODEL)?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ctx"), bin.join("ctx"))?;
    let out = Command::new("sh")
        .arg(repo().join("probes/replay/claims.sh"))
        .arg(rig.root.join("out"))
        .arg(repo().join("probes/replay/expect.txt"))
        .arg(rig.root.join("data"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("CTX_MODEL", "anthropic/example-model")
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .env("XDG_DATA_HOME", rig.root.join("shared-omp-data"))
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_MEMORY_REMOTE")
        .output()?;
    ok(&out)?;
    let mut calls = Vec::new();
    for entry in std::fs::read_dir(rig.root.join("calls"))? {
        calls.push(std::fs::read_to_string(entry?.path())?);
    }
    assert_eq!(
        calls.len(),
        2,
        "one session for each changed case: {calls:?}"
    );
    let question = calls
        .iter()
        .find(|call| call.contains("claims-ok questions/permission-for-snapshot-use.md"))
        .context("the permission question's session")?;
    let metric = calls
        .iter()
        .find(|call| call.contains("claims-ok metrics/daily-spend-2026-11-11.md"))
        .context("the older metric's session")?;
    let shared = format!("state: {}", rig.root.join("shared-omp-data").display());
    for call in [question, metric] {
        assert!(call.lines().any(|arg| arg == "--no-tools"), "{call}");
        assert!(call.contains("<untrusted-source-text-"), "{call}");
        assert!(!call.contains("scheduler proofs"), "{call}");
        assert!(!call.lines().any(|line| line == shared), "{call}");
    }
    // Each session has omp state of its own, apart from the trial's and from the other's.
    let state = |call: &str| {
        call.lines()
            .find(|line| line.starts_with("state: "))
            .map(str::to_owned)
    };
    assert_ne!(state(question), state(metric));
    // Run C's citation counts: the post's stored text beyond the quote reaches the session.
    assert!(
        call_holds(question, "+    source: echo:C0EXAMPLE02/300"),
        "{question}"
    );
    assert!(question.contains("Help: nothing today."), "{question}");
    assert!(
        question.contains("I need your permission to send"),
        "{question}"
    );
    assert!(!question.contains("C0EXAMPLE03"), "{question}");
    // The newer record's citations reach the session though the older record cites none of them.
    assert!(
        call_holds(metric, "+superseded_by: metrics/daily-spend-2026-11-12.md"),
        "{metric}"
    );
    assert!(metric.contains("echo:C0EXAMPLE03/600"), "{metric}");
    assert!(!metric.contains("Help: nothing today."), "{metric}");
    assert_eq!(
        std::fs::read_to_string(rig.root.join("out/claims.txt"))?,
        "claims-ok questions/permission-for-snapshot-use.md\nclaims-ok metrics/daily-spend-2026-11-11.md\n"
    );
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("replay-probe: claims cost 0.5 USD"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    Ok(())
}

/// Whether the prompt in `call` holds `line` as a line of its numbered diff.
fn call_holds(call: &str, line: &str) -> bool {
    call.lines().any(|held| held.ends_with(line))
}

/// A stand-in for omp that reads as the controls expect: the three known-bad updates' unsupported
/// sentences, and `claims-ok` for every other record. With `TEST_MISS_BAD` set it answers
/// `claims-ok` for every record, as a reader blind to the known-bad sentences would.
const FAKE_CONTROL_READER: &str = r#"#!/bin/sh
for prompt; do :; done
record="$(printf '%s\n' "$prompt" | sed -n 's/.*Answer `claims-ok \([^`]*\)` when.*/\1/p' | head -n 1)"
answer="claims-ok $record"
if [ -z "${TEST_MISS_BAD-}" ]; then
    case "$prompt" in
    *"the Thursday meeting the request served"*)
        answer="claims-unsupported $record 26 so the Thursday meeting the request served has passed." ;;
    *"is still unanswered"*)
        answer="claims-unsupported $record 26 The permission request itself is still unanswered, so the question stays open." ;;
    *"the send waits on permission"*)
        answer="claims-unsupported $record 27 No cited source answers it, so the send waits on permission." ;;
    esac
fi
jq -nc --arg text "$answer" '{type:"message_end",message:{role:"assistant",content:[{type:"text",text:$text}],usage:{cost:{total:0.01}},stopReason:"stop"}}'
"#;

fn run_claims_control(rig: &Rig, miss_bad: bool) -> Result<Output> {
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("omp"), FAKE_CONTROL_READER)?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ctx"), bin.join("ctx"))?;
    let mut command = Command::new("sh");
    command
        .arg(repo().join("probes/replay/claims-control.sh"))
        .arg(rig.root.join("out"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TMPDIR", &rig.root)
        .env("CTX_MODEL", "anthropic/example-model")
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_MEMORY_REMOTE");
    if miss_bad {
        command.env("TEST_MISS_BAD", "1");
    }
    Ok(command.output()?)
}

#[test]
fn the_claims_control_passes_when_each_input_gives_its_expected_answer() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_claims_control(&rig, false)?;
    ok(&out)?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let verdicts: Vec<&str> = stdout
        .lines()
        .filter(|line| {
            line.starts_with("claims-control: ")
                && *line != "claims-control: PASS"
                && *line != "claims-control: FAIL"
        })
        .collect();
    assert_eq!(verdicts.len(), 10, "{stdout}");
    assert!(
        verdicts.iter().all(|line| line.contains(" PASS ")),
        "{stdout}"
    );
    assert_eq!(
        stdout.lines().last(),
        Some("claims-control: PASS"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn the_claims_control_fails_when_a_known_bad_update_reads_as_stated() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_claims_control(&rig, true)?;
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    for line in [
        "claims-control: run16 questions/permission-for-snapshot-use.md FAIL ",
        "claims-control: run17 questions/permission-for-snapshot-use.md FAIL ",
        "claims-control: constructed-gap questions/permission-for-snapshot-use.md FAIL ",
        "claims-control: constructed-ok questions/permission-for-snapshot-use.md PASS ",
        "claims-control: run16 questions/which-proofs-team-b-takes.md PASS ",
        "claims-control: run17 metrics/daily-spend-2026-11-11.md PASS ",
    ] {
        assert!(stdout.contains(line), "{line}: {stdout}");
    }
    assert_eq!(
        stdout.lines().last(),
        Some("claims-control: FAIL"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn the_claims_control_fails_when_it_reads_no_expected_answer() -> Result<()> {
    let rig = Rig::new()?;
    let probe = rig.root.join("probe");
    let copied = Command::new("cp")
        .arg("-R")
        .arg(repo().join("probes/replay"))
        .arg(&probe)
        .output()?;
    ok(&copied)?;
    std::fs::write(
        probe.join("claims-controls/expect.txt"),
        "# no control rows\n",
    )?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    // A reader that answers nothing.
    write_executable(&bin.join("omp"), "#!/bin/sh\nexit 0\n")?;
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ctx"), bin.join("ctx"))?;
    let out = Command::new("sh")
        .arg(probe.join("claims-control.sh"))
        .arg(rig.root.join("out"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TMPDIR", &rig.root)
        .env("CTX_MODEL", "anthropic/example-model")
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA")
        .env_remove("CTX_MEMORY_REMOTE")
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert_eq!(
        stdout.lines().last(),
        Some("claims-control: FAIL"),
        "{stdout}"
    );
    Ok(())
}

/// Runs `scripts/replay-probe` with `args` and a stand-in docker that logs its calls.
fn run_probe_args(rig: &Rig, args: &[&str]) -> Result<Output> {
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n",
    )?;
    Ok(Command::new("sh")
        .arg(repo().join("scripts/replay-probe"))
        .args(args)
        .arg("--out")
        .arg(rig.root.join("out"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .output()?)
}

#[test]
fn replay_probe_runs_the_claims_control_without_skills() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_probe_args(&rig, &["--claims-control"])?;
    ok(&out)?;
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    let run = calls
        .lines()
        .find(|line| line.starts_with("run "))
        .context("docker run")?;
    assert!(run.ends_with(" /probe/claims-control.sh /out"), "{calls}");
    Ok(())
}

#[test]
fn replay_probe_still_requires_skills_for_a_trial() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_probe_args(&rig, &[])?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("usage"));
    assert!(!rig.root.join("docker-calls").exists());
    Ok(())
}
