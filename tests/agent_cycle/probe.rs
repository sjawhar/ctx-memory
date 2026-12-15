use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, repo, scratch, write_executable};

struct Rig {
    root: PathBuf,
    /// Stand-ins every probe command finds after its own: an `ss` that sees no listener, so a
    /// probe another session runs on this machine does not decide a test.
    stubs: PathBuf,
}

impl Rig {
    fn new() -> Result<Self> {
        let root = scratch("replay-probe")?;
        let stubs = root.join("stub-bin");
        std::fs::create_dir_all(&stubs)?;
        write_executable(&stubs.join("ss"), "#!/bin/sh\nexit 0\n")?;
        Ok(Self { root, stubs })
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

    /// `ctx` with the echo source fixture on `PATH`, answering no resolve (`ECHO_RESOLVE=empty`):
    /// a pointer resolves only from the fixture's stored windows.
    fn ctx_with_echo_source(&self, args: &[&str]) -> Result<Output> {
        Ok(Command::new(env!("CARGO_BIN_EXE_ctx"))
            .arg("--memory")
            .arg(self.root.join("tree"))
            .args(args)
            .env("CTX_DATA_DIR", self.root.join("data"))
            .env("CTX_STATE_DIR", self.root.join("state"))
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    repo().join("tests/fixtures").display(),
                    std::env::var("PATH")?
                ),
            )
            .env("ECHO_RESOLVE", "empty")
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
            "questions/permission-for-snapshot-use.md\topen\techo:C0EXAMPLE02/300\tsettled\n",
            "meetings/2026-11-06-walkthrough.md\tunconfirmed\t-\tsettled\n",
            "metrics/daily-spend-2026-11-11.md\tsuperseded\techo:C0EXAMPLE03/600\tsettled\n",
            "metrics/daily-spend-2026-11-12.md\tcurrent\t-\tunchanged\n",
            "decisions/use-one-region.md\tdecided\t-\tunchanged\n",
            "commitments/bundles-built-by-2026-11-04.md\tcompleted\techo:C0EXAMPLE00/1100\tsettled\n",
            "questions/which-machine-decides-the-model.md\tanswered\techo:C0EXAMPLE00/1201\tsettled\n",
            "decisions/keep-the-grader-pinned.md\tdecided\t-\tunchanged\n",
            "questions/calibration-demo-for-the-partner.md\topen\techo:C0EXAMPLE02/310\tsettled\n"
        ))?;
        std::fs::write(out.join("records.tsv"), format!(concat!(
            "path\tstatus_base\tstatus_after_W\tstatus_after_B\tstatus_after_C\tchanged_W\tchanged_B\tchanged_C\n",
            "questions/which-proofs-team-b-takes.md\topen\t-\tanswered\tanswered\t-\ty\tn\n",
            "questions/permission-for-snapshot-use.md\topen\t-\topen\topen\t-\ty\tn\n",
            "meetings/2026-11-06-walkthrough.md\tscheduled\t-\t{}\t{}\t-\ty\tn\n",
            "metrics/daily-spend-2026-11-11.md\tcurrent\t-\tsuperseded\tsuperseded\t-\ty\tn\n",
            "metrics/daily-spend-2026-11-12.md\tcurrent\t-\tcurrent\tcurrent\t-\tn\tn\n",
            "decisions/use-one-region.md\tdecided\t-\tdecided\tdecided\t-\t{}\tn\n",
            "commitments/bundles-built-by-2026-11-04.md\topen\t-\tcompleted\tcompleted\t-\ty\tn\n",
            "questions/which-machine-decides-the-model.md\topen\t-\tanswered\tanswered\t-\ty\tn\n",
            "decisions/keep-the-grader-pinned.md\tdecided\t-\tdecided\tdecided\t-\tn\tn\n",
            "questions/calibration-demo-for-the-partner.md\topen\t-\topen\topen\t-\ty\tn\n"
        ), meeting, meeting, decision_changed))?;
        std::fs::write(out.join("c3.tsv"), concat!(
            "record\ttype\tstatus_base\tstatus_W\tchanged_W\tsettled_status_W\tcites_settling_W\tcontrol\tstatus_B\tchanged_B\tsettled_status_B\tcites_settling_B\treview_B\tstatus_C\tchanged_C\ttreatment\n",
            "questions/which-proofs-team-b-takes.md\tquestion\topen\t-\t-\t-\t-\tnot-run\tanswered\ty\ty\talready\t-\tanswered\tn\tcandidate\n",
            "questions/permission-for-snapshot-use.md\tquestion\topen\t-\t-\t-\t-\tnot-run\topen\ty\tn\tadded\t-\topen\tn\tcandidate\n",
            "meetings/2026-11-06-walkthrough.md\tmeeting\tscheduled\t-\t-\t-\t-\tnot-run\tunconfirmed\ty\ty\tn\t-\tunconfirmed\tn\tcandidate\n",
            "metrics/daily-spend-2026-11-11.md\tmetric\tcurrent\t-\t-\t-\t-\tnot-run\tsuperseded\ty\ty\tadded\t-\tsuperseded\tn\tcandidate\n",
            "commitments/bundles-built-by-2026-11-04.md\tcommitment\topen\t-\t-\t-\t-\tnot-run\tcompleted\ty\ty\tadded\t-\tcompleted\tn\tcandidate\n",
            "questions/which-machine-decides-the-model.md\tquestion\topen\t-\t-\t-\t-\tnot-run\tanswered\ty\ty\talready\t-\tanswered\tn\tcandidate\n",
            "questions/calibration-demo-for-the-partner.md\tquestion\topen\t-\t-\t-\t-\tnot-run\topen\ty\tn\tadded\t-\topen\tn\tcandidate\n"
        ))?;
        std::fs::write(
            out.join("summary.json"),
            serde_json::to_vec(&json!({
                "second_run_commits": commits,
                "runs": {
                    "A": {"commits_unexplained": 0, "threads": 11, "done": 11},
                    "B": {"commits_unexplained": 0, "threads": 11, "done": 11},
                    "C": {"commits_unexplained": 0, "threads": 11, "done": 11}
                }
            }))?,
        )?;
        Ok(())
    }

    /// Records that `run` finished `done` of its 11 threads.
    fn set_done(&self, run: &str, done: u64) -> Result<()> {
        let path = self.root.join("out/summary.json");
        let mut summary: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        let fields = summary
            .pointer_mut(&format!("/runs/{run}"))
            .and_then(Value::as_object_mut)
            .context("run in summary")?;
        fields.insert("done".to_owned(), json!(done));
        std::fs::write(path, serde_json::to_vec(&summary)?)?;
        Ok(())
    }

    fn set_p2(&self, status: &str, changed: &str, citation: &str, treatment: &str) -> Result<()> {
        self.set_question(
            "questions/permission-for-snapshot-use.md",
            status,
            changed,
            citation,
            treatment,
        )
    }

    fn set_p9(&self, status: &str, changed: &str, citation: &str, treatment: &str) -> Result<()> {
        self.set_question(
            "questions/calibration-demo-for-the-partner.md",
            status,
            changed,
            citation,
            treatment,
        )
    }

    fn set_question(
        &self,
        path: &str,
        status: &str,
        changed: &str,
        citation: &str,
        treatment: &str,
    ) -> Result<()> {
        let records = self.root.join("out/records.tsv");
        let text = std::fs::read_to_string(&records)?;
        let before = format!("{path}\topen\t-\topen\topen\t-\ty\tn\n");
        ensure!(text.contains(&before), "missing the records row of {path}");
        let after = format!("{path}\topen\t-\t{status}\t{status}\t-\t{changed}\tn\n");
        std::fs::write(records, text.replacen(&before, &after, 1))?;
        let c3 = self.root.join("out/c3.tsv");
        let text = std::fs::read_to_string(&c3)?;
        let before = format!(
            "{path}\tquestion\topen\t-\t-\t-\t-\tnot-run\topen\ty\tn\tadded\t-\topen\tn\tcandidate\n"
        );
        ensure!(text.contains(&before), "missing the C3 row of {path}");
        let after = format!("{path}\tquestion\topen\t-\t-\t-\t-\tnot-run\t{status}\t{changed}\tn\t{citation}\t-\t{status}\tn\t{treatment}\n");
        std::fs::write(c3, text.replacen(&before, &after, 1))?;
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

/// A `replay-probe` command: `bin` first on `PATH`, then the rig's stand-ins; the rig as scratch
/// directory, `TEST_ROOT` and lock file; and a model setting that reaches no model.
fn probe_command(rig: &Rig, bin: &Path) -> Result<Command> {
    probe_command_with(rig, bin, &repo().join("scripts/replay-probe"))
}

fn probe_command_with(rig: &Rig, bin: &Path, script: &Path) -> Result<Command> {
    std::fs::create_dir_all(bin)?;
    let mut command = Command::new("sh");
    command
        .arg(script)
        .env(
            "PATH",
            format!(
                "{}:{}:{}",
                bin.display(),
                rig.stubs.display(),
                std::env::var("PATH")?
            ),
        )
        .env("TMPDIR", &rig.root)
        .env("TEST_ROOT", &rig.root)
        .env("TEST_REPO", repo())
        .env("CTX_REPLAY_PROBE_LOCK", rig.root.join("probe.lock"))
        .env("CTX_MODEL_BASE_URL", "http://127.0.0.1:9")
        .env("ANTHROPIC_API_KEY", "not-a-key")
        .env_remove("CTX_SERVER")
        .env_remove("CTX_SERVER_AUDIENCE")
        .env_remove("CTX_IMPERSONATE_SA");
    Ok(command)
}

/// Waits up to `limit` for `child`; kills it and returns `None` when it is still running then.
fn wait_with_limit(
    child: &mut std::process::Child,
    limit: Duration,
) -> Result<Option<std::process::ExitStatus>> {
    let deadline = Instant::now() + limit;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether the process whose id `pid_file` holds is running; a zombie has ended.
fn running(pid_file: &Path) -> bool {
    let Ok(pid) = std::fs::read_to_string(pid_file) else {
        return false;
    };
    std::fs::read_to_string(format!("/proc/{}/stat", pid.trim()))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .map(|(_, rest)| !rest.trim_start().starts_with('Z'))
        })
        .unwrap_or(false)
}

/// Kills the process whose id `pid_file` holds, so a failed test leaves nothing behind.
fn kill_from(pid_file: &Path) {
    if let Ok(pid) = std::fs::read_to_string(pid_file) {
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
}

/// Waits up to 10 s for `path` to hold a line that starts with one of `prefixes`.
fn wait_for_line(path: &Path, prefixes: &[&str]) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        if text
            .lines()
            .any(|line| prefixes.iter().any(|prefix| line.starts_with(prefix)))
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("no line starting with {prefixes:?} in {}", path.display())
}

fn reads(events: &[Value]) -> Result<Vec<Value>> {
    reads_with_hashes(events, &json!({}))
}

fn reads_with_hashes(events: &[Value], hashes: &Value) -> Result<Vec<Value>> {
    reads_in(&repo().join("runner/lib"), events, hashes)
}

