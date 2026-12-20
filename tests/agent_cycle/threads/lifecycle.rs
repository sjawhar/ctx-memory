//! Session names and historical thread reports, shared with maintenance and trial reporting.

use std::collections::BTreeSet;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use super::harness::Harness;
use crate::fixtures::{runner_lib, scratch};

struct ReportFixture {
    root: std::path::PathBuf,
}

impl ReportFixture {
    fn new(label: &str) -> Result<Self> {
        Ok(Self {
            root: scratch(label)?,
        })
    }
}

impl Drop for ReportFixture {
    fn drop(&mut self) {
        let _ = crate::fixtures::remove_scratch(&self.root);
    }
}

/// `load_thread_state` refuses a thread-state file the session's user could rewrite, and names
/// the file. Control, in the same test: with the file closed to that user, the state loads.
#[test]
fn load_thread_state_refuses_a_state_file_the_session_could_write() -> Result<()> {
    let h = Harness::new("thread-state-writable", &[], &json!({}))?;
    let refused = h.run("as_agent_user() { return 0; }\nload_thread_state")?;
    assert!(!refused.status.success(), "{refused:?}");
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("ctx-agent can rewrite") && stderr.contains("thread-state.json"),
        "{stderr}"
    );
    let loaded = h.run("load_thread_state")?;
    ensure!(
        loaded.status.success(),
        "{}",
        String::from_utf8_lossy(&loaded.stderr)
    );
    Ok(())
}