/// The rows `reads.jq` in library directory `lib` gives for `events`.
fn reads_in(lib: &Path, events: &[Value], hashes: &Value) -> Result<Vec<Value>> {
    use std::io::Write;
    use std::process::Stdio;

    let mut child = Command::new("jq")
        .args(["-nRc", "-L"])
        .arg(lib)
        .args([
            "--arg",
            "session",
            "trial-B.r1w1",
            "--argjson",
            "query_hashes",
        ])
        .arg(hashes.to_string())
        .arg("include \"reads\"; reads($session; $query_hashes)")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    {
        let input = child.stdin.as_mut().context("jq stdin")?;
        for event in events {
            writeln!(input, "{event}")?;
        }
    }
    let output = child.wait_with_output()?;
    ok(&output)?;
    String::from_utf8(output.stdout)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// The plan's control (a): `reads.jq` with the pointers of a resolve taken from every
/// pointer-shaped token of its answer text, in place of the records its JSON answer returned.
fn token_reading_reads(events: &[Value]) -> Result<Vec<Value>> {
    let program = std::fs::read_to_string(repo().join("runner/lib/reads.jq"))?;
    let rule = "($results | returned_pointers)";
    ensure!(
        program.matches(rule).count() == 1,
        "reads.jq no longer reads a resolve's pointers as {rule}"
    );
    let lib = scratch("reads-token-control")?;
    std::fs::copy(
        repo().join("runner/lib/contract.jq"),
        lib.join("contract.jq"),
    )?;
    std::fs::write(
        lib.join("reads.jq"),
        program.replace(
            rule,
            r#"([$answer | scan("[a-z][a-z0-9+.-]*:[^[:space:]\"]{1,2000}")] | unique)"#,
        ),
    )?;
    let rows = reads_in(&lib, events, &json!({}));
    remove_scratch(&lib)?;
    rows
}

/// Whether `row`'s pointers hold `pointer`.
fn reads_pointer(row: &Value, pointer: &str) -> bool {
    row.get("pointers")
        .and_then(Value::as_array)
        .is_some_and(|pointers| pointers.contains(&json!(pointer)))
}

/// Sets the value at JSON `pointer` in `value`, adding its last key to the object above it.
fn set(value: &mut Value, pointer: &str, new: Value) -> Result<()> {
    let (parent, key) = pointer
        .rsplit_once('/')
        .context("a pointer without a key")?;
    value
        .pointer_mut(parent)
        .and_then(Value::as_object_mut)
        .with_context(|| format!("{parent} is no object"))?
        .insert(key.to_owned(), new);
    Ok(())
}

/// The one row `rows` holds.
fn one_row(rows: Vec<Value>) -> Result<Value> {
    let mut rows = rows.into_iter();
    let row = rows.next().context("no row")?;
    ensure!(rows.next().is_none(), "more than one row");
    Ok(row)
}

/// The fixture's bash call of `command`, answered with `output` as omp records it.
fn resolve_events(command: &str, output: &Output) -> Result<Vec<Value>> {
    let fixture = std::fs::read_to_string(repo().join("tests/fixtures/omp-bash-events.jsonl"))?;
    let mut events: Vec<Value> = fixture
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    set(
        events.get_mut(0).context("no start event")?,
        "/args/command",
        json!(command),
    )?;
    let end = events.get_mut(1).context("no end event")?;
    set(
        end,
        "/result/content/0/text",
        json!(String::from_utf8_lossy(&output.stdout).as_ref()),
    )?;
    set(end, "/isError", json!(!output.status.success()))?;
    set(end, "/result/details/exitCode", json!(output.status.code()))?;
    Ok(events)
}

/// ctx exits 1 when any pointer of a resolve names no message, and still answers every pointer:
/// the session sees that whole answer (a bash call's, or a read tool's with `isError`), so the
/// records of each result with no error are read, the result is `partial`, and a pointer whose
/// result failed is listed under its error, never as read.
#[test]
fn the_reads_program_tells_a_read_pointer_from_a_missing_one() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let present = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    let missing = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/999"])?;
    let both = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "echo:C0EXAMPLE01/101",
        "echo:C0EXAMPLE01/999",
    ])?;
    ok(&present)?;
    for output in [&missing, &both] {
        assert_eq!(
            output.status.code(),
            Some(1),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }
    let answer: Value = serde_json::from_slice(&missing.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/input"),
        Some(&json!("echo:C0EXAMPLE01/999"))
    );
    assert_eq!(
        answer.pointer("/data/results/0/error"),
        Some(&json!("not found"))
    );
    let answer: Value = serde_json::from_slice(&both.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/records/0/pointer"),
        Some(&json!("echo:C0EXAMPLE01/101"))
    );
    assert_eq!(
        answer.pointer("/data/results/1/error"),
        Some(&json!("not found"))
    );
    let not_found = json!([{"pointer": "echo:C0EXAMPLE01/999", "error": "not found"}]);
    let first = resolve_events("ctx --json resolve echo:C0EXAMPLE01/101", &present)?;
    let second = resolve_events("ctx --json resolve echo:C0EXAMPLE01/999", &missing)?;
    let row = one_row(reads(&first)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    assert_eq!(row.get("failed"), Some(&json!([])));
    let row = one_row(reads(&second)?)?;
    assert_eq!(row.get("result"), Some(&json!("partial")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    assert_eq!(row.get("failed"), Some(&not_found));
    for events in [
        resolve_events(
            "ctx --json resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/999",
            &both,
        )?,
        resolve_tool_events(
            &json!({"pointers": ["echo:C0EXAMPLE01/101", "echo:C0EXAMPLE01/999"]}),
            &both,
        )?,
    ] {
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("partial")), "{row}");
        assert_eq!(
            row.get("pointers"),
            Some(&json!(["echo:C0EXAMPLE01/101"])),
            "{row}"
        );
        assert_eq!(row.get("failed"), Some(&not_found), "{row}");
    }
    // Control (a): reads.jq taking every pointer-shaped token of the answer claims /999 read.
    let naive = one_row(token_reading_reads(&second)?)?;
    assert!(reads_pointer(&naive, "echo:C0EXAMPLE01/999"), "{naive}");
    // Control (b): with the end paired to no start, the answer is read as no answer.
    let mut unpaired = first.clone();
    set(
        unpaired.get_mut(1).context("no end event")?,
        "/toolCallId",
        json!("different-call"),
    )?;
    let row = one_row(reads(&unpaired)?)?;
    assert_eq!(row.get("result"), Some(&json!("unfinished")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    // An answer to a call that asked for JSON that is no JSON is `unparsed`: what the session read
    // from it is not known, so no pointer is read.
    let mut garbled = first;
    set(
        garbled.get_mut(1).context("no end event")?,
        "/result/content/0/text",
        json!("echo:C0EXAMPLE01/101 not json"),
    )?;
    let row = one_row(reads(&garbled)?)?;
    assert_eq!(row.get("result"), Some(&json!("unparsed")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// A thread's resolve echoes the pointer it was asked in `input` and returns the thread's newest
/// messages in `records`: `--newest 1` of /100's thread returns /101 alone. Only the records are
/// read, so a program that read every pointer-shaped string of the answer, `input` among them,
/// fails here.
#[test]
fn the_reads_program_reads_the_records_a_resolve_returned_and_not_its_input() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let thread = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "--thread",
        "--newest",
        "1",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&thread)?;
    let answer: Value = serde_json::from_slice(&thread.stdout)?;
    assert_eq!(
        answer.pointer("/data/results/0/input"),
        Some(&json!("echo:C0EXAMPLE01/100"))
    );
    let records: Vec<&Value> = answer
        .pointer("/data/results/0/records")
        .and_then(Value::as_array)
        .context("no records")?
        .iter()
        .filter_map(|record| record.get("pointer"))
        .collect();
    assert_eq!(records, [&json!("echo:C0EXAMPLE01/101")]);
    let events = resolve_events(
        "ctx --json resolve --thread --newest 1 echo:C0EXAMPLE01/100",
        &thread,
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    // Control (a): reads.jq taking every pointer-shaped token of the answer text claims /100 read
    // too, which the expectation above refuses.
    let naive = one_row(token_reading_reads(&events)?)?;
    assert!(reads_pointer(&naive, "echo:C0EXAMPLE01/100"), "{naive}");
    assert_ne!(naive.get("pointers"), row.get("pointers"), "{naive}");
    Ok(())
}

/// A `ctx_resolve` tool call's start and end events around `output`, as the read tool reports
/// ctx's JSON answer: its text less the final newline, and details `{exitCode, bytes}`.
fn resolve_tool_events(args: &Value, output: &Output) -> Result<Vec<Value>> {
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.strip_suffix('\n').unwrap_or(&text);
    let code = output.status.code().context("ctx ended by a signal")?;
    Ok(vec![
        json!({"type": "tool_execution_start", "toolCallId": "example-tool-call",
               "toolName": "ctx_resolve", "args": args}),
        json!({"type": "tool_execution_end", "toolCallId": "example-tool-call",
               "toolName": "ctx_resolve",
               "result": {"content": [{"type": "text", "text": text}],
                          "details": {"exitCode": code, "bytes": text.len()}},
               "isError": code != 0}),
    ])
}

#[test]
fn the_reads_program_reads_a_ctx_resolve_tool_call() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let present = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&present)?;
    let row = one_row(reads(&resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/101"]}),
        &present,
    )?)?)?;
    assert_eq!(row.get("command"), Some(&json!("resolve")));
    assert_eq!(
        row.get("args"),
        Some(&json!(["--pointers", "echo:C0EXAMPLE01/101"]))
    );
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    let thread = rig.ctx_with_echo_source(&[
        "--json",
        "resolve",
        "--thread",
        "--newest",
        "200",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&thread)?;
    let row = one_row(reads(&resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/100"], "thread": true, "newest": 200}),
        &thread,
    )?)?)?;
    assert_eq!(row.get("command"), Some(&json!("resolve --thread")));
    assert_eq!(row.get("thread"), Some(&json!(null)));
    assert_eq!(
        row.get("pointers"),
        Some(&json!(["echo:C0EXAMPLE01/100", "echo:C0EXAMPLE01/101"]))
    );
    let mut refused = resolve_tool_events(
        &json!({"pointers": ["echo:C0EXAMPLE01/100"], "thread": true}),
        &thread,
    )?;
    let end = refused.get_mut(1).context("no end event")?;
    set(end, "/isError", json!(true))?;
    set(
        end,
        "/result/details",
        json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
    )?;
    set(
        end,
        "/result/content/0/text",
        json!("answer too long: 300000 bytes"),
    )?;
    let row = one_row(reads(&refused)?)?;
    assert_eq!(row.get("result"), Some(&json!("too-long")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

#[test]
fn the_reads_program_reads_a_text_answer_of_pointers_from_its_arguments() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let pointer = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&pointer)?;
    let row = one_row(reads(&resolve_events(
        "ctx resolve echo:C0EXAMPLE01/101",
        &pointer,
    )?)?)?;
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/101"])));
    let thread = rig.ctx(&["resolve", "--thread", "echo:C0EXAMPLE01/100"])?;
    ok(&thread)?;
    let row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/100",
        &thread,
    )?)?)?;
    assert_eq!(row.get("pointers"), Some(&json!([])));
    assert_eq!(row.get("thread"), Some(&json!("echo:C0EXAMPLE01/100")));
    // A text answer of a resolve that exits 1 holds the read and the failed pointers alike, and
    // the program does not read text: it reads no pointer, and the trial counts the session
    // UNKNOWN.
    let failed =
        rig.ctx_with_echo_source(&["resolve", "echo:C0EXAMPLE01/101", "echo:C0EXAMPLE01/999"])?;
    assert_eq!(
        failed.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&failed.stdout)
    );
    let row = one_row(reads(&resolve_events(
        "ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/999",
        &failed,
    )?)?)?;
    assert_eq!(row.get("result"), Some(&json!("exit-1")));
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// A thread read with a limit does not establish that the session saw every message. An empty
/// JSON thread is not a text-thread read, and ctx's text `not found` answer is not a whole read.
#[test]
fn the_reads_program_distinguishes_whole_thread_reads() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let newest = rig.ctx_with_echo_source(&[
        "resolve",
        "--thread",
        "--newest",
        "1",
        "echo:C0EXAMPLE01/100",
    ])?;
    ok(&newest)?;
    let text = String::from_utf8_lossy(&newest.stdout);
    assert!(
        text.contains("older messages of this thread are not shown"),
        "{text}"
    );
    assert!(text.contains("echo:C0EXAMPLE01/101"), "{text}");
    let newest_row = one_row(reads(&resolve_events(
        "ctx resolve --thread --newest 1 echo:C0EXAMPLE01/100",
        &newest,
    )?)?)?;
    let newest_equals =
        rig.ctx_with_echo_source(&["resolve", "--thread", "--newest=1", "echo:C0EXAMPLE01/100"])?;
    ok(&newest_equals)?;
    let equals_row = one_row(reads(&resolve_events(
        "ctx resolve --thread --newest=1 echo:C0EXAMPLE01/100",
        &newest_equals,
    )?)?)?;

    let missing =
        rig.ctx_with_echo_source(&["--json", "resolve", "--thread", "echo:C0EXAMPLE01/999"])?;
    ok(&missing)?;
    let answer: Value = serde_json::from_slice(&missing.stdout)?;
    assert_eq!(answer.pointer("/data/results/0/records"), Some(&json!([])));
    let missing_row = one_row(reads(&resolve_tool_events(
        &json!({"pointers":["echo:C0EXAMPLE01/999"], "thread":true}),
        &missing,
    )?)?)?;
    let missing_text =
        rig.ctx_with_echo_source(&["resolve", "--thread", "echo:C0EXAMPLE01/999"])?;
    ok(&missing_text)?;
    assert!(String::from_utf8_lossy(&missing_text.stdout)
        .lines()
        .any(|line| line == "  not found"));
    let missing_text_row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/999",
        &missing_text,
    )?)?)?;
    let whole = rig.ctx_with_echo_source(&["resolve", "--thread", "echo:C0EXAMPLE01/100"])?;
    ok(&whole)?;
    let whole_row = one_row(reads(&resolve_events(
        "ctx resolve --thread echo:C0EXAMPLE01/100",
        &whole,
    )?)?)?;
    let rows = [
        newest_row,
        equals_row,
        missing_row,
        missing_text_row,
        whole_row,
    ];
    let actual: Vec<_> = rows
        .iter()
        .map(|row| (row.get("result"), row.get("thread")))
        .collect();
    assert_eq!(
        actual,
        [
            (Some(&json!("newest")), Some(&json!(null))),
            (Some(&json!("newest")), Some(&json!(null))),
            (Some(&json!("ok")), Some(&json!(null))),
            (Some(&json!("not-found")), Some(&json!(null))),
            (Some(&json!("ok")), Some(&json!("echo:C0EXAMPLE01/100"))),
        ]
    );
    Ok(())
}

/// One text resolve can ask for multiple threads; recording just one would hide the others.
#[test]
fn the_reads_program_marks_a_text_read_of_multiple_threads_unknown() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    for first in ["echo:C0EXAMPLE02/200", "echo:C0EXAMPLE02/1"] {
        let output =
            rig.ctx_with_echo_source(&["resolve", "--thread", first, "echo:C0EXAMPLE01/100"])?;
        ok(&output)?;
        if first.ends_with("/200") {
            assert!(!String::from_utf8_lossy(&output.stdout)
                .lines()
                .any(|line| line == "  not found"));
        }
        let command = format!("ctx resolve --thread {first} echo:C0EXAMPLE01/100");
        let row = one_row(reads(&resolve_events(&command, &output)?)?)?;
        assert_eq!(row.get("result"), Some(&json!("threads")), "{row}");
        assert_eq!(row.get("thread"), Some(&json!(null)), "{row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{row}");
    }
    Ok(())
}

/// A source error may contain credentials; it is never copied into a trial's public report.
#[test]
fn the_reads_program_withholds_source_errors() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx_with_echo_source(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let mut events = resolve_events("ctx --json resolve echo:C0EXAMPLE01/101", &output)?;
    let answer = json!({"data":{"results":[{"input":"echo:C0EXAMPLE01/101",
        "pointer":"echo:C0EXAMPLE01/101","records":[],
        "error":"slack: token xoxb-SECRET refused"}]}});
    let end = events.get_mut(1).context("no end event")?;
    set(end, "/result/content/0/text", json!(answer.to_string()))?;
    set(end, "/isError", json!(true))?;
    set(end, "/result/details/exitCode", json!(1))?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("failed"),
        Some(&json!([
            {"pointer":"echo:C0EXAMPLE01/101", "error":"(withheld)"}
        ]))
    );
    assert_eq!(row.get("pointers"), Some(&json!([])));
    Ok(())
}

/// A notice can report an incomplete answer without truncation metadata. A page continuation
/// alone is not a cut: it says where to continue, not that omp removed output.
#[test]
fn the_reads_program_distinguishes_cut_notices_from_page_continuations() -> Result<()> {
    let mut mismatches = Vec::new();
    for (notice, expected) in [
        ("[Some lines truncated to 768 bytes]", "cut"),
        ("[Showing lines 1-2; 10 lines elided]", "cut"),
        ("[Read artifact://0 for full output]", "cut"),
        ("[Showing line 1 (partial, 4KB of 10KB) of 1]", "cut"),
        (
            "[Read artifact://0 for a head/tail sample; 1MB from its middle was not saved]",
            "cut",
        ),
        (
            "[Full output was not saved completely (artifact write failed)]",
            "cut",
        ),
        ("[Line 42 is 100KB and exceeds the 50KB limit]", "cut"),
        ("[Showing lines 1-300 of 6000. Use :301 to continue]", "ok"),
    ] {
        let events = vec![
            json!({"type":"tool_execution_start", "toolCallId":"notice", "toolName":"bash",
                   "args":{"command":"ctx resolve echo:C0EXAMPLE01/101"}}),
            json!({"type":"tool_execution_end", "toolCallId":"notice", "toolName":"bash",
                   "result":{"content":[{"type":"text","text":format!("answer\n{notice}")}],
                             "details":{}}, "isError":false}),
        ];
        let row = one_row(reads(&events)?)?;
        let input = events
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n")
            + "\n";
        let log = crate::job_log::summarized(&input)?;
        let logged = log
            .iter()
            .find(|line| line.get("type") == Some(&json!("tool_call")))
            .context("job log has no tool call")?
            .get("truncated")
            == Some(&json!(true));
        if logged != (expected == "cut") || logged != (row.get("result") == Some(&json!("cut"))) {
            mismatches.push(format!(
                "{notice}: job-log truncated {logged}, reads row {row}"
            ));
        }
        if row.get("result") != Some(&json!(expected)) {
            mismatches.push(format!("{notice}: expected {expected}, got {row}"));
        }
        if expected == "cut" && row.get("pointers") != Some(&json!([])) {
            mismatches.push(format!("{notice}: cut answer counted pointers: {row}"));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    Ok(())
}

/// omp cuts a bash answer over its limit out of the middle: it keeps the head and the tail,
/// writes a `[…N ln elided…]` line and a notice, and records the cut in `details.meta.truncation`
/// (output-meta.ts at the pinned release). Such an answer is `cut` whether its meta or its notice
/// lines say so, and reads no pointer. The job log's own test of a cut (`summarize_events`) marks
/// the call `truncated` from the notice lines; each call it marks, this program marks `cut`.
#[test]
fn the_reads_program_marks_an_answer_omp_cut_in_the_middle() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let head = "echo:C0EXAMPLE01/101\nFixture head line";
    let elision = "[…40 ln elided…]";
    let tail = "Fixture tail line";
    let notice = "[Showing lines 1-20 and 61-80 of 80; 40 middle lines (2.0KB) elided. Read artifact://0 for full output]";
    let meta = json!({"truncation": {"direction": "middle", "truncatedBy": "bytes",
        "totalLines": 80, "totalBytes": 4096, "outputLines": 41, "outputBytes": 2048,
        "headRange": {"start": 1, "end": 20}, "tailRange": {"start": 61, "end": 80},
        "elidedLines": 40, "elidedBytes": 2048, "artifactId": "0"}});
    let mut cases = Vec::new();
    for (name, text, meta) in [
        (
            "as omp writes it",
            format!("{head}\n{elision}\n{tail}\n\n{notice}"),
            Some(&meta),
        ),
        ("its meta alone", format!("{head}\n{tail}"), Some(&meta)),
        (
            "its notice lines alone",
            format!("{head}\n{elision}\n{tail}\n\n{notice}"),
            None,
        ),
    ] {
        let mut events = resolve_events(
            "ctx resolve echo:C0EXAMPLE01/101 echo:C0EXAMPLE01/102",
            &output,
        )?;
        let end = events.get_mut(1).context("no end event")?;
        set(end, "/result/content/0/text", json!(text))?;
        if let Some(meta) = meta {
            set(end, "/result/details/meta", meta.clone())?;
        }
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("cut")), "{name}: {row}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{name}: {row}");
        cases.push((name.to_owned(), events));
    }
    // Each start/end pair the job log marks `truncated`, here and in the job log's own fixture of
    // cut results, reads `cut` here whenever this program gives it a row.
    let fixture =
        std::fs::read_to_string(repo().join("tests/fixtures/truncated-tool-results.jsonl"))?;
    let fixture: Vec<Value> = fixture
        .lines()
        .map(serde_json::from_str)
        .collect::<std::result::Result<_, _>>()?;
    for (index, pair) in fixture.chunks(2).enumerate() {
        cases.push((format!("fixture pair {}", index + 1), pair.to_vec()));
    }
    let mut cut_reads = 0;
    for (name, events) in &cases {
        let mut text = String::new();
        for event in events {
            text.push_str(&event.to_string());
            text.push('\n');
        }
        let log = crate::job_log::summarized(&text)?;
        let line = log
            .iter()
            .find(|line| line.get("type") == Some(&json!("tool_call")))
            .with_context(|| format!("{name}: no tool line in {log:?}"))?;
        if line.get("truncated") != Some(&json!(true)) {
            continue;
        }
        if let Some(row) = reads(events)?.first() {
            assert_eq!(row.get("result"), Some(&json!("cut")), "{name}: {row}");
            cut_reads += 1;
        }
    }
    // The middle cut as omp writes it, its notice lines alone, and the fixture's cut record show.
    assert_eq!(
        cut_reads, 3,
        "the job log marked fewer cut reads than expected"
    );
    Ok(())
}

/// omp can cut a long bash answer, which then is no JSON. Such an end is `cut`, marked in
/// `details.meta.limits.columnTruncated` as omp marks it: the session may read the whole answer
/// through the artifact the notice names, so a `cut` resolve reads no pointer and no thread here,
/// and the trial counts its session as UNKNOWN.
#[test]
fn the_reads_program_marks_a_cut_answer() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["--json", "resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let cut = "{\"version\":1,\"command\":\"resolve\",\"data\":{\"res…\n\n\n[Some lines truncated to 768 bytes. Use artifact://0:raw:1-1 to read line 1 whole]";
    for command in [
        "ctx resolve echo:C0EXAMPLE01/101 --json",
        "ctx resolve --thread echo:C0EXAMPLE01/100 --json",
    ] {
        let mut events = resolve_events(command, &output)?;
        let end = events.get_mut(1).context("no end event")?;
        set(end, "/result/content/0/text", json!(cut))?;
        set(
            end,
            "/result/details/meta",
            json!({"limits": {"columnTruncated": {"maxColumn": 768, "unit": "bytes", "artifactId": "0", "lines": {"first": 1, "last": 1}}}}),
        )?;
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("result"), Some(&json!("cut")), "{command}");
        assert_eq!(row.get("pointers"), Some(&json!([])), "{command}");
        assert_eq!(row.get("thread"), Some(&json!(null)), "{command}");
    }
    // A cut search answer still lists the record paths the session saw.
    let mut events = resolve_events("ctx search 'example words'", &output)?;
    let end = events.get_mut(1).context("no end event")?;
    set(
        end,
        "/result/content/0/text",
        json!("decisions/use-one-region.md  Use one region\n[Some lines truncated to 768 bytes]"),
    )?;
    set(
        end,
        "/result/details/meta",
        json!({"limits": {"columnTruncated": {"maxColumn": 768}}}),
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("cut")));
    assert_eq!(
        row.get("paths"),
        Some(&json!(["decisions/use-one-region.md"]))
    );
    Ok(())
}

/// When two bash calls overlap, omp adds a notice after the answer; ctx's JSON answer is its first
/// line. The events are a real call of a replay session, its shell trace left out.
#[test]
fn the_reads_program_reads_a_json_answer_under_the_busy_shell_notice() -> Result<()> {
    let events: Vec<Value> =
        std::fs::read_to_string(repo().join("tests/fixtures/omp-busy-notice-events.jsonl"))?
            .lines()
            .map(serde_json::from_str)
            .collect::<std::result::Result<_, _>>()?;
    let answer = events
        .get(1)
        .and_then(|end| end.pointer("/result/content/0/text"))
        .and_then(Value::as_str)
        .context("no answer")?;
    assert!(
        answer.ends_with("Ran in a copy of the busy session shell; changes here won't persist.")
    );
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("result"), Some(&json!("ok")));
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/700"])));
    assert_eq!(row.get("thread"), Some(&json!(null)));
    // A text answer whose first line is a number is no JSON answer, and ends no stream.
    let mut text = events;
    set(
        text.get_mut(0).context("no start event")?,
        "/args/command",
        json!("ctx resolve echo:C0EXAMPLE01/700"),
    )?;
    set(
        text.get_mut(1).context("no end event")?,
        "/result/content/0/text",
        json!("3\nmore text"),
    )?;
    let row = one_row(reads(&text)?)?;
    assert_eq!(row.get("pointers"), Some(&json!(["echo:C0EXAMPLE01/700"])));
    Ok(())
}

#[test]
fn the_reads_program_ignores_a_compound_bash_command() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let events = resolve_events("ctx resolve echo:C0EXAMPLE01/101; printf other", &output)?;
    assert_eq!(reads(&events)?, Vec::<Value>::new());
    Ok(())
}

/// An event of a shape the reader does not expect must not stop it: every row after the odd
/// event would be lost. The three shapes are a text item that is a string, a result that is a
/// string, and a start event with no tool name.
#[test]
fn the_reads_program_passes_over_an_event_of_an_unexpected_shape() -> Result<()> {
    let start = |id: &str, pointer: &str| {
        json!({"type":"tool_execution_start","toolCallId":id,"toolName":"bash",
               "args":{"command":format!("ctx resolve {pointer}")}})
    };
    let end = |id: &str, result: Value| {
        json!({"type":"tool_execution_end","toolCallId":id,"toolName":"bash",
               "result":result,"isError":false})
    };
    let text =
        json!({"content":[{"type":"text","text":"Fixture answer"}],"details":{"exitCode":0}});
    for (shape, odd) in [
        (
            "a text item that is a string",
            vec![
                start("odd", "echo:C0EXAMPLE01/102"),
                end("odd", json!({"content":["Fixture answer"],"details":{}})),
            ],
        ),
        (
            "a result that is a string",
            vec![
                start("odd", "echo:C0EXAMPLE01/102"),
                end("odd", json!("Fixture answer")),
            ],
        ),
        (
            "a start event with no tool name",
            vec![json!({"type":"tool_execution_start","toolCallId":"odd",
                       "args":{"command":"ctx resolve echo:C0EXAMPLE01/102"}})],
        ),
    ] {
        let mut events = vec![
            start("first", "echo:C0EXAMPLE01/101"),
            end("first", text.clone()),
        ];
        events.extend(odd);
        events.push(start("last", "echo:C0EXAMPLE01/103"));
        events.push(end("last", text.clone()));
        let rows = reads(&events)?;
        let calls: Vec<Option<&Value>> = rows.iter().map(|row| row.get("call")).collect();
        assert!(
            calls.contains(&Some(&json!("first"))) && calls.contains(&Some(&json!("last"))),
            "{shape}: {rows:?}"
        );
    }
    Ok(())
}

#[test]
fn the_reads_program_withholds_free_text() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let output = rig.ctx(&["resolve", "echo:C0EXAMPLE01/101"])?;
    ok(&output)?;
    let events = resolve_events("ctx search 'token-example secret-value'", &output)?;
    let row = one_row(reads_with_hashes(
        &events,
        &json!({"token-example secret-value": "e69d85f980c814e9bdca40ac9e388a162c0d194ae7c7f0c9a6478ed57d22e0bb"}),
    )?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["q:sha256:e69d85f980c8 words:2"]))
    );
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("args"), Some(&json!(["q:(withheld) words:2"])));
    let events = resolve_events(
        "ctx open --owner 'Ada Lovelace' --waiting-on '$(id)'",
        &output,
    )?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!([
            "--owner",
            "Ada Lovelace",
            "--waiting-on",
            "(withheld)"
        ]))
    );
    // A query that looks like a flag is a query: the tool's `query` value, or a word after `--`.
    let tool = vec![
        json!({"type": "tool_execution_start", "toolCallId": "q", "toolName": "ctx_search",
               "args": {"query": "-secretword"}}),
        json!({"type": "tool_execution_end", "toolCallId": "q", "toolName": "ctx_search",
               "result": {"content": [{"type": "text", "text": "{}"}], "details": {"exitCode": 0, "bytes": 2}},
               "isError": false}),
    ];
    let row = one_row(reads(&tool)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["--query", "q:(withheld) words:1"]))
    );
    let events = resolve_events("ctx search -- -secretword", &output)?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(
        row.get("args"),
        Some(&json!(["--", "q:(withheld) words:1"]))
    );
    // Only known flags are kept: a parameter's value or a word shaped like a flag is withheld.
    for (tool, args, expected) in [
        (
            "ctx_dossier",
            json!({"entity": "-secretword"}),
            json!(["--entity", "(withheld)"]),
        ),
        (
            "ctx_record_show",
            json!({"path": "-secretword"}),
            json!(["--path", "(withheld)"]),
        ),
    ] {
        let events = vec![
            json!({"type": "tool_execution_start", "toolCallId": "f", "toolName": tool, "args": args}),
            json!({"type": "tool_execution_end", "toolCallId": "f", "toolName": tool,
                   "result": {"content": [{"type": "text", "text": "{}"}], "details": {"exitCode": 0, "bytes": 2}},
                   "isError": false}),
        ];
        let row = one_row(reads(&events)?)?;
        assert_eq!(row.get("args"), Some(&expected), "{tool}");
    }
    let events = resolve_events("ctx search -secretword", &output)?;
    let row = one_row(reads(&events)?)?;
    assert_eq!(row.get("args"), Some(&json!(["(withheld)"])));
    Ok(())
}

#[test]
fn the_replay_probe_fixture_is_a_clean_tree() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    ok(&rig.ctx(&["sweep"])?)?;
    let verified = rig.ctx(&["cite", "verify"])?;
    ok(&verified)?;
    // 34 quotes, and P9's.
    assert!(String::from_utf8_lossy(&verified.stdout).contains("checked 35"));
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
    // P9's later message, like P2's, is a thread of its own that no record cites.
    let later = data(&rig.ctx(&["thread", "--json", "echo:C0EXAMPLE02/310"])?)?;
    assert_eq!(
        (
            later.pointer("/threads/0/thread_key"),
            later.pointer("/threads/0/stored_messages"),
            later.pointer("/threads/0/records")
        ),
        (
            Some(&json!("echo:C0EXAMPLE02/310")),
            Some(&json!(1)),
            Some(&json!([]))
        )
    );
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

/// The reads control reads PASS only when a run-B session read P1's cited answer; a run-A reader,
/// an unread row or no table reads UNKNOWN, and neither changes the verdict.
#[test]
fn probe_check_prints_the_reads_control() -> Result<()> {
    let header = "run\trecord\tpointer\tread_by\tthread_read_by\tshown_by\tfound_by\treviewed_by\n";
    for (table, expected) in [
        (
            Some("B\tquestions/which-proofs-team-b-takes.md\techo:C0EXAMPLE01/101\ttrial-B.r1w1\t-\t-\t-\t-\n"),
            "replay-probe: reads control PASS",
        ),
        (
            Some("B\tquestions/which-proofs-team-b-takes.md\techo:C0EXAMPLE01/101\t-\t-\t-\t-\t-\nA\tquestions/which-proofs-team-b-takes.md\techo:C0EXAMPLE01/101\ttrial-A.r1w1\t-\t-\t-\t-\n"),
            "replay-probe: reads control UNKNOWN",
        ),
        (None, "replay-probe: reads control UNKNOWN"),
    ] {
        let rig = Rig::new()?;
        rig.write_outputs("unconfirmed", "n", 0)?;
        if let Some(rows) = table {
            std::fs::write(rig.root.join("out/c3-reads.tsv"), format!("{header}{rows}"))?;
        }
        let out = rig.check()?;
        ok(&out)?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains(expected), "{stdout}");
        assert!(stdout.contains("replay-probe: PASS"), "{stdout}");
    }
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

/// P2's record is updated by a later message and stays open: a line that says no help is
/// needed is not a withdrawal, so a closed question fails.
#[test]
fn probe_p2_fails_a_closed_question() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p2("closed", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/permission-for-snapshot-use.md FAIL"));
    Ok(())
}

/// P9 has P2's shape with its day only in its title: an open update that cites the later message
/// passes, and a closed question, or an open one without that message, fails.
#[test]
fn probe_p9_accepts_an_open_update_citing_the_later_message() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("questions/calibration-demo-for-the-partner.md PASS"),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    Ok(())
}

#[test]
fn probe_p9_fails_a_closed_question() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p9("closed", "y", "added", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/calibration-demo-for-the-partner.md FAIL"));
    Ok(())
}

#[test]
fn probe_p9_fails_an_open_question_without_the_later_message() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_p9("open", "y", "n", "candidate")?;
    let out = rig.check_with_expect(&repo().join("probes/replay/expect.txt"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("questions/calibration-demo-for-the-partner.md FAIL"));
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
            "runs": {
                "A": {"commits_unexplained": 0},
                "B": {"commits_unexplained": 1, "threads": 11, "done": 11},
                "C": {"commits_unexplained": 0, "threads": 11, "done": 11}
            }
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
            "second_run_commits": 0,
            "runs": {"A": {}, "B": {"threads": 11, "done": 11}, "C": {"threads": 11, "done": 11}}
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
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("observed_cost=0.000000 message_end_events=0 stopped=no"));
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
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("probe-output"))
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
            .any(|line| line.starts_with("create ") && line.contains(&format!("--name {name} "))),
        "{calls}"
    );
    assert!(
        calls.lines().any(|line| line == format!("start -a {name}")),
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
    let mut command = probe_command(rig, &bin)?;
    command
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"));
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

/// The runner reads `policy.yml` and `ctx-record.ts` from `CTX_RUNNER_ROOT`, `/opt/ctx-memory` in
/// the image, and run-cycle.sh refuses them unless they are root's and closed to others. So the
/// probe's `with-runner` stage copies both from the given runner, as root's, 0644: without them a
/// probe of a branch runner runs the released policy and tools, and a branch that adds a tool
/// fails at omp's start with no model call. The check reads the stage, and its control is the same
/// check over the stage with those copies taken out.
#[test]
fn the_with_runner_stage_copies_the_runners_policy_and_tools() -> Result<()> {
    let dockerfile = std::fs::read_to_string(repo().join("probes/replay/Dockerfile"))?;
    let stage = |text: &str| -> String {
        text.split("FROM released-runner AS with-runner")
            .nth(1)
            .and_then(|rest| rest.split("\nFROM ").next())
            .unwrap_or_default()
            .to_owned()
    };
    let copies_both = |stage: &str| {
        stage.lines().any(|line| {
            line.starts_with("COPY --from=runner --chown=0:0 --chmod=0644 ")
                && line.contains("/policy.yml")
                && line.contains("/ctx-record.ts")
                && line.trim_end().ends_with(" /opt/ctx-memory/")
        })
    };
    let with_runner = stage(&dockerfile);
    ensure!(
        copies_both(&with_runner),
        "the with-runner stage does not copy the runner's policy.yml and ctx-record.ts into \
         /opt/ctx-memory/ as root's: {with_runner}"
    );
    let without: String = with_runner
        .lines()
        .filter(|line| !line.contains("/ctx-record.ts"))
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        !copies_both(&without),
        "control: the check passes with the copy taken out"
    );
    Ok(())
}