/// Whether `session_name($execution)`, the one pattern of an execution's session names in the
/// runner's contract.jq, takes each of `names`.
fn session_names_taken(execution: &str, names: &[&str]) -> Result<Vec<bool>> {
    let out = Command::new("jq")
        .args(["-nc", "-L"])
        .arg(runner_lib())
        .args(["--arg", "execution", execution, "--argjson", "names"])
        .arg(serde_json::to_string(names)?)
        .arg(r#"include "contract"; [$names[] | session_name($execution)]"#)
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

/// The runner's one pattern of session names takes every name an execution gives its sessions, in
/// its first task attempt and in a later one: a windows cycle's session and its retry, a
/// maintenance pass's chunk sessions, their fresh sessions and the two halves of a chunk run again
/// among them, and thread mode's `ctx extract` threads; and no name of another execution, of an
/// attempt numbered 0 or with a leading zero, of the earlier thread mode's round sessions
/// (workers, reviews, cross-thread chunks and cite gates), which nothing reads now, or of another
/// shape.
#[test]
fn one_session_name_pattern_takes_both_attempt_forms_and_nothing_else() -> Result<()> {
    let taken = [
        "trial-test",
        "trial-test-retry",
        "trial-test.a1",
        "trial-test.a1-retry",
        "trial-test.c1",
        "trial-test.c68r",
        "trial-test.a2.c3",
        "trial-test.a2.c3r",
        "trial-test.c1a",
        "trial-test.c12b",
        "trial-test.a2.c3a",
        "trial-test.t1",
        "trial-test.t12",
        "trial-test.a2.t3",
    ];
    let refused = [
        "trial-test.r1w1",
        "trial-test.r9w8",
        "trial-test.r1x",
        "trial-test.r1xr",
        "trial-test.r1x2",
        "trial-test.r1x2r",
        "trial-test.r1x10",
        "trial-test.r1v1",
        "trial-test.a3.r2v12",
        "trial-test.r1g",
        "trial-test.r1gr",
        "trial-test.a2.r9g",
        "trial-test.a2.r9gr",
        "trial-test.a1.r1w1",
        "trial-test.a12.r2x",
        "trial-test.a99.r9xr",
        "trial-test2",
        "trial-test.a0",
        "trial-test.a01",
        "trial-test.a100",
        "trial-test.a1.a2",
        "trial-test.r1w1.a1",
        "trial-test.r0w1",
        "trial-test.r1",
        "trial-test.context",
        "trial-test-retry-retry",
        "other.r1w1",
        "trial-test.c0",
        "trial-test.c01",
        "trial-test.c1rr",
        "trial-test.c1-retry",
        "trial-test.r1w1.c1",
        "trial-test.c1ab",
        "trial-test.c1ar",
        "trial-test.c1ra",
        "trial-test.c1c",
        "trial-test.t0",
        "trial-test.t01",
        "trial-test.t1r",
        "trial-test.r1t1",
        "trial-test.r1x1",
        "trial-test.r1x0",
        "trial-test.r1x01",
        "trial-test.r1x2rr",
        "trial-test.r1v0",
        "trial-test.rv1",
        "trial-test.r1v",
        "",
    ];
    assert_eq!(
        session_names_taken("trial-test", &taken)?,
        vec![true; taken.len()]
    );
    assert_eq!(
        session_names_taken("trial-test", &refused)?,
        vec![false; refused.len()]
    );
    assert_eq!(
        session_names_taken("trial.*", &["trial-test", "trial.*"])?,
        [false, false],
        "a name that is not an execution's matched as a pattern"
    );
    // The log query docs/deployment.md gives for every session of an execution is the same
    // pattern, spelled for Cloud Logging.
    let contract = std::fs::read_to_string(runner_lib().join("contract.jq"))?;
    let tail = contract
        .split_once("test(\"^\" + $execution + \"")
        .and_then(|(_, rest)| rest.split_once('"'))
        .map(|(tail, _)| tail)
        .context("contract.jq's session_name holds no pattern")?;
    let docs = std::fs::read_to_string(crate::fixtures::repo().join("docs/deployment.md"))?;
    ensure!(
        docs.contains(&format!("jsonPayload.session=~\"^<execution>{tail}\"")),
        "docs/deployment.md's log query is not contract.jq's pattern {tail}"
    );
    Ok(())
}

/// thread-report.sh reads an execution's session results through the runner's pattern: the
/// sessions of its first attempt and of a later one, and no other execution's.
#[test]
fn the_thread_report_reads_every_attempt_of_its_execution() -> Result<()> {
    let h = ReportFixture::new("thread-report-attempts")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for (session, key) in [
        ("trial-test", "A"),
        ("trial-test.a1", "B"),
        ("trial-test2", "C"),
    ] {
        std::fs::write(
            dir.join(format!("{session}.result.json")),
            json!({"session":session,"kind":"worker","threads":[key],"started":100,"ended":160,"status":0,
                "done":[{"thread":key,"dispositions":[{"reason":"nothing-new","pointers":[]}]}],"cost":0.5,"turns":1})
            .to_string(),
        )?;
    }
    let out = Command::new("sh")
        .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
        .arg(&dir)
        .arg("trial-test")
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = String::from_utf8(out.stdout)?;
    let sessions: BTreeSet<&str> = rows
        .lines()
        .skip(1)
        .filter_map(|row| row.split('\t').nth(1))
        .filter(|session| !session.is_empty())
        .collect();
    assert_eq!(
        sessions,
        BTreeSet::from(["trial-test", "trial-test.a1"]),
        "{rows}"
    );
    Ok(())
}

/// A sessions directory as a share a schedule runs on holds it after about a month: 30,000 results
/// of other executions, `ctx-agent-execution-<n>`, and one each of `ctx-agent-target` and
/// `ctx-agent-target2`, every one with thread `k`, cost 0.5, one second and one turn. Their paths
/// together pass the command-line limit for one program.
fn long_running_share(h: &ReportFixture) -> Result<std::path::PathBuf> {
    let dir = h.root.join("agent-sessions-of-a-long-running-share");
    std::fs::create_dir(&dir)?;
    let result = |session: &str| {
        json!({"session":session,"kind":"worker","threads":["k"],"started":1,"ended":2,"status":0,
            "done":[],"cost":0.5,"turns":1})
        .to_string()
    };
    for i in 0..30_000 {
        let session = format!("ctx-agent-execution-{i}");
        std::fs::write(dir.join(format!("{session}.result.json")), result(&session))?;
    }
    for session in ["ctx-agent-target", "ctx-agent-target2"] {
        std::fs::write(dir.join(format!("{session}.result.json")), result(session))?;
    }
    Ok(dir)
}

/// Runs thread-report.sh over `dir`, for `execution` when one is given.
fn thread_report(dir: &std::path::Path, execution: Option<&str>) -> Result<Output> {
    Ok(Command::new("sh")
        .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
        .arg(dir)
        .args(execution)
        .output()?)
}

/// thread-report.sh reads the results of the execution it is given, however many other
/// executions' results the directory holds: a share a schedule runs on gains several a run, and
/// 30,000 of them pass the command-line limit for one jq call. An execution whose name begins
/// another's still reports only its own results.
#[test]
fn the_thread_report_reads_its_execution_among_thirty_thousand_others() -> Result<()> {
    let h = ReportFixture::new("thread-report-scale")?;
    let dir = long_running_share(&h)?;
    let out = thread_report(&dir, Some("ctx-agent-target"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let rows = String::from_utf8(out.stdout)?;
    assert_eq!(
        rows.lines().collect::<Vec<_>>(),
        [
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "k\tctx-agent-target\tnot-done\t0.5\t1\t1",
            "total\t\t\t0.5\t1\t1"
        ],
        "{rows}"
    );
    Ok(())
}

/// thread-report.sh with no execution reports every result of a directory that holds more of
/// them than one command line takes.
#[test]
fn the_thread_report_without_an_execution_reads_thirty_thousand_results() -> Result<()> {
    let h = ReportFixture::new("thread-report-scale-all")?;
    let dir = long_running_share(&h)?;
    let out = thread_report(&dir, None)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let rows = String::from_utf8(out.stdout)?;
    let lines: Vec<&str> = rows.lines().collect();
    assert_eq!(lines.len(), 30_004, "header, 30,002 rows and the total");
    assert_eq!(
        lines.first().copied(),
        Some("thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns")
    );
    assert_eq!(
        lines.last().copied(),
        Some("total\t\t\t15001\t30002\t30002")
    );
    ensure!(lines.contains(&"k\tctx-agent-target\tnot-done\t0.5\t1\t1"));
    ensure!(lines.contains(&"k\tctx-agent-execution-29999\tnot-done\t0.5\t1\t1"));
    Ok(())
}

/// A small directory: three results, named so that byte order (`B` before `a`, `-` before `.`)
/// decides their order, a cross-thread step among them.
fn small_share(h: &ReportFixture) -> Result<std::path::PathBuf> {
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for result in [
        json!({"session":"B.r1w1","kind":"worker","threads":["b1","b2"],"started":0,"ended":10,"status":0,
            "done":[{"thread":"b1","dispositions":[{"record":"decisions/x.md","pointers":[]}]}],"cost":1,"turns":4}),
        json!({"session":"a-b.r1w1","kind":"worker","threads":["x"],"started":5,"ended":6,"status":0,
            "done":[{"thread":"x","dispositions":[{"reason":"nothing-new","pointers":[]}]}],"cost":0.25,"turns":1}),
        json!({"session":"a.r1x","kind":"cross","threads":["y"],"started":7,"ended":10,"status":0,
            "done":[],"cost":0.5,"turns":2}),
    ] {
        let session = result
            .get("session")
            .and_then(serde_json::Value::as_str)
            .context("session")?;
        std::fs::write(
            dir.join(format!("{session}.result.json")),
            result.to_string(),
        )?;
    }
    Ok(dir)
}

/// thread-report.sh with no execution gives a small directory the report it gave before it read
/// its files through find, byte for byte: the same rows, in the shell glob's byte order.
#[test]
fn the_thread_report_without_an_execution_keeps_its_rows_and_order() -> Result<()> {
    let h = ReportFixture::new("thread-report-small")?;
    let dir = small_share(&h)?;
    let out = thread_report(&dir, None)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)?,
        "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns\n\
         b1\tB.r1w1\twritten\t0.5\t5\t2\n\
         b2\tB.r1w1\tnot-done\t0.5\t5\t2\n\
         x\ta-b.r1w1\tnone\t0.25\t1\t1\n\
         y\ta.r1x\tcross\t0.5\t3\t2\n\
         total\t\t\t1.75\t14\t7\n"
    );
    Ok(())
}

/// thread-report.sh with no execution fails, with no report, when it cannot read one of the
/// results: a directory where a result should be, and a result that is not JSON.
#[test]
fn the_thread_report_without_an_execution_fails_on_a_result_it_cannot_read() -> Result<()> {
    for broken in ["directory", "not-json"] {
        let h = ReportFixture::new("thread-report-unreadable")?;
        let dir = small_share(&h)?;
        let path = dir.join("zz.r1w1.result.json");
        if broken == "directory" {
            std::fs::create_dir(&path)?;
        } else {
            std::fs::write(&path, "{\"session\":")?;
        }
        let out = thread_report(&dir, None)?;
        assert_eq!(out.status.code(), Some(1), "{broken}");
        assert!(out.stdout.is_empty(), "{broken}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("could not read session results"),
            "{broken}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

fn stderr(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}
/// Runs `body` in `sh` after `functions` (the runner's, or text in place of one) and stand-ins
/// for the rest of what a session start calls, with `program` in setpriv's place as the session's
/// program, `$1` set to `name`, and `$STUB_ROOT` to `root`, which holds the sessions' directory
/// `agent-sessions`.
fn run_with_session_program(
    root: &std::path::Path,
    functions: &str,
    program: &str,
    name: &str,
    body: &str,
) -> Result<std::process::Output> {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("agent-sessions"))?;
    crate::fixtures::write_executable(&bin.join("setpriv"), program)?;
    let script = format!(
        "{functions}\nsummarize_events() {{ cat >/dev/null; }}\nterminate_sessions() {{ :; }}\nseal_opened_sessions() {{ :; }}\nseal_session() {{ :; }}\n\
         AGENT_USER=$(id -un)\nagent_group=$(id -g)\nrunner_root=/nonexistent\nCTX_MODEL=example/model\n{body}"
    );
    Ok(std::process::Command::new("sh")
        .args(["-eu", "-c"])
        .arg(&script)
        .args(["sh", name])
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env("STUB_ROOT", root)
        .env("TEST_CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
        .output()?)
}

/// The runner's functions `names`, one after the other.
fn runner_functions(names: &[&str]) -> Result<String> {
    Ok(names
        .iter()
        .map(|name| crate::fixtures::script_function(name))
        .collect::<Result<Vec<_>>>()?
        .join("\n"))
}

/// The shell line that starts session `$1` with a time limit of `minutes` and waits for it.
fn start_and_wait(minutes: u32) -> String {
    format!("start_session \"$STUB_ROOT/agent-sessions/$1\" {minutes} prompt && wait_sessions\n")
}

/// What starting a session named `name` with `start_session` (the runner's function, or `function`
/// in its place) leaves: the start's output, whether the session's program ran, and what `ctx`
/// said on standard error when that program sent a request as the session.
fn start_session_named(
    root: &std::path::Path,
    function: &str,
    name: &str,
) -> Result<(std::process::Output, bool, String)> {
    let functions = format!(
        "{function}\n{}",
        runner_functions(&["wait_session_process", "wait_sessions"])?
    );
    // The session's program: it notes that it ran and sends one request as the session, to a
    // server that is not there.
    let out = run_with_session_program(
        root,
        &functions,
        "#!/bin/sh\n: > \"$STUB_ROOT/ran\"\n\
         env -u CTX_MEMORY CTX_SERVER=http://127.0.0.1:9 \"$TEST_CTX_BIN\" record rm -- decisions/x.md 2> \"$STUB_ROOT/ctx-stderr\" || :\n",
        name,
        &start_and_wait(1),
    )?;
    let ran = root.join("ran").exists();
    let said = std::fs::read_to_string(root.join("ctx-stderr")).unwrap_or_default();
    Ok((out, ran, said))
}

/// An execution name can be used again, so an earlier run of a session's name can have left its
/// control files beside its directory: `.ended`, `.terminated` and `.status`. `start_session`
/// removes them before the session's program starts, so neither a termination signal nor the
/// judgement of the session's end reads the earlier run's. Control: the program sees the limit
/// the start keeps beside them, `.minutes`, so it looks where they are.
#[test]
fn a_session_start_clears_an_earlier_runs_control_files() -> Result<()> {
    let name = "trial-test.c1";
    let root = scratch("session-reused-name")?;
    let sessions = root.join("agent-sessions");
    std::fs::create_dir_all(&sessions)?;
    for (suffix, text) in [("ended", "1\n"), ("terminated", ""), ("status", "143\n")] {
        std::fs::write(sessions.join(format!("{name}.{suffix}")), text)?;
    }
    let out = runner_functions(&["start_session", "wait_session_process", "wait_sessions"])
        .and_then(|functions| {
            run_with_session_program(
                &root,
                &functions,
                "#!/bin/sh\nsession=\"$STUB_ROOT/agent-sessions/$CTX_SESSION\"\n\
                 for file in minutes ended terminated status; do\n\
                 \t[ ! -e \"$session.$file\" ] || printf '%s\\n' \"$file\"\n\
                 done > \"$STUB_ROOT/seen\"\n",
                name,
                &start_and_wait(1),
            )
        });
    let seen = std::fs::read_to_string(root.join("seen"));
    let status = std::fs::read_to_string(sessions.join(format!("{name}.status")));
    let terminated = sessions.join(format!("{name}.terminated")).exists();
    crate::fixtures::remove_scratch(&root)?;
    let out = out?;
    ensure!(
        out.status.success(),
        "the session did not run (exit {}): {}",
        out.status,
        stderr(&out)
    );
    let seen = seen.context("the session's program did not run")?;
    ensure!(
        seen == "minutes\n",
        "the session's program found these of its control files: {seen:?}"
    );
    let status = status?;
    ensure!(
        status == "0\n" && !terminated,
        "the session's end was not its own: status {status:?}, terminated {terminated}"
    );
    Ok(())
}

/// The line about a session its time limit stopped names that session's own limit, the minutes
/// `start_session` gave it: here its program ends while the model still asks for a tool, as omp
/// does when the limit passes during a tool call.
#[test]
fn a_session_stopped_at_its_time_limit_names_its_own_minutes() -> Result<()> {
    let functions = runner_functions(&[
        "start_session",
        "wait_session_process",
        "wait_sessions",
        "last_model_message",
        "judge_session",
    ])?;
    let event = json!({"type": "message_end", "message": {
        "role": "assistant", "stopReason": "toolUse",
        "content": [{"type": "toolCall", "id": "toolu_0", "name": "ctx_pending", "arguments": {}}]
    }});
    for minutes in [7, 25] {
        let root = scratch("session-time-limit")?;
        let out = run_with_session_program(
            &root,
            &functions,
            &format!("#!/bin/sh\nprintf '%s\\n' '{event}'\n"),
            "trial-test.c1",
            &format!(
                "{}judge_session \"$STUB_ROOT/agent-sessions/$1\" ''\n",
                start_and_wait(minutes)
            ),
        );
        crate::fixtures::remove_scratch(&root)?;
        let out = out?;
        ensure!(
            out.status.success(),
            "{minutes} minutes: the session was not judged (exit {}): {}",
            out.status,
            stderr(&out)
        );
        let said = stderr(&out);
        let lines: Vec<&str> = said
            .lines()
            .filter(|line| line.contains("time limit"))
            .collect();
        ensure!(
            lines
                == [format!(
                    "run-cycle: the session stopped at its {minutes}-minute time limit before it finished"
                )],
            "{minutes} minutes: the time-limit line does not name the session's own limit: {said}"
        );
        let judged: serde_json::Value = serde_json::from_slice(&out.stdout)?;
        ensure!(
            judged.get("stop") == Some(&json!("time-limit")),
            "{minutes} minutes: the session was judged {judged}"
        );
    }
    Ok(())
}

/// `start_session` starts nothing for a name longer than the 128 characters a session id holds,
/// and says so: ctx would send that session's requests and commits under no session id. The
/// control starts the same name with the limit in the refusal raised past it, and its request
/// goes with no id.
#[test]
fn a_session_name_longer_than_a_session_id_starts_nothing() -> Result<()> {
    let function = crate::fixtures::script_function("start_session")?;
    let limit = "[ \"${#start_name}\" -gt 128 ]";
    ensure!(
        function.contains(limit),
        "start_session no longer holds the limit this test raises: {function}"
    );
    let name = "a".repeat(129);
    let refused_root = crate::fixtures::scratch("session-name-refused")?;
    let refused = start_session_named(&refused_root, &function, &name);
    let started_root = crate::fixtures::scratch("session-name-control")?;
    let started = start_session_named(
        &started_root,
        &function.replace(limit, "[ \"${#start_name}\" -gt 100000 ]"),
        &name,
    );
    let refused_dir = refused_root.join("agent-sessions").join(&name).exists();
    crate::fixtures::remove_scratch(&refused_root)?;
    crate::fixtures::remove_scratch(&started_root)?;
    let (out, ran, _) = refused?;
    ensure!(
        !out.status.success() && !ran && !refused_dir,
        "a 129-character name started a session (exit {}, ran {ran}, directory {refused_dir}): {}",
        out.status,
        stderr(&out)
    );
    // The refusal names the session and its length, whatever its wording.
    let said = stderr(&out);
    assert!(said.contains(&name) && said.contains("129"), "{said}");
    let (out, ran, said) = started?;
    ensure!(
        out.status.success() && ran,
        "the control did not start its session (exit {}): {}",
        out.status,
        stderr(&out)
    );
    ensure!(
        said.contains("CTX_SESSION is not sent to the server as this session's id"),
        "the control's session sent its request with an id: {said}"
    );
    Ok(())
}

/// A review session's result, which the earlier thread mode left on a share and which no
/// execution's session names take now, is still named `review` in a report of the whole
/// directory.
#[test]
fn thread_report_names_a_review_session_review() -> Result<()> {
    let h = ReportFixture::new("review-thread-report")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    std::fs::write(
        dir.join("trial-test.r1v1.result.json"),
        json!({
            "session":"trial-test.r1v1","kind":"review","threads":["A"],
            "started":0,"ended":10,"status":0,"done":[],"cost":0.5,"turns":2
        })
        .to_string(),
    )?;
    let out = std::process::Command::new("sh")
        .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
        .arg(&dir)
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report = String::from_utf8(out.stdout)?;
    assert!(
        report.contains("A\ttrial-test.r1v1\treview\t0.5\t10\t2"),
        "{report}"
    );
    Ok(())
}