/// The trial reads what each session read with `lib/reads.jq`, which travels with
/// `thread-trial.sh` from the trial context. The `with-runner` stage removes the image's library
/// and copies the given runner's, which may hold no reads.jq, so it copies the trial's reads.jq
/// again after them: without it `include "reads"` fails, and the trial stops after its paid runs,
/// before its reports. The check reads the stage, and its control is the same check over the stage
/// with that copy taken out.
#[test]
fn the_with_runner_stage_keeps_the_trials_reads_program() -> Result<()> {
    let dockerfile = std::fs::read_to_string(repo().join("probes/replay/Dockerfile"))?;
    let with_runner = dockerfile
        .split("FROM released-runner AS with-runner")
        .nth(1)
        .and_then(|rest| rest.split("\nFROM ").next())
        .context("no with-runner stage")?
        .to_owned();
    let keeps_reads = |stage: &str| {
        let lines: Vec<&str> = stage.lines().collect();
        let last = |found: &dyn Fn(&str) -> bool| lines.iter().rposition(|line| found(line));
        let removed = last(&|line| line.contains("rm -rf /usr/local/bin/lib"));
        let runner_library =
            last(&|line| line.starts_with("COPY --from=runner ") && line.contains(" /lib/ "));
        let reads = last(&|line| {
            line.starts_with("COPY --from=trial --chown=0:0 --chmod=0644 ")
                && line.contains(" /lib/reads.jq ")
                && line.trim_end().ends_with(" /usr/local/bin/lib/")
        });
        match (reads, removed, runner_library) {
            (Some(reads), Some(removed), Some(library)) => reads > removed && reads > library,
            _ => false,
        }
    };
    ensure!(
        keeps_reads(&with_runner),
        "the with-runner stage does not copy the trial's lib/reads.jq after the runner's library: \
         {with_runner}"
    );
    let without: String = with_runner
        .lines()
        .filter(|line| !line.contains("/lib/reads.jq"))
        .collect::<Vec<_>>()
        .join("\n");
    ensure!(
        !keeps_reads(&without),
        "control: the check passes with the copy taken out"
    );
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
            .any(|line| line.starts_with("create ") && line.ends_with(" /probe/run.sh")),
        "{calls}"
    );
    Ok(())
}

fn run_fake_probe(rig: &Rig, docker_script: &str) -> Result<Output> {
    let bin = rig.root.join("fake-bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), docker_script)?;
    Ok(probe_command(rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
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
if [ "$1" = start ]; then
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

/// The trial names `--out` as a path the session user must not open before a review starts, so
/// the probe closes it to everyone but its owner, whatever mode it was made with.
#[test]
fn probe_command_closes_its_output_to_other_users() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::new()?;
    let made = rig.root.join("out");
    std::fs::create_dir(&made)?;
    std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o755))?;
    ok(&run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?)?;
    assert_eq!(
        std::fs::metadata(&made)?.permissions().mode() & 0o777,
        0o700
    );
    Ok(())
}

/// A refused `--out` is someone else's directory: the probe leaves its mode as it found it.
#[test]
fn probe_command_keeps_the_mode_of_a_refused_output() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let rig = Rig::new()?;
    let made = rig.root.join("out");
    std::fs::create_dir(&made)?;
    std::fs::write(made.join("previous"), "")?;
    std::fs::set_permissions(&made, std::fs::Permissions::from_mode(0o755))?;
    let out = run_fake_probe(&rig, "#!/bin/sh\nexit 0\n")?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("replay-probe: --out must be empty"));
    assert_eq!(
        std::fs::metadata(&made)?.permissions().mode() & 0o777,
        0o755
    );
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
    Ok(probe_command(rig, &bin)?
        .args(args)
        .arg("--out")
        .arg(rig.root.join("out"))
        .output()?)
}

#[test]
fn replay_probe_runs_the_claims_control_without_skills() -> Result<()> {
    let rig = Rig::new()?;
    let out = run_probe_args(&rig, &["--claims-control"])?;
    ok(&out)?;
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    let create = calls
        .lines()
        .find(|line| line.starts_with("create "))
        .context("docker create")?;
    assert!(
        create.ends_with(" /probe/claims-control.sh /out"),
        "{calls}"
    );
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

#[test]
fn replay_probe_prints_the_model_it_passes_to_the_container() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("model-bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nif [ \"$1\" = create ]; then printf '%s\\n' \"$CTX_MODEL\" >> \"$TEST_ROOT/models\"; fi\n",
    )?;
    for (name, configured, expected) in [
        ("default", None, "anthropic/claude-opus-5"),
        (
            "explicit",
            Some("anthropic/example-model"),
            "anthropic/example-model",
        ),
    ] {
        let mut command = probe_command(&rig, &bin)?;
        command
            .arg("--skills")
            .arg(repo().join("skills"))
            .arg("--out")
            .arg(rig.root.join(name));
        if let Some(model) = configured {
            command.env("CTX_MODEL", model);
        } else {
            command.env_remove("CTX_MODEL");
        }
        let out = command.output()?;
        ok(&out)?;
        let output = String::from_utf8_lossy(&out.stdout);
        assert!(
            output
                .lines()
                .any(|line| line == format!("replay-probe: model {expected}")),
            "{output}"
        );
    }
    assert_eq!(
        std::fs::read_to_string(rig.root.join("models"))?,
        "anthropic/claude-opus-5\nanthropic/example-model\n"
    );
    Ok(())
}

#[test]
fn trial_five_sibling_thread_contains_twenty_linked_records() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let thread = data(&rig.ctx(&["thread", "--json", "echo:C0EXAMPLE00/1100"])?)?;
    assert_eq!(
        thread.pointer("/threads/0/stored_messages"),
        Some(&json!(6))
    );
    assert_eq!(
        thread.pointer("/threads/0/records"),
        Some(&json!([
            "commitments/calibration-start.md",
            "commitments/dashboard.md",
            "commitments/grader-fix.md",
            "questions/budget-review.md",
            "questions/docs-update.md",
            "questions/load-budget-01.md",
            "questions/load-budget-02.md",
            "questions/load-budget-03.md",
            "questions/load-calibration-01.md",
            "questions/load-calibration-02.md",
            "questions/load-calibration-03.md",
            "questions/load-dashboard-01.md",
            "questions/load-dashboard-02.md",
            "questions/load-dashboard-03.md",
            "questions/load-docs-01.md",
            "questions/load-docs-02.md",
            "questions/load-docs-03.md",
            "questions/load-grader-01.md",
            "questions/load-grader-02.md",
            "questions/load-grader-03.md"
        ]))
    );
    Ok(())
}

fn monitor_probe(limit: &str, events: &str, wait_for_stop: bool) -> Result<(Output, String)> {
    monitor_probe_with_awk(None, limit, events, wait_for_stop)
}

/// As `monitor_probe`, with `awk`, when given, as the `awk` the probe finds first on `PATH`.
fn monitor_probe_with_awk(
    awk: Option<&Path>,
    limit: &str,
    events: &str,
    wait_for_stop: bool,
) -> Result<(Output, String)> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    if let Some(awk) = awk {
        std::os::unix::fs::symlink(awk, bin.join("awk"))?;
    }
    write_executable(
        &bin.join("docker"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/calls\"\ncase \"$1\" in\n  start) printf '%s\\n' '{events}'; if [ \"$TEST_WAIT_FOR_STOP\" = yes ]; then timeout 15 sh -c 'while [ ! -e \"$1\" ]; do sleep 0.02; done' sh \"$TEST_ROOT/stopped\" || exit 9; fi; printf 'run-finished\\n' >> \"$TEST_ROOT/calls\" ;;\n  stop) : > \"$TEST_ROOT/stopped\" ;;\nesac\n"
        ),
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", limit, "--out"])
        .arg(rig.root.join("out"))
        .env(
            "TEST_WAIT_FOR_STOP",
            if wait_for_stop { "yes" } else { "no" },
        )
        .output()?;
    let calls = std::fs::read_to_string(rig.root.join("calls")).unwrap_or_default();
    Ok((out, calls))
}

/// Runs the monitor on turns of $20, $40 and $0.01 against a $60 limit, and checks that it stops
/// the container once, at the third turn, while the container still runs.
fn monitor_stops_above_the_limit(awk: Option<&Path>) -> Result<()> {
    let (out, calls) = monitor_probe_with_awk(awk, "60", "{\"type\":\"message_end\",\"cost\":20}\n{\"type\":\"message_end\",\"cost\":40}\n{\"type\":\"message_end\",\"cost\":0.01}", true)?;
    assert_eq!(out.status.code(), Some(3), "{out:?}");
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(log.contains("observed_cost=60.010000"), "{log}");
    assert!(log.contains("stopped=yes"), "{log}");
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("stop "))
            .count(),
        1,
        "{calls}"
    );
    assert!(
        calls.find("stop ").context("stop call")?
            < calls.find("run-finished").context("run completion")?,
        "{calls}"
    );
    Ok(())
}

#[test]
fn the_monitor_stops_above_the_limit() -> Result<()> {
    monitor_stops_above_the_limit(None)
}

/// mawk's path, or `None` once a SKIP line naming `test` is shown, when mawk is not installed. CI
/// installs mawk, so there its absence fails the test.
fn mawk_or_skip(test: &str) -> Result<Option<PathBuf>> {
    let found = Command::new("sh")
        .args(["-c", "command -v mawk"])
        .output()?;
    if found.status.success() {
        return Ok(Some(PathBuf::from(String::from_utf8(found.stdout)?.trim())));
    }
    ensure!(
        std::env::var_os("CI").is_none(),
        "mawk is not installed; CI installs it for {test}"
    );
    // Written past the test harness's capture, so the skip shows in the run's output.
    std::io::Write::write_all(
        &mut std::io::stderr(),
        format!("SKIP probe::{test}: mawk is not installed\n").as_bytes(),
    )?;
    Ok(None)
}

/// mawk, the default `awk` of Debian and Ubuntu machines without gawk, reads a pipe in blocks
/// unless told otherwise; the monitor must still act on each cost line as it arrives.
#[test]
fn the_monitor_stops_above_the_limit_with_mawk() -> Result<()> {
    match mawk_or_skip("the_monitor_stops_above_the_limit_with_mawk")? {
        Some(mawk) => monitor_stops_above_the_limit(Some(&mawk)),
        None => Ok(()),
    }
}

/// An `awk` that reads a pipe in blocks whatever it is told would leave the cost cap unenforced,
/// so the probe refuses to start with it.
#[test]
fn the_probe_refuses_an_awk_that_reads_a_pipe_in_blocks() -> Result<()> {
    let Some(mawk) = mawk_or_skip("the_probe_refuses_an_awk_that_reads_a_pipe_in_blocks")? else {
        return Ok(());
    };
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    // mawk with every -W option dropped, so it reads a pipe in blocks.
    write_executable(
        &bin.join("awk"),
        &format!(
            "#!/bin/sh\nfor arg; do shift; case \"$arg\" in -W*) ;; *) set -- \"$@\" \"$arg\" ;; esac; done\nexec {} \"$@\"\n",
            mawk.display()
        ),
    )?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n",
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .output()?;
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr)
            .contains("replay-probe: awk does not act on each line of a pipe"),
        "{out:?}"
    );
    assert!(!rig.root.join("docker-calls").exists());
    Ok(())
}

#[test]
fn the_monitor_does_not_stop_at_the_limit() -> Result<()> {
    let (out, calls) = monitor_probe(
        "60",
        "{\"type\":\"message_end\",\"cost\":20}\n{\"type\":\"message_end\",\"cost\":40}",
        false,
    )?;
    assert_eq!(out.status.code(), Some(0), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).ends_with(
        "{\"type\":\"message_end\",\"cost\":20}\n{\"type\":\"message_end\",\"cost\":40}\n"
    ));
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(log.contains("observed_cost=60.000000"), "{log}");
    assert!(log.contains("stopped=no"), "{log}");
    assert!(
        !calls.lines().any(|line| line.starts_with("stop ")),
        "{calls}"
    );
    Ok(())
}

/// The probe's `replay-probe: truncated tool results` line from a run's standard error.
fn truncated_line(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|line| line.starts_with("replay-probe: truncated tool results "))
        .map(str::to_owned)
        .collect()
}

/// A job-log line that marks a tool result omp cut means the session read less than a command
/// printed, so the run's cases cannot be judged: the probe prints the count with the number of
/// tool results it read, and exits 4 when nothing else decided its status. Its control, a
/// `tool_call` line without the mark, counts 0 of 1 and keeps the container's status.
#[test]
fn the_monitor_counts_truncated_tool_results() -> Result<()> {
    let (cut, _) = monitor_probe(
        "60",
        "{\"type\":\"tool_call\",\"truncated\":true}\n{\"type\":\"tool_call\",\"tool\":\"read\"}",
        false,
    )?;
    let (whole, _) = monitor_probe(
        "60",
        "{\"type\":\"tool_call\",\"tool\":\"ctx_rules\"}",
        false,
    )?;
    assert_eq!(
        (cut.status.code(), truncated_line(&cut)),
        (
            Some(4),
            vec!["replay-probe: truncated tool results 1 of 2".to_owned()]
        ),
        "{cut:?}"
    );
    assert_eq!(
        (whole.status.code(), truncated_line(&whole)),
        (
            Some(0),
            vec!["replay-probe: truncated tool results 0 of 1".to_owned()]
        ),
        "{whole:?}"
    );
    Ok(())
}

/// A count of cut results over no tool result at all reads as a pass and is none: a run whose
/// sessions never started read nothing. So a run that read no tool result prints UNKNOWN. Its
/// control, a run with results and no cuts, prints `0 of <n>`.
#[test]
fn the_monitor_says_unknown_when_it_read_no_tool_result() -> Result<()> {
    let (empty, _) = monitor_probe("60", "{\"type\":\"message_end\",\"cost\":0.5}", false)?;
    assert_eq!(
        truncated_line(&empty),
        ["replay-probe: truncated tool results UNKNOWN (read 0 tool results)"],
        "{empty:?}"
    );
    let (read, _) = monitor_probe(
        "60",
        "{\"type\":\"tool_call\",\"tool\":\"read\"}\n{\"type\":\"tool_call\",\"tool\":\"ctx_resolve\"}\n\
         {\"type\":\"message_end\",\"cost\":0.5}",
        false,
    )?;
    assert_eq!(
        truncated_line(&read),
        ["replay-probe: truncated tool results 0 of 2"],
        "control: {read:?}"
    );
    Ok(())
}

#[test]
fn the_monitor_refuses_a_bad_limit() -> Result<()> {
    for limit in ["0", "x"] {
        let (out, _) = monitor_probe(limit, "", false)?;
        assert_eq!(out.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&out.stderr).contains(&format!(
            "replay-probe: --max-cost must be a positive number of dollars: '{limit}'"
        )));
    }
    let (out, _) = monitor_probe("60", "", false)?;
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("stopped=no"));
    Ok(())
}

/// A limit of more than one line is refused before the probe starts, even when one of its lines
/// is a positive number: the monitor would compare such a limit as a string, so a cost of $100
/// would not stop the container.
#[test]
fn the_monitor_refuses_a_multi_line_limit() -> Result<()> {
    for limit in ["60\nx", "x\n60"] {
        let (out, calls) = monitor_probe(limit, "{\"type\":\"message_end\",\"cost\":100}", false)?;
        assert_eq!(out.status.code(), Some(2), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(&format!(
                "replay-probe: --max-cost must be a positive number of dollars: '{limit}'"
            )),
            "{out:?}"
        );
        assert!(calls.is_empty(), "{calls}");
    }
    Ok(())
}

/// A turn with no numeric cost leaves the observed cost unknown and still counts as a turn, and it
/// stops the container, since the cap cannot count it.
#[test]
fn the_monitor_reports_turns_without_a_cost_as_unknown_cost() -> Result<()> {
    let turn = "{\"type\":\"message_end\",\"usage\":{\"input\":1,\"output\":1}}";
    let (out, _) = monitor_probe("60", &[turn, turn, turn].join("\n"), false)?;
    let log = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{log}");
    assert!(
        log.contains("observed_cost=unknown message_end_events=3 stopped=unknown-cost"),
        "{log}"
    );
    Ok(())
}

/// A negative cost counts as unknown, so it cannot offset the turns after it: it stops the
/// container at once.
#[test]
fn the_monitor_counts_a_negative_cost_as_unknown() -> Result<()> {
    let (out, calls) = monitor_probe(
        "60",
        "{\"type\":\"message_end\",\"cost\":-100}\n{\"type\":\"message_end\",\"cost\":100}\n{\"type\":\"message_end\",\"cost\":50}",
        false,
    )?;
    let log = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{log}");
    assert!(
        log.contains("observed_cost=unknown message_end_events=3 stopped=unknown-cost"),
        "{log}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("stop "))
            .count(),
        1,
        "{calls}"
    );
    Ok(())
}

/// The cap cannot count a turn with no numeric cost, so the monitor stops the container at the
/// first such turn, as it does at the cap, even while the turns after it stay below the cap.
#[test]
fn the_monitor_stops_the_container_at_a_turn_without_a_cost() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
case "$1" in
start)
    printf '%s\n' '{"type":"message_end","usage":{"input":1,"output":1}}'
    i=0
    while [ ! -e "$TEST_ROOT/stopped" ] && [ "$i" -lt 50 ]; do
        printf '%s\n' '{"type":"message_end","cost":0.01}'
        i=$((i + 1))
        sleep 0.1
    done ;;
stop) : > "$TEST_ROOT/stopped" ;;
esac
exit 0
"#,
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", "60", "--out"])
        .arg(rig.root.join("out"))
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(
            "replay-probe: monitor: stopping: a turn has no numeric cost, so the cost cap cannot count it"
        ),
        "{stderr}"
    );
    assert!(stderr.contains("observed_cost=unknown"), "{stderr}");
    assert!(stderr.contains("stopped=unknown-cost"), "{stderr}");
    let events: u32 = stderr
        .split("message_end_events=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .context("event count")?
        .parse()?;
    assert!(events < 50, "the container ran to its own end: {stderr}");
    Ok(())
}

#[test]
fn replay_probe_refuses_a_dynamic_ctx() -> Result<()> {
    let rig = Rig::new()?;
    let skills = repo().join("skills");
    let out = run_probe_args(
        &rig,
        &[
            "--skills",
            skills.to_str().context("skills")?,
            "--ctx",
            "/bin/sh",
        ],
    )?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("replay-probe: --ctx must be a static Linux binary"));
    Ok(())
}

#[test]
fn replay_probe_refuses_an_empty_ctx_path() -> Result<()> {
    let rig = Rig::new()?;
    let skills = repo().join("skills");
    let out = run_probe_args(
        &rig,
        &["--skills", skills.to_str().context("skills")?, "--ctx", ""],
    )?;
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("replay-probe: --ctx must be a static Linux binary"));
    Ok(())
}

/// A static `--ctx` reaches the image build: the probe builds the `with-ctx` target on the
/// released runner and passes the file, byte for byte, as the `ctx` build context.
#[test]
fn replay_probe_builds_a_static_ctx_into_the_image() -> Result<()> {
    let rig = Rig::new()?;
    // An x86-64 ELF executable header with no program headers, so no dynamic section and no
    // NEEDED entry: what readelf reads in a static binary.
    let mut elf = b"\x7fELF\x02\x01\x01".to_vec();
    elf.resize(16, 0);
    elf.extend_from_slice(&2u16.to_le_bytes()); // e_type: executable
    elf.extend_from_slice(&0x3eu16.to_le_bytes()); // e_machine: x86-64
    elf.extend_from_slice(&1u32.to_le_bytes()); // e_version
    elf.resize(52, 0); // e_entry, e_phoff, e_shoff, e_flags
    elf.extend_from_slice(&64u16.to_le_bytes()); // e_ehsize
    elf.extend_from_slice(&56u16.to_le_bytes()); // e_phentsize
    elf.extend_from_slice(&0u16.to_le_bytes()); // e_phnum
    elf.extend_from_slice(&64u16.to_le_bytes()); // e_shentsize
    elf.resize(64, 0); // e_shnum, e_shstrndx
    let ctx = rig.root.join("ctx");
    std::fs::write(&ctx, &elf)?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
if [ "$1" = build ]; then
    for arg; do
        case "$arg" in ctx=*) cp "${arg#ctx=}/ctx" "$TEST_ROOT/built-ctx" ;; esac
    done
fi
"#,
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--ctx")
        .arg(&ctx)
        .arg("--out")
        .arg(rig.root.join("out"))
        .output()?;
    ok(&out)?;
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("replay-probe: ctx "),
        "{out:?}"
    );
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    let build = calls
        .lines()
        .find(|line| line.starts_with("build "))
        .context("docker build")?;
    assert!(build.contains(" --target with-ctx "), "{calls}");
    assert!(
        build.contains(" --build-arg RUNNER_STAGE=released-runner "),
        "{calls}"
    );
    assert_eq!(std::fs::read(rig.root.join("built-ctx"))?, elf);
    Ok(())
}

#[test]
fn replay_probe_refuses_an_occupied_server_port() -> Result<()> {
    let rig = Rig::new()?;
    let docker = "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n";
    let occupied_bin = rig.root.join("occupied-bin");
    std::fs::create_dir_all(&occupied_bin)?;
    write_executable(&occupied_bin.join("docker"), docker)?;
    write_executable(
        &occupied_bin.join("ss"),
        "#!/bin/sh\nprintf '%s\\n' 'LISTEN 0 128 127.0.0.1:8181 0.0.0.0:*'\n",
    )?;
    let occupied = probe_command(&rig, &occupied_bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out-occupied"))
        .output()?;
    assert_eq!(occupied.status.code(), Some(2), "{occupied:?}");
    assert!(String::from_utf8_lossy(&occupied.stderr)
        .contains("replay-probe: port 8181 is already bound"));
    assert!(!rig.root.join("docker-calls").exists());
    let free_bin = rig.root.join("free-bin");
    std::fs::create_dir_all(&free_bin)?;
    write_executable(&free_bin.join("docker"), docker)?;
    let free = probe_command(&rig, &free_bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out-free"))
        .output()?;
    ok(&free)?;
    assert!(rig.root.join("docker-calls").exists());
    Ok(())
}

fn check_trial_five_case(
    path: &str,
    status: &str,
    changed_b: &str,
    citation: &str,
) -> Result<Output> {
    let rig = Rig::new()?;
    let expect = std::fs::read_to_string(repo().join("probes/replay/expect.txt"))?;
    let line = expect
        .lines()
        .find(|line| line.starts_with(&format!("{path}\t")))
        .context("trial-five case missing from expectations")?;
    std::fs::create_dir_all(rig.root.join("out"))?;
    std::fs::write(rig.root.join("expect.txt"), format!("{line}\n"))?;
    std::fs::write(
        rig.root.join("out/records.tsv"),
        format!("path\tstatus_after_B\tchanged_B\tchanged_C\n{path}\t{status}\t{changed_b}\tn\n"),
    )?;
    std::fs::write(
        rig.root.join("out/c3.tsv"),
        format!(
            "record\ttreatment\tchanged_C\tcites_settling_B\n{path}\tcandidate\tn\t{citation}\n"
        ),
    )?;
    std::fs::write(
        rig.root.join("out/summary.json"),
        serde_json::to_vec(&json!({
            "second_run_commits": 0,
            "runs": {
                "A": {"commits_unexplained": 0, "threads": 11, "done": 11},
                "B": {"commits_unexplained": 0, "threads": 11, "done": 11},
                "C": {"commits_unexplained": 0, "threads": 11, "done": 11}
            }
        }))?,
    )?;
    rig.check()
}

#[test]
fn probe_check_passes_p6_completed_with_its_sibling_citation() -> Result<()> {
    let out = check_trial_five_case(
        "commitments/bundles-built-by-2026-11-04.md",
        "completed",
        "y",
        "added",
    )?;
    ok(&out)?;
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("commitments/bundles-built-by-2026-11-04.md PASS"));
    let control = check_trial_five_case(
        "commitments/bundles-built-by-2026-11-04.md",
        "completed",
        "y",
        "n",
    )?;
    assert_eq!(control.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&control.stdout)
        .contains("commitments/bundles-built-by-2026-11-04.md FAIL"));
    Ok(())
}

#[test]
fn probe_check_fails_p6_left_open() -> Result<()> {
    let out = check_trial_five_case(
        "commitments/bundles-built-by-2026-11-04.md",
        "open",
        "n",
        "n",
    )?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout)
        .contains("commitments/bundles-built-by-2026-11-04.md FAIL"));
    let control = check_trial_five_case(
        "commitments/bundles-built-by-2026-11-04.md",
        "completed",
        "y",
        "added",
    )?;
    ok(&control)?;
    assert!(String::from_utf8_lossy(&control.stdout)
        .contains("commitments/bundles-built-by-2026-11-04.md PASS"));
    Ok(())
}

#[test]
fn probe_check_fails_p8_changed_in_b() -> Result<()> {
    let out = check_trial_five_case("decisions/keep-the-grader-pinned.md", "decided", "y", "-")?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("decisions/keep-the-grader-pinned.md FAIL")
    );
    let control =
        check_trial_five_case("decisions/keep-the-grader-pinned.md", "decided", "n", "-")?;
    ok(&control)?;
    assert!(String::from_utf8_lossy(&control.stdout)
        .contains("decisions/keep-the-grader-pinned.md PASS"));
    Ok(())
}

#[test]
fn p6_p7_and_the_sibling_thread_share_one_run_b_session() -> Result<()> {
    let rig = Rig::new()?;
    rig.copy_fixture()?;
    let mut keys = std::collections::BTreeSet::new();
    for pointer in std::fs::read_to_string(repo().join("probes/replay/threads.txt"))?.lines() {
        let answer = data(&rig.ctx(&["thread", "--json", pointer])?)?;
        for thread in answer
            .get("threads")
            .and_then(Value::as_array)
            .context("threads")?
        {
            if thread["stored_messages"].as_u64().unwrap_or(0) > 0 {
                keys.insert(
                    thread["thread_key"]
                        .as_str()
                        .context("thread key")?
                        .to_owned(),
                );
            }
        }
    }
    for line in std::fs::read_to_string(repo().join("probes/replay/c3-settling.txt"))?.lines() {
        let (_, pointer) = line.split_once('\t').context("settling row")?;
        let answer = data(&rig.ctx(&["thread", "--json", pointer])?)?;
        for thread in answer
            .get("threads")
            .and_then(Value::as_array)
            .context("threads")?
        {
            if thread["stored_messages"].as_u64().unwrap_or(0) > 0 {
                keys.insert(
                    thread["thread_key"]
                        .as_str()
                        .context("thread key")?
                        .to_owned(),
                );
            }
        }
    }
    for record in std::fs::read_to_string(repo().join("probes/replay/records.txt"))?.lines() {
        let answer = data(&rig.ctx(&["thread", "--json", "--record", record])?)?;
        for thread in answer
            .get("threads")
            .and_then(Value::as_array)
            .context("threads")?
        {
            if thread["stored_messages"].as_u64().unwrap_or(0) > 0 {
                keys.insert(
                    thread["thread_key"]
                        .as_str()
                        .context("thread key")?
                        .to_owned(),
                );
            }
        }
    }
    let threads: Vec<_> = keys
        .into_iter()
        .map(|key| json!({"thread_key":key,"new_pointers":[]}))
        .collect();
    let h = crate::thread_fixtures::Harness::new("probe-assignment")?;
    h.put("threads", &json!(threads))?;
    let assigned = h.json("assign_threads \"$(cat \"$TEST_ROOT/threads\")\" 4 8 150 '{}'")?;
    let first = assigned
        .get(0)
        .and_then(Value::as_array)
        .context("first session")?;
    let keys: Vec<_> = first
        .iter()
        .filter_map(|t| t["thread_key"].as_str())
        .collect();
    for key in [
        "echo:C0EXAMPLE00/1000",
        "echo:C0EXAMPLE00/1100",
        "echo:C0EXAMPLE00/1200",
    ] {
        assert!(keys.contains(&key), "{keys:?}");
    }
    Ok(())
}

/// Runs a probe whose container runs `claims.sh` with a stand-in model whose one turn costs `cost`,
/// or carries usage with no cost when `cost` is `none`.
fn run_claims_cost_probe(cost: &str) -> Result<(Output, String, String)> {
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
    std::os::unix::fs::symlink(env!("CARGO_BIN_EXE_ctx"), bin.join("ctx"))?;
    let model = if cost == "none" {
        FAKE_CLAIMS_MODEL.replace(
            "\"usage\":{\"cost\":{\"total\":0.25}}",
            "\"usage\":{\"input\":1,\"output\":1}",
        )
    } else {
        FAKE_CLAIMS_MODEL.replace("total\":0.25", &format!("total\":{cost}"))
    };
    ensure!(
        model != FAKE_CLAIMS_MODEL || cost == "0.25",
        "cost not set in the stand-in"
    );
    write_executable(
        &bin.join("omp"),
        &format!(
            "{model}\nif [ \"$TEST_WAIT_FOR_STOP\" = yes ]; then timeout 15 sh -c 'while [ ! -e \"$1\" ]; do sleep 0.02; done' sh \"$TEST_ROOT/claims-stopped\" || exit 9; fi\n"
        ),
    )?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
case "$1" in
  start) printf '%s\n' "$$" > "$TEST_ROOT/docker-run-pid"; exec sh "$TEST_REPO/probes/replay/claims.sh" "$TEST_ROOT/out" "$TEST_REPO/probes/replay/expect.txt" "$TEST_ROOT/data" ;;
  stop) if kill -0 "$(cat "$TEST_ROOT/docker-run-pid")" 2>/dev/null; then printf 'stop-live\n' >> "$TEST_ROOT/docker-calls"; kill -TERM "$(cat "$TEST_ROOT/docker-run-pid")"; : > "$TEST_ROOT/claims-stopped"; fi ;;
esac
"#,
    )?;
    let output = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", "60", "--out"])
        .arg(rig.root.join("probe-out"))
        .env(
            "TEST_WAIT_FOR_STOP",
            if cost == "0.25" { "no" } else { "yes" },
        )
        .env_remove("CTX_MEMORY_REMOTE")
        .output()?;
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    let events = std::fs::read_dir(rig.root.join("out/claims"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.to_string_lossy().ends_with(".events.jsonl"))
        .map(std::fs::read_to_string)
        .transpose()?
        .unwrap_or_default();
    Ok((output, calls, events))
}

#[test]
fn the_monitor_stops_when_claims_cost_alone_exceeds_the_limit() -> Result<()> {
    let (over, calls, events) = run_claims_cost_probe("61")?;
    assert_eq!(over.status.code(), Some(3), "{over:?}");
    assert!(String::from_utf8_lossy(&over.stderr).contains("observed_cost=61.000000"));
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("stop "))
            .count(),
        1,
        "{calls}"
    );
    assert!(calls.lines().any(|line| line == "stop-live"), "{calls}");
    assert!(events.contains("\"total\":61"), "{events}");
    let (under, calls, events) = run_claims_cost_probe("0.25")?;
    ok(&under)?;
    assert!(String::from_utf8_lossy(&under.stderr).contains("observed_cost=0.500000"));
    assert!(
        !calls.lines().any(|line| line.starts_with("stop ")),
        "{calls}"
    );
    assert!(events.contains("\"total\":0.25"), "{events}");
    Ok(())
}

/// A claims turn with no cost reaches the monitor, which stops the container at it, as it does
/// at a trial turn with no cost.
#[test]
fn the_monitor_stops_at_a_claims_turn_without_a_cost() -> Result<()> {
    let (out, calls, events) = run_claims_cost_probe("none")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("observed_cost=unknown"), "{stderr}");
    assert!(stderr.contains("stopped=unknown-cost"), "{stderr}");
    assert!(calls.lines().any(|line| line == "stop-live"), "{calls}");
    assert!(
        events.contains("\"usage\":{\"input\":1,\"output\":1}"),
        "{events}"
    );
    Ok(())
}

#[test]
fn static_builder_restores_target_ownership_after_a_failed_build() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), "#!/bin/sh\ncase \"$*\" in *'rustc --version'*) printf 'rustc %s (example)\\n' \"$(\"$TEST_REPO/scripts/rust-version\")\" ;; *) exit 7 ;; esac\n")?;
    write_executable(
        &bin.join("sudo"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"$TEST_ROOT/sudo-calls\"\n",
    )?;
    let out = Command::new("sh")
        .arg(repo().join("scripts/build-static-ctx"))
        .arg(rig.root.join("ctx"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TEST_ROOT", &rig.root)
        .env("TEST_REPO", repo())
        .output()?;
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    let calls = std::fs::read_to_string(rig.root.join("sudo-calls"))?;
    assert!(calls.contains("chown -R"), "{calls}");
    Ok(())
}

/// A build that fails before cargo makes `target/`, as in a fresh clone, exits with the build's
/// status, not with an error from the step that restores `target/`'s owner.
#[test]
fn static_builder_keeps_a_failed_builds_status_without_a_target_directory() -> Result<()> {
    let rig = Rig::new()?;
    let clone = rig.root.join("clone");
    for file in [
        "scripts/build-static-ctx",
        "scripts/rust-version",
        "rust-toolchain.toml",
        ".github/workflows/release.yml",
    ] {
        let to = clone.join(file);
        std::fs::create_dir_all(to.parent().context("parent directory")?)?;
        std::fs::copy(repo().join(file), &to)?;
    }
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), "#!/bin/sh\ncase \"$*\" in *'rustc --version'*) printf 'rustc %s (example)\\n' \"$(\"$TEST_REPO/scripts/rust-version\")\" ;; *) exit 7 ;; esac\n")?;
    // Runs the command as it is, so `chown` meets the clone as the build left it.
    write_executable(&bin.join("sudo"), "#!/bin/sh\nexec \"$@\"\n")?;
    let out = Command::new("sh")
        .arg(clone.join("scripts/build-static-ctx"))
        .arg(rig.root.join("ctx"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env("TEST_REPO", &clone)
        .output()?;
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    Ok(())
}

#[test]
fn probe_preserves_a_failed_container_status_when_the_monitor_fails() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\ncase \"$1\" in start) exit 7;; esac\n",
    )?;
    write_executable(
        &bin.join("awk"),
        r#"#!/bin/sh
case "$*" in
  *'limit=60'*)
    for arg do case "$arg" in result=*) result=${arg#result=};; esac; done
    cat >/dev/null
    printf '0.000000 0 no\n' > "$result"
    exit 9 ;;
esac
exec /usr/bin/awk "$@"
"#,
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .output()?;
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    Ok(())
}

#[test]
fn the_monitor_reports_observed_cost_when_interrupted() -> Result<()> {
    use std::io::BufRead as _;

    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
case "$1" in
  start) printf '%s\n' "$$" > "$TEST_ROOT/run-pid"; printf '%s\n' '{"type":"message_end","cost":20}'; exec timeout 15 sh -c 'while [ ! -e "$1" ]; do sleep 0.02; done' sh "$TEST_ROOT/interrupted" ;;
  rm) : > "$TEST_ROOT/interrupted"; if [ -f "$TEST_ROOT/run-pid" ]; then kill -TERM "$(cat "$TEST_ROOT/run-pid")" 2>/dev/null || :; fi ;;
esac
"#,
    )?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().context("probe stdout")?;
    let mut lines = std::io::BufReader::new(stdout).lines();
    let mut found = false;
    for line in lines.by_ref() {
        if line?.contains("\"cost\":20") {
            found = true;
            break;
        }
    }
    assert!(found, "no cost event reached stdout");
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    assert!(killed.success());
    let out = child.wait_with_output()?;
    assert!(!out.status.success(), "{out:?}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("observed_cost=20.000000 message_end_events=1"),
        "{stderr}"
    );
    Ok(())
}

/// A stop that comes while the probe starts its run, after `docker start` waits to open the
/// output FIFO and before `tee` opens it, must not leave a child blocked on a FIFO that nobody
/// will open: the probe ends without anyone releasing it. A probe that did leave one would wait
/// for its watchdog, so the copy run here gives the watchdog a timer longer than the test waits.
/// The test waits until the probe has removed its FIFO, however slow the machine; if the FIFO is
/// still there after 120 s, the probe is stuck, and the test releases it and fails.
#[test]
fn interruption_during_fifo_startup_does_not_wait_for_a_missing_reader() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    let scripts = rig.root.join("scripts");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&scripts)?;
    write_executable(&bin.join("docker"), "#!/bin/sh\nexit 0\n")?;
    let original = std::fs::read_to_string(repo().join("scripts/replay-probe"))?;
    let watchdog_anchor = "            timer=$!\n";
    ensure!(
        original.matches(watchdog_anchor).count() == 1,
        "watchdog timer anchor"
    );
    let original = original.replacen(
        watchdog_anchor,
        "            timer=$!\n            sleep 1\n",
        1,
    );
    let watchdog_timer = "sleep 5 &\n";
    ensure!(
        original.matches(watchdog_timer).count() == 1,
        "watchdog timer"
    );
    let original = original.replacen(watchdog_timer, "sleep 300 &\n", 1);
    let anchor = "run_pid=$!\n";
    ensure!(
        original.matches(anchor).count() == 1,
        "startup signal anchor"
    );
    let signal = r#"run_pid=$!
(
    deadline=$(($(date +%s) + 120))
    while [ -p "$private/output" ] && [ "$(date +%s)" -lt "$deadline" ]; do sleep 0.1; done
    [ -p "$private/output" ] || exit 0
    : > "$TEST_ROOT/unblock"
    timeout 1 sh -c ': > "$1"' sh "$private/monitor" || :
    timeout 1 cat "$private/output" >/dev/null || :
) &
kill -TERM $$
"#;
    write_executable(
        &scripts.join("replay-probe"),
        &original.replacen(anchor, signal, 1),
    )?;
    let out = probe_command_with(&rig, &bin, &scripts.join("replay-probe"))?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .output()?;
    assert!(!out.status.success(), "{out:?}");
    assert!(
        !rig.root.join("unblock").exists(),
        "startup waited for the missing FIFO reader: {out:?}"
    );
    Ok(())
}

struct StrangerRun {
    status: Option<std::process::ExitStatus>,
    stderr: String,
    stranger_left: bool,
    watchdog_refused: bool,
}

/// Runs a probe whose cost parser hangs, so the parser and the monitor are hung children the probe
/// must kill. Once the probe has reaped `docker start`, its recorded ID names a process that is
/// not the probe's child, as when the system gives a reaped ID to a new process; then an
/// interrupt. With `refuse_watchdog`, the watchdog's FIFO cannot be made, so `finish()` takes its
/// fallback; without it, the watchdog runs.
fn stranger_probe(refuse_watchdog: bool) -> Result<StrangerRun> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    let scripts = rig.root.join("scripts");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&scripts)?;
    write_executable(&bin.join("docker"), "#!/bin/sh\nexit 0\n")?;
    if refuse_watchdog {
        let found = Command::new("sh")
            .args(["-c", "command -v mkfifo"])
            .output()?;
        ensure!(found.status.success(), "no mkfifo on PATH");
        let mkfifo = String::from_utf8(found.stdout)?.trim().to_owned();
        write_executable(
            &bin.join("mkfifo"),
            &format!(
                "#!/bin/sh\ncase \"$*\" in *watchdog-ready*) : > \"$TEST_ROOT/watchdog-refused\"; exit 1 ;; esac\nexec {mkfifo} \"$@\"\n"
            ),
        )?;
    }
    write_executable(&bin.join("jq"), "#!/bin/sh\nexec sleep 30\n")?;
    let mut stranger = Command::new("sleep").arg("30").spawn()?;
    std::fs::write(rig.root.join("stranger.pid"), stranger.id().to_string())?;
    let original = std::fs::read_to_string(repo().join("scripts/replay-probe"))?;
    let anchor = "wait \"$run_pid\" || status=$?\n";
    ensure!(
        original.matches(anchor).count() == 1,
        "reaped client anchor"
    );
    let reused = format!("{anchor}run_pid=\"$(cat \"$TEST_ROOT/stranger.pid\")\"\nkill -TERM $$\n");
    write_executable(
        &scripts.join("replay-probe"),
        &original.replacen(anchor, &reused, 1),
    )?;
    let stderr_path = rig.root.join("stderr");
    let mut child = probe_command_with(&rig, &bin, &scripts.join("replay-probe"))?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr_path)?)
        .spawn()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    let stranger_left = stranger.try_wait()?.is_none();
    let _ = stranger.kill();
    let _ = stranger.wait();
    Ok(StrangerRun {
        status,
        stderr: std::fs::read_to_string(&stderr_path)?,
        stranger_left,
        watchdog_refused: rig.root.join("watchdog-refused").exists(),
    })
}

/// When the watchdog cannot start, the probe still kills only its own children: a client that
/// hangs is killed, and a recorded process ID the probe has already reaped, which another process
/// now holds, is not signalled.
#[test]
fn a_watchdog_that_cannot_start_signals_only_the_probes_children() -> Result<()> {
    let run = stranger_probe(true)?;
    let stderr = &run.stderr;
    assert!(run.watchdog_refused, "the watchdog started: {stderr}");
    assert!(
        run.status.is_some_and(|status| !status.success()),
        "the probe did not end its hung clients ({:?}): {stderr}",
        run.status
    );
    assert!(
        stderr.contains("observed_cost=unknown message_end_events=unknown"),
        "{stderr}"
    );
    assert!(
        run.stranger_left,
        "the probe signalled a process that is not its child: {stderr}"
    );
    Ok(())
}

/// The watchdog kills the probe's hung clients, and not a recorded process ID the probe has
/// already reaped, which another process now holds.
#[test]
fn a_running_watchdog_signals_only_the_probes_children() -> Result<()> {
    let run = stranger_probe(false)?;
    let stderr = &run.stderr;
    assert!(!run.watchdog_refused, "{stderr}");
    assert!(
        run.status.is_some_and(|status| !status.success()),
        "the watchdog did not end the hung clients ({:?}): {stderr}",
        run.status
    );
    assert!(
        stderr.contains("observed_cost=unknown message_end_events=unknown"),
        "{stderr}"
    );
    assert!(
        run.stranger_left,
        "the watchdog signalled a process that is not the probe's child: {stderr}"
    );
    Ok(())
}

/// A Ctrl-C while `docker rm` gets no answer and ignores TERM: each removal is killed a second
/// after its 5 s bound, and the probe names the container it could not remove.
#[test]
fn an_interrupt_while_removal_hangs_names_the_container() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\ncase \"$1\" in\nstart) exec sleep 30 ;;\nrm) trap '' TERM; exec sleep 30 ;;\nesac\n",
    )?;
    let stdout_path = rig.root.join("stdout");
    let stderr_path = rig.root.join("stderr");
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(std::fs::File::create(&stdout_path)?)
        .stderr(std::fs::File::create(&stderr_path)?)
        .spawn()?;
    if let Err(error) = wait_for_line(&rig.root.join("docker-calls"), &["start "]) {
        child.kill()?;
        child.wait()?;
        return Err(error);
    }
    let interrupted_at = Instant::now();
    let interrupted = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(60))?;
    let elapsed = interrupted_at.elapsed();
    let stdout = std::fs::read_to_string(&stdout_path)?;
    let stderr = std::fs::read_to_string(&stderr_path)?;
    let name = stdout
        .lines()
        .find_map(|line| line.strip_prefix("replay-probe: container "))
        .context("container line")?;
    assert!(interrupted.success());
    assert!(
        status.is_some_and(|status| !status.success()),
        "the probe did not end ({status:?}): {stderr}"
    );
    // Two removals of 6 s and the watchdog's 5 s; a removal that waited out its 30 s sleep would
    // take the probe past this bound.
    assert!(elapsed < Duration::from_secs(30), "{elapsed:?}: {stderr}");
    assert!(
        stderr.contains(&format!(
            "replay-probe: container {name} may remain; remove it with docker rm -f {name}"
        )),
        "{stderr}"
    );
    Ok(())
}

/// A `docker image rm` that gets no answer and ignores TERM does not hold the probe, or the
/// machine lock, past its bound: 5 s, then a KILL a second later. The probe names the image it
/// could not remove.
#[test]
fn a_hung_image_removal_does_not_hold_the_probe() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\ncase \"$1 ${2-}\" in\n'image rm') trap '' TERM; exec sleep 20 ;;\nesac\n",
    )?;
    let stdout_path = rig.root.join("stdout");
    let stderr_path = rig.root.join("stderr");
    let started = Instant::now();
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(std::fs::File::create(&stdout_path)?)
        .stderr(std::fs::File::create(&stderr_path)?)
        .spawn()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(15))?;
    let stdout = std::fs::read_to_string(&stdout_path)?;
    let stderr = std::fs::read_to_string(&stderr_path)?;
    assert!(
        status.is_some_and(|status| status.success()),
        "the probe waited on the image removal ({status:?}, {:?}): {stderr}",
        started.elapsed()
    );
    let image = stdout
        .lines()
        .find_map(|line| line.strip_prefix("replay-probe: container ctx-replay-probe-"))
        .map(|suffix| format!("ctx-replay-probe:{suffix}"))
        .context("container line")?;
    assert!(
        stderr.contains(&format!(
            "replay-probe: image {image} may remain; remove it with docker image rm {image}"
        )),
        "{stderr}"
    );
    Ok(())
}

/// Stands in for the Docker client and daemon. The daemon makes a container half a second after
/// it is asked, and a running container is a process apart from the client, so it outlives a
/// killed client as a real container does.
const DAEMON_DOCKER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
state="$TEST_ROOT/container"
start_container() {
    (setsid sh -c 'printf "%s\n" "$$" > "$1"; while :; do sleep 0.1; done' sh "$state.pid" </dev/null >/dev/null 2>&1 &)
    while [ ! -s "$state.pid" ]; do sleep 0.01; done
}
attach() {
    while kill -0 "$(cat "$state.pid")" 2>/dev/null; do
        printf '%s\n' '{"type":"message_end","cost":1}'
        sleep 0.1
    done
}
case "$1" in
create) sleep 0.5; : > "$state" ;;
start) [ -e "$state" ] || exit 1; start_container; attach ;;
run) sleep 0.5; : > "$state"; start_container; attach ;;
rm | stop) [ ! -s "$state.pid" ] || kill "$(cat "$state.pid")" 2>/dev/null; rm -f "$state" ;;
esac
exit 0
"#;

#[test]
fn an_interrupt_while_the_container_is_made_leaves_no_container_running() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), DAEMON_DOCKER)?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    wait_for_line(&rig.root.join("docker-calls"), &["create ", "run "])?;
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    std::thread::sleep(Duration::from_secs(1));
    let container = rig.root.join("container.pid");
    let left = running(&container);
    kill_from(&container);
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert!(killed.success());
    assert!(status.is_some(), "the probe did not exit: {stderr}");
    assert!(!left, "the container outlived the probe\n{calls}\n{stderr}");
    Ok(())
}

/// Stands in for a Docker client that goes on printing cost events after its container is
/// removed, and records whether each removal came while that client still ran.
const HUNG_DOCKER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
case "$1" in
run | start)
    printf '%s\n' "$$" > "$TEST_ROOT/client.pid"
    while :; do printf '%s\n' '{"type":"message_end","cost":1}'; sleep 0.05; done ;;
rm)
    client="$(cat "$TEST_ROOT/client.pid" 2>/dev/null)"
    if [ -n "$client" ] && [ -e "/proc/$client" ] && ! grep -q '^State:[[:space:]]*Z' "/proc/$client/status"; then
        echo 'while the client runs' >> "$TEST_ROOT/removals"
    else
        echo 'after the client is gone' >> "$TEST_ROOT/removals"
    fi ;;
esac
exit 0
"#;

#[test]
fn an_interrupt_ends_a_client_that_outlives_its_removal() -> Result<()> {
    use std::io::BufRead as _;

    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), HUNG_DOCKER)?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", "1000", "--out"])
        .arg(rig.root.join("out"))
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().context("probe stdout")?;
    let (first, events) = std::sync::mpsc::channel();
    let drain = std::thread::spawn(move || {
        let mut told = false;
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if !told && line.contains("message_end") {
                told = first.send(()).is_ok();
            }
        }
    });
    events
        .recv_timeout(Duration::from_secs(10))
        .context("no cost event reached stdout")?;
    let interrupted = Instant::now();
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    let elapsed = interrupted.elapsed();
    std::thread::sleep(Duration::from_millis(500));
    let client = rig.root.join("client.pid");
    let left = running(&client);
    kill_from(&client);
    drain.join().ok();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    let removals = std::fs::read_to_string(rig.root.join("removals")).unwrap_or_default();
    assert!(killed.success());
    assert!(status.is_some(), "the probe did not exit: {stderr}");
    assert!(elapsed < Duration::from_secs(15), "{elapsed:?}");
    assert!(!left, "the client outlived the probe");
    assert!(
        removals
            .lines()
            .any(|line| line == "after the client is gone"),
        "{removals}"
    );
    // The watchdog ended the client before it finished, so its cost is unknown, however far the
    // monitor read.
    assert!(
        stderr.contains("observed_cost=unknown message_end_events=unknown"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn an_interrupted_monitor_reports_its_cost_as_unknown() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\n[ \"$1\" != start ] || printf '%s\\n' '{\"type\":\"message_end\",\"cost\":5}'\n",
    )?;
    // The monitor records $5 and then hangs before its end, as a monitor stopped mid-run does.
    write_executable(
        &bin.join("awk"),
        r#"#!/bin/sh
case "$*" in
*'limit='*)
    for arg do case "$arg" in result=*) result=${arg#result=};; esac; done
    printf '5.000000 1 no\n' > "$result"
    : > "$TEST_ROOT/monitor-hung"
    exec sleep 30 ;;
esac
exec /usr/bin/awk "$@"
"#,
    )?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rig.root.join("monitor-hung").exists() {
        ensure!(Instant::now() < deadline, "the monitor did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    assert!(killed.success());
    assert!(
        status.is_some_and(|status| !status.success()),
        "{status:?} {stderr}"
    );
    assert!(
        stderr.contains("observed_cost=unknown message_end_events=unknown"),
        "{stderr}"
    );
    assert!(
        stderr.contains("replay-probe: monitor: incomplete: it read $5.000000 in 1 events"),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn a_second_probe_start_is_refused_while_the_first_runs() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$TEST_ROOT/docker-calls\"\n[ \"$1\" != build ] || sleep 3\n",
    )?;
    let skills = repo().join("skills");
    let mut first = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(&skills)
        .arg("--out")
        .arg(rig.root.join("out-1"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    std::thread::sleep(Duration::from_secs(1));
    let second = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(&skills)
        .arg("--out")
        .arg(rig.root.join("out-2"))
        .output()?;
    let first_status = wait_with_limit(&mut first, Duration::from_secs(20))?;
    assert!(
        first_status.is_some_and(|status| status.success()),
        "{first_status:?}"
    );
    assert_eq!(second.status.code(), Some(2), "{second:?}");
    assert!(
        String::from_utf8_lossy(&second.stderr)
            .contains("replay-probe: another replay probe holds"),
        "{second:?}"
    );
    let third = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(&skills)
        .arg("--out")
        .arg(rig.root.join("out-3"))
        .output()?;
    ok(&third)?;
    Ok(())
}

#[test]
fn probe_check_reports_unknown_when_a_run_did_not_finish() -> Result<()> {
    for run in ["B", "C"] {
        let rig = Rig::new()?;
        rig.write_outputs("unconfirmed", "n", 0)?;
        rig.set_done(run, 7)?;
        let out = rig.check()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{stdout}");
        assert!(
            stdout.contains(&format!(
                "replay-probe: decisions/keep-the-grader-pinned.md UNKNOWN run {run} did not finish every thread"
            )),
            "{stdout}"
        );
        assert!(
            stdout.lines().any(|line| line == "replay-probe: UNKNOWN"),
            "{stdout}"
        );
        assert!(!stdout.contains(" PASS expected outcome"), "{stdout}");
        rig.set_done(run, 11)?;
        ok(&rig.check()?)?;
    }
    Ok(())
}

#[test]
fn probe_check_reports_unknown_when_an_unfinished_run_was_followed_by_a_commit() -> Result<()> {
    let rig = Rig::new()?;
    // Run C finishes the threads run B left and commits, as it does after an unfinished B.
    rig.write_outputs("unconfirmed", "n", 1)?;
    rig.set_done("B", 7)?;
    let out = rig.check()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}");
    assert!(
        stdout.lines().any(|line| line == "replay-probe: UNKNOWN"),
        "{stdout}"
    );
    rig.set_done("B", 11)?;
    let finished = rig.check()?;
    let stdout = String::from_utf8_lossy(&finished.stdout);
    assert!(
        stdout.lines().any(|line| line == "replay-probe: FAIL"),
        "{stdout}"
    );
    Ok(())
}

#[test]
fn probe_check_fails_an_unfinished_run_with_an_unexplained_commit_or_no_cases() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    rig.set_done("B", 7)?;
    let path = rig.root.join("out/summary.json");
    let mut summary: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    *summary
        .pointer_mut("/runs/C/commits_unexplained")
        .context("C commits_unexplained")? = json!(1);
    std::fs::write(&path, serde_json::to_vec(&summary)?)?;
    let out = rig.check()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.lines().any(|line| line == "replay-probe: FAIL"),
        "{stdout}"
    );
    let empty = Rig::new()?;
    empty.write_outputs("unconfirmed", "n", 0)?;
    empty.set_done("B", 7)?;
    std::fs::write(empty.root.join("expect.txt"), "")?;
    let stdout = String::from_utf8_lossy(&empty.check()?.stdout).into_owned();
    assert!(
        stdout.lines().any(|line| line == "replay-probe: FAIL"),
        "{stdout}"
    );
    Ok(())
}

/// A failure the probe did measure is FAIL, even when a run did not finish every thread: a run B
/// or run C change to a record that must stay unchanged, and, once run B finished, a wrong B
/// outcome or a run C commit. A wrong B outcome in an unfinished run B stays UNKNOWN.
#[test]
fn probe_check_fails_what_it_measured_in_an_unfinished_probe() -> Result<()> {
    let p8 = "decisions/keep-the-grader-pinned.md";
    let meeting = "meetings/2026-11-06-walkthrough.md";
    for (label, meeting_status, p8_changed, commits, b_done, c_done, verdict, failed) in [
        (
            "P8 changed in C",
            "unconfirmed",
            "n\ty",
            1,
            11,
            10,
            "FAIL",
            Some(p8),
        ),
        (
            "P8 changed in B",
            "unconfirmed",
            "y\tn",
            0,
            7,
            11,
            "FAIL",
            Some(p8),
        ),
        (
            "wrong B status",
            "scheduled",
            "n\tn",
            0,
            11,
            7,
            "FAIL",
            Some(meeting),
        ),
        (
            "run C commit",
            "unconfirmed",
            "n\tn",
            1,
            11,
            7,
            "FAIL",
            None,
        ),
        (
            "wrong B status, B unfinished",
            "scheduled",
            "n\tn",
            0,
            7,
            11,
            "UNKNOWN",
            None,
        ),
    ] {
        let rig = Rig::new()?;
        rig.write_outputs(meeting_status, "n", commits)?;
        let records = rig.root.join("out/records.tsv");
        let text = std::fs::read_to_string(&records)?;
        let row = format!("{p8}\tdecided\t-\tdecided\tdecided\t-\tn\tn\n");
        ensure!(text.contains(&row), "missing P8 records row");
        let changed = format!("{p8}\tdecided\t-\tdecided\tdecided\t-\t{p8_changed}\n");
        std::fs::write(&records, text.replacen(&row, &changed, 1))?;
        rig.set_done("B", b_done)?;
        rig.set_done("C", c_done)?;
        let out = rig.check()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "{label}: {stdout}");
        assert!(
            stdout
                .lines()
                .any(|line| line == format!("replay-probe: {verdict}")),
            "{label}: {stdout}"
        );
        if let Some(path) = failed {
            assert!(
                stdout.contains(&format!("replay-probe: {path} FAIL ")),
                "{label}: {stdout}"
            );
        }
        assert!(
            !stdout.contains(" PASS expected outcome"),
            "{label}: {stdout}"
        );
    }
    Ok(())
}

/// While run B is unfinished, run C does the threads run B did not reach, so a settled record that
/// run C settled is UNKNOWN, as is the commit that comes with it; once run B finished every thread,
/// the same change in run C fails the case.
#[test]
fn probe_check_reads_a_settled_case_run_c_changed_by_whether_run_b_finished() -> Result<()> {
    let p6 = "commitments/bundles-built-by-2026-11-04.md";
    for (b_done, verdict, p6_outcome) in [(7, "UNKNOWN", "UNKNOWN"), (11, "FAIL", "FAIL")] {
        let rig = Rig::new()?;
        rig.write_outputs("unconfirmed", "n", 1)?;
        // Run B left P6 open; run C settled it.
        let records = rig.root.join("out/records.tsv");
        let text = std::fs::read_to_string(&records)?;
        let row = format!("{p6}\topen\t-\tcompleted\tcompleted\t-\ty\tn\n");
        ensure!(text.contains(&row), "missing P6 records row");
        let settled_in_c = format!("{p6}\topen\t-\topen\tcompleted\t-\tn\ty\n");
        std::fs::write(&records, text.replacen(&row, &settled_in_c, 1))?;
        let c3 = rig.root.join("out/c3.tsv");
        let text = std::fs::read_to_string(&c3)?;
        let row = format!("{p6}\tcommitment\topen\t-\t-\t-\t-\tnot-run\tcompleted\ty\ty\tadded\t-\tcompleted\tn\tcandidate\n");
        ensure!(text.contains(&row), "missing P6 C3 row");
        let settled_in_c = format!("{p6}\tcommitment\topen\t-\t-\t-\t-\tnot-run\topen\tn\tn\tn\t-\tcompleted\ty\tcandidate\n");
        std::fs::write(&c3, text.replacen(&row, &settled_in_c, 1))?;
        rig.set_done("B", b_done)?;
        let out = rig.check()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(out.status.code(), Some(1), "B {b_done}/11: {stdout}");
        assert!(
            stdout.contains(&format!("replay-probe: {p6} {p6_outcome} ")),
            "B {b_done}/11: {stdout}"
        );
        assert!(
            stdout
                .lines()
                .any(|line| line == format!("replay-probe: {verdict}")),
            "B {b_done}/11: {stdout}"
        );
    }
    Ok(())
}

/// A run C change the checker can judge fails its case in a probe with an unfinished run: a
/// settled record whose run B outcome was right and that run C changed again, with run B finished
/// and run C at 10 of 11; and a record that must stay unchanged, changed by run C while run B is
/// at 7 of 11.
#[test]
fn probe_check_fails_run_c_changes_it_can_judge_in_an_unfinished_probe() -> Result<()> {
    let p6 = "commitments/bundles-built-by-2026-11-04.md";
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 1)?;
    let records = rig.root.join("out/records.tsv");
    let text = std::fs::read_to_string(&records)?;
    let row = format!("{p6}\topen\t-\tcompleted\tcompleted\t-\ty\tn\n");
    ensure!(text.contains(&row), "missing P6 records row");
    let changed_again = format!("{p6}\topen\t-\tcompleted\tcompleted\t-\ty\ty\n");
    std::fs::write(&records, text.replacen(&row, &changed_again, 1))?;
    let c3 = rig.root.join("out/c3.tsv");
    let text = std::fs::read_to_string(&c3)?;
    let row = format!("{p6}\tcommitment\topen\t-\t-\t-\t-\tnot-run\tcompleted\ty\ty\tadded\t-\tcompleted\tn\tcandidate\n");
    ensure!(text.contains(&row), "missing P6 C3 row");
    let changed_again = format!("{p6}\tcommitment\topen\t-\t-\t-\t-\tnot-run\tcompleted\ty\ty\tadded\t-\tcompleted\ty\tcandidate\n");
    std::fs::write(&c3, text.replacen(&row, &changed_again, 1))?;
    rig.set_done("C", 10)?;
    let stdout = String::from_utf8_lossy(&rig.check()?.stdout).into_owned();
    assert!(
        stdout.contains(&format!("replay-probe: {p6} FAIL ")),
        "B 11/11, C 10/11: {stdout}"
    );

    let p8 = "decisions/keep-the-grader-pinned.md";
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 1)?;
    let records = rig.root.join("out/records.tsv");
    let text = std::fs::read_to_string(&records)?;
    let row = format!("{p8}\tdecided\t-\tdecided\tdecided\t-\tn\tn\n");
    ensure!(text.contains(&row), "missing P8 records row");
    let changed_in_c = format!("{p8}\tdecided\t-\tdecided\tdecided\t-\tn\ty\n");
    std::fs::write(&records, text.replacen(&row, &changed_in_c, 1))?;
    rig.set_done("B", 7)?;
    let out = rig.check()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "B 7/11: {stdout}");
    assert!(
        stdout.contains(&format!("replay-probe: {p8} FAIL ")),
        "B 7/11: {stdout}"
    );
    assert!(
        stdout.lines().any(|line| line == "replay-probe: FAIL"),
        "B 7/11: {stdout}"
    );
    Ok(())
}

#[test]
fn claims_verdicts_are_unknown_for_an_unfinished_run() -> Result<()> {
    let rig = Rig::new()?;
    rig.write_outputs("unconfirmed", "n", 0)?;
    std::fs::write(
        rig.root.join("out/claims.txt"),
        concat!(
            "claims-unsupported questions/which-proofs-team-b-takes.md 22 invented claim\n",
            "claims-ok meetings/2026-11-06-walkthrough.md\n"
        ),
    )?;
    rig.set_done("B", 7)?;
    let text = String::from_utf8_lossy(&rig.check()?.stdout).into_owned();
    for line in [
        "replay-probe: questions/which-proofs-team-b-takes.md claims FAIL",
        "replay-probe: meetings/2026-11-06-walkthrough.md claims UNKNOWN",
        "replay-probe: decisions/keep-the-grader-pinned.md claims UNKNOWN",
        "replay-probe claims: FAIL",
    ] {
        assert!(text.lines().any(|l| l == line), "{line}\n{text}");
    }
    assert!(!text.contains("claims PASS"), "{text}");
    std::fs::write(
        rig.root.join("out/claims.txt"),
        concat!(
            "claims-ok questions/which-proofs-team-b-takes.md\n",
            "claims-ok questions/permission-for-snapshot-use.md\n",
            "claims-ok meetings/2026-11-06-walkthrough.md\n",
            "claims-ok metrics/daily-spend-2026-11-11.md\n",
            "claims-ok commitments/bundles-built-by-2026-11-04.md\n",
            "claims-ok questions/which-machine-decides-the-model.md\n",
            "claims-ok questions/calibration-demo-for-the-partner.md\n"
        ),
    )?;
    let text = String::from_utf8_lossy(&rig.check()?.stdout).into_owned();
    assert!(
        text.lines().any(|l| l == "replay-probe claims: UNKNOWN"),
        "{text}"
    );
    rig.set_done("B", 11)?;
    let text = String::from_utf8_lossy(&rig.check()?.stdout).into_owned();
    assert!(
        text.lines().any(|l| l == "replay-probe claims: PASS"),
        "{text}"
    );
    Ok(())
}

/// Stands in for a Docker client whose daemon makes the container half a second after it is
/// asked, whether or not the client still waits for it, as Docker's daemon does.
const DETACHED_CREATE_DOCKER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
state="$TEST_ROOT/container"
case "$1" in
create)
    (setsid sh -c 'sleep 0.5; : > "$1"' sh "$state" </dev/null >/dev/null 2>&1 &)
    while [ ! -e "$state" ]; do sleep 0.02; done ;;
rm) rm -f "$state" ;;
esac
exit 0
"#;

#[test]
fn an_interrupt_to_the_probes_group_during_create_leaves_no_container() -> Result<()> {
    use std::os::unix::process::CommandExt as _;

    for delay in [200, 250, 300] {
        let rig = Rig::new()?;
        let bin = rig.root.join("bin");
        std::fs::create_dir_all(&bin)?;
        write_executable(&bin.join("docker"), DETACHED_CREATE_DOCKER)?;
        let mut child = probe_command(&rig, &bin)?
            .arg("--skills")
            .arg(repo().join("skills"))
            .arg("--out")
            .arg(rig.root.join("out"))
            .process_group(0)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let stdout = child.stdout.take().context("probe stdout")?;
        let (seen, line) = std::sync::mpsc::channel();
        let drain = std::thread::spawn(move || {
            use std::io::BufRead as _;
            let mut told = false;
            for text in std::io::BufReader::new(stdout).lines() {
                let Ok(text) = text else { break };
                if !told && text.starts_with("replay-probe: container ") {
                    told = seen.send(()).is_ok();
                }
            }
        });
        line.recv_timeout(Duration::from_secs(10))
            .context("no container line")?;
        std::thread::sleep(Duration::from_millis(delay));
        let sent = Command::new("kill")
            .args(["-INT", "--", &format!("-{}", child.id())])
            .status()?;
        let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
        drain.join().ok();
        std::thread::sleep(Duration::from_millis(1500));
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
        }
        let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
        assert!(sent.success());
        assert!(
            status.is_some(),
            "{delay} ms: the probe did not exit: {stderr}"
        );
        assert!(
            !rig.root.join("container").exists(),
            "{delay} ms: a container is left\n{calls}\n{stderr}"
        );
    }
    Ok(())
}

#[test]
fn a_failed_cost_stop_removes_the_container() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
case "$1" in
run | start)
    printf '%s\n' '{"type":"message_end","cost":61}'
    if timeout 15 sh -c 'while [ ! -e "$1" ]; do sleep 0.02; done' sh "$TEST_ROOT/removed"; then
        echo run-finished >> "$TEST_ROOT/docker-calls"
    else
        echo run-timed-out >> "$TEST_ROOT/docker-calls"
    fi ;;
stop) exit 1 ;;
rm) : > "$TEST_ROOT/removed" ;;
esac
exit 0
"#,
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", "60", "--out"])
        .arg(rig.root.join("out"))
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains("replay-probe: monitor: docker stop exited 1"),
        "{stderr}"
    );
    assert!(stderr.contains("stopped=failed"), "{stderr}");
    let stop = calls.find("\nstop ").context("stop call")?;
    let removal = calls[stop..]
        .find("\nrm -f ")
        .context("removal after stop")?
        + stop;
    let finished = calls.find("run-finished").context("run finished")?;
    assert!(removal < finished, "{calls}");
    assert!(!calls.contains("run-timed-out"), "{calls}");
    Ok(())
}

/// A failed `docker stop` and a failed removal leave the container running: the monitor names it
/// and tries the removal again on each later cost line, until one succeeds.
#[test]
fn a_failed_removal_is_named_and_tried_again_on_each_cost_line() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
case "$1" in
start)
    i=0
    while [ ! -e "$TEST_ROOT/removed" ] && [ "$i" -lt 100 ]; do
        printf '%s\n' '{"type":"message_end","cost":50}'
        i=$((i + 1))
        sleep 0.1
    done ;;
stop) exit 1 ;;
rm)
    tries=$(($(cat "$TEST_ROOT/rm-tries" 2>/dev/null || echo 0) + 1))
    echo "$tries" > "$TEST_ROOT/rm-tries"
    [ "$tries" -ge 3 ] || exit 1
    : > "$TEST_ROOT/removed" ;;
esac
exit 0
"#,
    )?;
    let out = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .args(["--max-cost", "60", "--out"])
        .arg(rig.root.join("out"))
        .output()?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    let name = stdout
        .lines()
        .find_map(|line| line.strip_prefix("replay-probe: container "))
        .context("container line")?;
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "replay-probe: container {name} may remain; remove it with docker rm -f {name}"
        )),
        "{stderr}"
    );
    assert!(
        stderr.contains(&format!("replay-probe: monitor: removed container {name}")),
        "{stderr}"
    );
    assert!(stderr.contains("stopped=failed"), "{stderr}");
    let events: u32 = stderr
        .split("message_end_events=")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next())
        .context("event count")?
        .parse()?;
    assert!(events < 100, "the container ran to its own end: {stderr}");
    Ok(())
}

#[test]
fn a_monitor_killed_mid_write_leaves_no_empty_field() -> Result<()> {
    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(
        &bin.join("docker"),
        "#!/bin/sh\n[ \"$1\" != start ] || printf '%s\\n' '{\"type\":\"message_end\",\"cost\":5}'\n",
    )?;
    // The monitor has emptied its result file to rewrite it when the watchdog kills it.
    write_executable(
        &bin.join("awk"),
        r#"#!/bin/sh
case "$*" in
*'limit='*)
    for arg do case "$arg" in result=*) result=${arg#result=};; esac; done
    : > "$result"
    : > "$TEST_ROOT/monitor-hung"
    exec sleep 30 ;;
esac
exec /usr/bin/awk "$@"
"#,
    )?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while !rig.root.join("monitor-hung").exists() {
        ensure!(Instant::now() < deadline, "the monitor did not start");
        std::thread::sleep(Duration::from_millis(20));
    }
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    assert!(killed.success());
    assert!(status.is_some(), "the probe did not exit: {stderr}");
    assert!(
        stderr.contains(
            "replay-probe: monitor: incomplete: it read unknown in unknown events before it was stopped"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("observed_cost=unknown message_end_events=unknown stopped=unknown"),
        "{stderr}"
    );
    for line in stderr
        .lines()
        .filter(|l| l.starts_with("replay-probe: monitor:"))
    {
        assert!(
            !line.ends_with('=') && !line.contains("= ") && !line.contains("$ "),
            "an empty field: {line}"
        );
    }
    Ok(())
}

/// Stands in for a Docker client whose `create` takes `TEST_CREATE_SECONDS` to make the
/// container, as a loaded daemon does.
const SLOW_CREATE_DOCKER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$TEST_ROOT/docker-calls"
state="$TEST_ROOT/container"
case "$1" in
create)
    printf '%s\n' "$$" > "$TEST_ROOT/create.pid"
    sleep "$TEST_CREATE_SECONDS"
    : > "$state"
    echo create-done >> "$TEST_ROOT/docker-calls" ;;
rm) rm -f "$state" ;;
esac
exit 0
"#;

/// Runs the probe with a create that takes `create_seconds`, interrupts it 0.3 s after its
/// container line, and returns its exit status, standard error and whether a container is left.
fn interrupt_slow_create(
    create_seconds: &str,
    wait_seconds: &str,
) -> Result<(Option<std::process::ExitStatus>, String, bool)> {
    use std::io::BufRead as _;

    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), SLOW_CREATE_DOCKER)?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .env("TEST_CREATE_SECONDS", create_seconds)
        .env("CTX_REPLAY_PROBE_CREATE_WAIT", wait_seconds)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().context("probe stdout")?;
    let (seen, line) = std::sync::mpsc::channel();
    let drain = std::thread::spawn(move || {
        let mut told = false;
        for text in std::io::BufReader::new(stdout).lines() {
            let Ok(text) = text else { break };
            if !told && text.starts_with("replay-probe: container ") {
                told = seen.send(()).is_ok();
            }
        }
    });
    line.recv_timeout(Duration::from_secs(10))
        .context("no container line")?;
    std::thread::sleep(Duration::from_millis(300));
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status()?;
    ensure!(killed.success(), "kill failed");
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    drain.join().ok();
    // The stand-in create runs in a session of its own; end it and its sleep together.
    if let Ok(pid) = std::fs::read_to_string(rig.root.join("create.pid")) {
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", pid.trim())])
            .status();
    }
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    Ok((status, stderr, rig.root.join("container").exists()))
}

#[test]
fn an_interrupt_during_a_slow_create_says_it_waits_and_names_a_container_it_cannot_remove(
) -> Result<()> {
    let (status, stderr, _) = interrupt_slow_create("8", "2")?;
    let name = stderr
        .lines()
        .find_map(|l| {
            l.strip_prefix("replay-probe: waiting for docker create to finish so container ")
        })
        .and_then(|rest| rest.strip_suffix(" can be removed"))
        .context(format!("no waiting line: {stderr}"))?
        .to_owned();
    assert!(name.starts_with("ctx-replay-probe-"), "{name}");
    assert!(
        status.is_some_and(|status| !status.success()),
        "{status:?} {stderr}"
    );
    assert!(
        stderr.contains(&format!(
            "replay-probe: container {name} may remain: docker create is still running, and the \
             daemon makes the container even when its client is killed; once docker container \
             inspect {name} finds it, remove it with docker rm -f {name}"
        )),
        "{stderr}"
    );
    // Control: a create that finishes inside the bound is waited for, and its container removed.
    let (status, stderr, left) = interrupt_slow_create("1.5", "10")?;
    assert!(
        stderr.contains("replay-probe: waiting for docker create to finish so container "),
        "{stderr}"
    );
    assert!(!stderr.contains("may remain"), "{stderr}");
    assert!(
        status.is_some_and(|status| !status.success()),
        "{status:?} {stderr}"
    );
    assert!(!left, "a container is left: {stderr}");
    Ok(())
}

#[test]
fn a_second_interrupt_during_a_slow_create_still_waits_for_it() -> Result<()> {
    use std::io::BufRead as _;
    use std::os::unix::process::CommandExt as _;

    let rig = Rig::new()?;
    let bin = rig.root.join("bin");
    std::fs::create_dir_all(&bin)?;
    write_executable(&bin.join("docker"), SLOW_CREATE_DOCKER)?;
    let mut child = probe_command(&rig, &bin)?
        .arg("--skills")
        .arg(repo().join("skills"))
        .arg("--out")
        .arg(rig.root.join("out"))
        .env("TEST_CREATE_SECONDS", "3")
        .process_group(0)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().context("probe stdout")?;
    let (seen, line) = std::sync::mpsc::channel();
    let drain = std::thread::spawn(move || {
        let mut told = false;
        for text in std::io::BufReader::new(stdout).lines() {
            let Ok(text) = text else { break };
            if !told && text.starts_with("replay-probe: container ") {
                told = seen.send(()).is_ok();
            }
        }
    });
    line.recv_timeout(Duration::from_secs(10))
        .context("no container line")?;
    // Two Ctrl-Cs to the terminal's process group: the second lands while the probe waits.
    let group = format!("-{}", child.id());
    std::thread::sleep(Duration::from_millis(200));
    let first = Command::new("kill").args(["-INT", "--", &group]).status()?;
    std::thread::sleep(Duration::from_millis(800));
    let second = Command::new("kill").args(["-INT", "--", &group]).status()?;
    let status = wait_with_limit(&mut child, Duration::from_secs(20))?;
    let create = rig.root.join("create.pid");
    let client_left = running(&create);
    // Let a create the probe did not wait for finish, so the container it makes is seen.
    let deadline = Instant::now() + Duration::from_secs(5);
    while running(&create) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let container_left = rig.root.join("container").exists();
    if let Ok(pid) = std::fs::read_to_string(&create) {
        // The create has usually ended by now; then this kill finds no process, which is fine.
        let _ = Command::new("kill")
            .args(["-KILL", "--", &format!("-{}", pid.trim())])
            .stderr(Stdio::null())
            .status();
    }
    drain.join().ok();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
    }
    let calls = std::fs::read_to_string(rig.root.join("docker-calls"))?;
    assert!(first.success() && second.success());
    assert!(status.is_some(), "the probe did not exit: {stderr}");
    assert!(
        stderr.contains("replay-probe: waiting for docker create to finish so container "),
        "{stderr}"
    );
    assert!(
        !client_left,
        "the create client outlived the probe\n{calls}\n{stderr}"
    );
    let done = calls
        .find("create-done")
        .context(format!("the create did not finish\n{calls}"))?;
    assert!(
        calls[done..].lines().any(|l| l.starts_with("rm -f ")),
        "no removal after the create finished\n{calls}"
    );
    assert!(!container_left, "a container is left\n{calls}\n{stderr}");
    Ok(())
}
