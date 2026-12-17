//! The lifecycle of a thread run's sessions: start and wait, termination signals, task attempts
//! and the names sessions carry, and the time limit a session's line names.

use std::collections::BTreeSet;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use crate::fixtures::{runner_lib, script_function};
use crate::thread_fixtures::{answer, field, thread, Harness};

#[test]
fn a_thread_state_file_the_session_could_write_starts_no_session() -> Result<()> {
    let h = Harness::new("thread-state-writable")?;
    let out = h.run("as_agent_user() { return 0; }; load_thread_state")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("thread-state.json"));
    assert!(!h.calls().contains("start "));
    Ok(())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one test observes the complete process interruption and restart"
)]
fn interrupting_two_live_workers_waits_for_exit_and_reassigns_unfinished_threads_on_restart(
) -> Result<()> {
    use crate::fixtures::write_executable;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    let h = Harness::new("thread-process-interruption")?;
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
        ),
    )?;
    let bin = h.root.join("bin");
    std::fs::create_dir(&bin)?;
    write_executable(
        &bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
    )?;
    write_executable(
        &bin.join("omp"),
        r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="${CTX_DATA_DIR:-$TEST_ROOT/data}/agent-sessions/$CTX_SESSION"
trap 'touch "$dir.exited"; exit 143' TERM INT HUP
echo "$$" > "$dir.live"
while [ ! -f "$TEST_ROOT/release" ]; do sleep 0.02; done
result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{reason:"nothing-new",pointers:.new_pointers}]}],notes:[]}' "$dir.threads.json")
jq -nc --arg text "thread-result $result" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}]}}'
touch "$dir.exited"
"#,
    )?;
    let definitions = [
        "start_session",
        "wait_session_process",
        "wait_sessions",
        "terminate_sessions",
        "seal_session",
        "seal_opened_sessions",
        "summarize_events",
    ]
    .iter()
    .map(|n| script_function(n))
    .collect::<Result<Vec<_>>>()?
    .join("\n");
    let body = format!("{definitions}\nagent_group=0\nrunner_root=\"$TEST_ROOT\"\nCTX_MODEL=example/model\nCTX_THREADS_PER_SESSION=1\nrun_threads");
    let mut command = h.command(&body)?;
    command
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = command.spawn()?;
    let started =
        crate::progress::wait_until(&mut child, &h.root, "the two workers to start", || {
            (1..=2).all(|n| {
                h.root
                    .join(format!("data/agent-sessions/trial-test.r1w{n}.live"))
                    .exists()
            })
        });
    if let Err(stall) = started {
        let stderr = crate::progress::stop(child, &h.root);
        anyhow::bail!("workers did not rendezvous: {stall:#}: {stderr}");
    }
    ensure!(Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?
        .success());
    let out = crate::progress::wait_for_child(child, &h.root)?;
    assert!(
        !out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for n in 1..=2 {
        let dir = h
            .root
            .join(format!("data/agent-sessions/trial-test.r1w{n}"));
        assert!(std::path::PathBuf::from(format!("{}.exited", dir.display())).exists());
        assert!(
            dir.join("events.jsonl").exists(),
            "session was not sealed after exit"
        );
        let pid = std::fs::read_to_string(format!("{}.live", dir.display()))?;
        assert!(
            !Command::new("kill")
                .args(["-0", pid.trim()])
                .stderr(Stdio::null())
                .status()?
                .success(),
            "worker still lives after sealing"
        );
    }
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(
        h.get("data/agent-sessions/thread-state.json")?
            .get("failed"),
        Some(&json!({}))
    );
    h.put("release", &json!(true))?;
    let out = crate::progress::wait_for_child(command.spawn()?, &h.root)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

/// A run of the threads in `h`'s pending answer, one thread a worker, through the runner's own
/// `start_session`, `wait_sessions`, termination trap and seal, where each worker's omp is the
/// script `omp` (handed omp's arguments; `setpriv` runs it as it is) and `run_name` is the name the
/// entrypoint gives the run's attempt. Its output is piped, and it leads a process group of its
/// own, so [`crate::progress::wait_for_child`] can stop every process it started.
fn live_run(h: &Harness, omp: &str, run_name: &str) -> Result<Command> {
    live_run_from(h, omp, run_name, &session_functions()?)
}

/// The runner's session functions a run of [`live_run`] defines.
fn session_functions() -> Result<String> {
    Ok([
        "start_session",
        "wait_session_process",
        "wait_sessions",
        "terminate_sessions",
        "seal_session",
        "seal_opened_sessions",
        "summarize_events",
    ]
    .iter()
    .map(|n| script_function(n))
    .collect::<Result<Vec<_>>>()?
    .join("\n"))
}

/// [`live_run`], defining `definitions` as the runner's session functions.
fn live_run_from(h: &Harness, omp: &str, run_name: &str, definitions: &str) -> Result<Command> {
    use crate::fixtures::write_executable;
    use std::os::unix::process::CommandExt as _;
    use std::process::Stdio;
    let bin = h.root.join("bin");
    std::fs::create_dir(&bin)?;
    write_executable(
        &bin.join("setpriv"),
        "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n",
    )?;
    write_executable(&bin.join("omp"), omp)?;
    let body = format!("{definitions}\nagent_group=0\nrunner_root=\"$TEST_ROOT\"\nCTX_MODEL=example/model\nCTX_THREADS_PER_SESSION=1\nrun_name='{run_name}'\nrun_threads");
    let mut command = h.command(&body)?;
    command
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    Ok(command)
}

/// Waits for `child`, a run [`live_run`] started in `h`, to end. A run that stops making progress
/// is stopped, with every process it started, and the wait fails: a session the runner failed to
/// stop would otherwise hold the test forever.
fn wait_for_run(h: &Harness, child: std::process::Child) -> Result<Output> {
    crate::progress::wait_for_child(child, &h.root)
}

/// The end of a worker's omp in [`live_run`]: it reports every thread of its assignment done with
/// nothing new, as its final answer.
const ANSWER_DONE: &str = r#"result=$(jq -c '{done:[.threads[]|{thread:.thread_key,dispositions:[{reason:"nothing-new",pointers:.new_pointers}]}],notes:[]}' "$dir.threads.json")
jq -nc --arg text "thread-result $result" '{type:"message_end",message:{role:"assistant",stopReason:"stop",content:[{type:"text",text:$text}]}}'
"#;

/// The start of a worker's omp in [`live_run`]: it reads its session directory into `dir`, from
/// `--session-dir` when it has one, else from its session name.
const READ_SESSION_DIR: &str = r#"#!/bin/sh
dir=
while [ "$#" -gt 0 ]; do
    if [ "$1" = --session-dir ]; then dir="$2"; shift; fi
    shift
done
[ -n "$dir" ] || dir="${CTX_DATA_DIR:-$TEST_ROOT/data}/agent-sessions/$CTX_SESSION"
"#;

/// The worker of [`live_run`] for threads A and B of [`terminate_one_of_two_workers`]: A's answers
/// at once, B's runs until a termination signal.
fn one_ends_one_runs() -> String {
    format!(
        r#"{READ_SESSION_DIR}trap 'exit 143' TERM INT HUP
if ! jq -e '.threads[0].thread_key == "A"' "$dir.threads.json" >/dev/null; then
    echo "$$" > "$dir.live"
    while :; do sleep 0.02; done
fi
{ANSWER_DONE}"#
    )
}

/// Runs threads A and B, one a worker, in the run whose attempt is named `run_name`: A's worker
/// answers at once, B's runs until a termination signal, which reaches the run once A's worker has
/// ended and B's runs. Then checks that A's worker is judged finished with status 0 and A is
/// handled, while B's is marked terminated and counts no failure.
fn terminate_one_of_two_workers(h: &Harness, run_name: &str) -> Result<()> {
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
        ),
    )?;
    let mut child = live_run(h, &one_ends_one_runs(), run_name)?.spawn()?;
    let sessions = h.root.join("data/agent-sessions");
    let started = crate::progress::wait_until(
        &mut child,
        &h.root,
        "one worker to end while the other runs",
        || {
            sessions.join(format!("{run_name}.r1w1.ended")).exists()
                && sessions.join(format!("{run_name}.r1w2.live")).exists()
        },
    );
    if let Err(stall) = started {
        let stderr = crate::progress::stop(child, &h.root);
        anyhow::bail!(
            "{run_name}: the first worker did not end while the second ran: {stall:#}: {stderr}"
        );
    }
    ensure!(Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?
        .success());
    let out = wait_for_run(h, child)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "{stderr}");
    assert!(
        !sessions
            .join(format!("{run_name}.r1w1.terminated"))
            .exists(),
        "the worker that had ended was marked terminated: {stderr}"
    );
    assert!(
        sessions
            .join(format!("{run_name}.r1w2.terminated"))
            .exists(),
        "the running worker was not marked terminated: {stderr}"
    );
    let result = h.get(&format!("data/agent-sessions/{run_name}.r1w1.result.json"))?;
    assert_eq!(field(&result, "/status")?, &json!(0), "{result}");
    assert_eq!(field(&result, "/done/0/thread")?, &json!("A"), "{result}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    ensure!(state.pointer("/handled/A").is_some(), "{state}");
    ensure!(state.pointer("/handled/B").is_none(), "{state}");
    assert_eq!(field(&state, "/failed")?, &json!({}), "{state}");
    Ok(())
}

/// A termination signal marks only the sessions still running. A worker that ended with its final
/// answer before the signal keeps that end: it is judged finished with status 0 and its done thread
/// is handled, while the worker still running is marked terminated and counts no failure.
#[test]
fn a_termination_marks_only_the_workers_still_running() -> Result<()> {
    let h = Harness::new("thread-termination-finished-worker")?;
    terminate_one_of_two_workers(&h, "trial-test")
}

/// A runner that dies on the termination signal without stopping its sessions, as one without
/// the `terminate_sessions` trap, leaves its workers running, and they hold the run's output
/// pipes after it has ended. The wait must not hang on them: it fails once the run has made no
/// progress for its idle limit, and leaves no process of the run behind.
#[test]
fn a_run_that_leaves_its_workers_running_fails_the_wait_and_leaves_none() -> Result<()> {
    let h = Harness::new("thread-termination-untrapped")?;
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
        ),
    )?;
    let trap = "trap terminate_sessions TERM INT HUP\n";
    let definitions = session_functions()?;
    ensure!(definitions.matches(trap).count() == 1, "the session trap");
    let untrapped = definitions.replacen(trap, "", 1);
    let mut child = live_run_from(&h, &one_ends_one_runs(), "trial-test", &untrapped)?.spawn()?;
    let group = child.id();
    let sessions = h.root.join("data/agent-sessions");
    let started = crate::progress::wait_until(
        &mut child,
        &h.root,
        "one worker to end while the other runs",
        || {
            sessions.join("trial-test.r1w1.ended").exists()
                && sessions.join("trial-test.r1w2.live").exists()
        },
    );
    if let Err(stall) = started {
        let stderr = crate::progress::stop(child, &h.root);
        anyhow::bail!("the first worker did not end while the second ran: {stall:#}: {stderr}");
    }
    ensure!(Command::new("kill")
        .args(["-TERM", &group.to_string()])
        .status()?
        .success());
    let idle_limit = std::time::Duration::from_secs(10);
    let waited = crate::progress::wait_for_child_within(
        child,
        &h.root,
        idle_limit,
        crate::progress::RUN_CAP,
    );
    let failure = match waited {
        Ok(out) => anyhow::bail!("the wait passed a run that left its workers: {out:?}"),
        Err(failure) => format!("{failure:#}"),
    };
    assert!(failure.contains("made no progress"), "{failure}");
    // The group is killed before the wait returns; its processes may take a moment to be reaped.
    let mut left = String::new();
    for _ in 0..300 {
        let found = Command::new("pgrep")
            .args(["-g", &group.to_string()])
            .output()?;
        left = String::from_utf8_lossy(&found.stdout).trim().to_owned();
        if left.is_empty() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert!(left.is_empty(), "processes of the run left behind: {left}");
    Ok(())
}

/// An execution name can be used again (`CTX_EXECUTION` is the deployment's to set, not only
/// Cloud Run's), and an earlier run of that name left its sessions' control files beside their
/// directories: `.ended`, `.terminated` and `.status`. They change nothing in the new run: its
/// finished worker is judged on its own end, and the termination signal reaches and stops its
/// running worker, though the earlier run left that name `.ended`. The earlier run's transcript
/// stays, and the new capture is kept beside it.
#[test]
fn a_reused_session_names_earlier_control_files_change_nothing() -> Result<()> {
    let h = Harness::new("thread-reused-name")?;
    let sessions = h.root.join("data/agent-sessions");
    let earlier = sessions.join("trial-test.r1w1");
    std::fs::create_dir_all(&earlier)?;
    std::fs::write(
        earlier.join("events.jsonl"),
        "the earlier run's transcript\n",
    )?;
    for (name, text) in [
        ("trial-test.r1w1.terminated", ""),
        ("trial-test.r1w1.ended", "1\n"),
        ("trial-test.r1w1.status", "143\n"),
        ("trial-test.r1w2.ended", "1\n"),
    ] {
        std::fs::write(sessions.join(name), text)?;
    }
    terminate_one_of_two_workers(&h, "trial-test")?;
    let pid = std::fs::read_to_string(sessions.join("trial-test.r1w2.live"))?;
    ensure!(
        !Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()?
            .success(),
        "the running worker still lives after the run"
    );
    assert_eq!(
        std::fs::read_to_string(earlier.join("events.jsonl"))?,
        "the earlier run's transcript\n"
    );
    ensure!(
        earlier.join("events.1.jsonl").exists(),
        "the new run's capture was not kept beside the earlier transcript"
    );
    Ok(())
}

/// Cloud Run runs a failed execution's task again under the execution's name, and the later
/// attempt names its sessions `<execution>.a<N>…`. What the first attempt left at its own names, a
/// sealed transcript and its `.terminated`, `.ended`, `.status` and `.result.json`, changes nothing
/// in the later attempt: its finished worker is judged on its own end, and a worker of it still
/// running when the signal comes is marked terminated, though the first attempt left that name
/// `.ended`. The first attempt's transcript and result stay as they were.
#[test]
fn an_earlier_task_attempts_session_files_change_nothing_in_a_later_attempt() -> Result<()> {
    let h = Harness::new("thread-later-attempt")?;
    let sessions = h.root.join("data/agent-sessions");
    let earlier = sessions.join("trial-test.r1w1");
    std::fs::create_dir_all(&earlier)?;
    std::fs::write(
        earlier.join("events.jsonl"),
        "the first attempt's transcript\n",
    )?;
    let earlier_result = json!({"session":"trial-test.r1w1","kind":"worker","threads":["A"],"started":1,"ended":2,"status":143,"done":[],"cost":null,"turns":0});
    h.put(
        "data/agent-sessions/trial-test.r1w1.result.json",
        &earlier_result,
    )?;
    for (name, text) in [
        ("trial-test.r1w1.terminated", ""),
        ("trial-test.r1w1.ended", "1\n"),
        ("trial-test.r1w1.status", "143\n"),
        ("trial-test.r1w2.ended", "1\n"),
    ] {
        std::fs::write(sessions.join(name), text)?;
    }
    terminate_one_of_two_workers(&h, "trial-test.a1")?;
    assert_eq!(
        std::fs::read_to_string(earlier.join("events.jsonl"))?,
        "the first attempt's transcript\n"
    );
    assert_eq!(
        h.get("data/agent-sessions/trial-test.r1w1.result.json")?,
        earlier_result
    );
    ensure!(
        !earlier.join("events.1.jsonl").exists(),
        "a later attempt's capture went into the first attempt's transcript"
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
/// its first task attempt and in a later one, a maintenance pass's chunk sessions, their fresh
/// sessions and the two halves of a chunk run again among them, and no name of another
/// execution, of an attempt numbered 0 or with a leading zero, or of another shape.
#[test]
fn one_session_name_pattern_takes_both_attempt_forms_and_nothing_else() -> Result<()> {
    let taken = [
        "trial-test",
        "trial-test-retry",
        "trial-test.r1w1",
        "trial-test.r9w8",
        "trial-test.r1x",
        "trial-test.r1xr",
        "trial-test.r1g",
        "trial-test.r1gr",
        "trial-test.a2.r9g",
        "trial-test.a2.r9gr",
        "trial-test.a1",
        "trial-test.a1-retry",
        "trial-test.a1.r1w1",
        "trial-test.a12.r2x",
        "trial-test.a99.r9xr",
        "trial-test.c1",
        "trial-test.c68r",
        "trial-test.a2.c3",
        "trial-test.a2.c3r",
        "trial-test.c1a",
        "trial-test.c12b",
        "trial-test.a2.c3a",
    ];
    let refused = [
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
    let h = Harness::new("thread-report-attempts")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for (session, key) in [
        ("trial-test.r1w1", "A"),
        ("trial-test.a1.r1w1", "B"),
        ("trial-test2.r1w1", "C"),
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
        BTreeSet::from(["trial-test.a1.r1w1", "trial-test.r1w1"]),
        "{rows}"
    );
    Ok(())
}

/// A sessions directory as a share a schedule runs on holds it after about a month: 30,000 results
/// of other executions, `ctx-agent-execution-<n>.r1w1`, and one each of `ctx-agent-target` and
/// `ctx-agent-target2`, every one with thread `k`, cost 0.5, one second and one turn. Their paths
/// together pass the command-line limit for one program.
fn long_running_share(h: &Harness) -> Result<std::path::PathBuf> {
    let dir = h.root.join("agent-sessions-of-a-long-running-share");
    std::fs::create_dir(&dir)?;
    let result = |session: &str| {
        json!({"session":session,"kind":"worker","threads":["k"],"started":1,"ended":2,"status":0,
            "done":[],"cost":0.5,"turns":1})
        .to_string()
    };
    for i in 0..30_000 {
        let session = format!("ctx-agent-execution-{i}.r1w1");
        std::fs::write(dir.join(format!("{session}.result.json")), result(&session))?;
    }
    for session in ["ctx-agent-target.r1w1", "ctx-agent-target2.r1w1"] {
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
    let h = Harness::new("thread-report-scale")?;
    let dir = long_running_share(&h)?;
    let out = thread_report(&dir, Some("ctx-agent-target"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let rows = String::from_utf8(out.stdout)?;
    assert_eq!(
        rows.lines().collect::<Vec<_>>(),
        [
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "k\tctx-agent-target.r1w1\tnot-done\t0.5\t1\t1",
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
    let h = Harness::new("thread-report-scale-all")?;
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
    ensure!(lines.contains(&"k\tctx-agent-target.r1w1\tnot-done\t0.5\t1\t1"));
    ensure!(lines.contains(&"k\tctx-agent-execution-29999.r1w1\tnot-done\t0.5\t1\t1"));
    Ok(())
}

/// A small directory: three results, named so that byte order (`B` before `a`, `-` before `.`)
/// decides their order, a cross-thread step among them.
fn small_share(h: &Harness) -> Result<std::path::PathBuf> {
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
    let h = Harness::new("thread-report-small")?;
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
        let h = Harness::new("thread-report-unreadable")?;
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

/// thread-report.sh gives each thread of an execution its session's cost, wall time and turns,
/// split evenly among the threads one session worked, and a total.
#[test]
fn thread_report_gives_each_thread_its_sessions_cost_and_wall_time() -> Result<()> {
    let h = Harness::new("thread-report")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for (name, threads, cost, ended) in [
        ("trial-A.r1w1", vec!["A"], 0.42, 160),
        ("trial-A.r1w2", vec!["B", "C"], 1.0, 200),
    ] {
        let done = threads
            .iter()
            .map(|key| json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":[]}]}))
            .collect::<Vec<_>>();
        std::fs::write(
            dir.join(format!("{name}.result.json")),
            serde_json::to_vec(
                &json!({"session":name,"threads":threads,"done":done,"cost":cost,"started":100,"ended":ended,"turns":2}),
            )?,
        )?;
    }
    let out = thread_report(&dir, Some("trial-A"))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        vec![
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "A\ttrial-A.r1w1\twritten\t0.42\t60\t2",
            "B\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "C\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "total\t\t\t1.42\t160\t4"
        ]
    );
    Ok(())
}

/// thread-report.sh fails, naming the thread, when a session that worked it has no cost.
#[test]
fn thread_report_fails_when_a_thread_has_no_cost_line() -> Result<()> {
    let h = Harness::new("thread-report-no-cost")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["echo:C0EXAMPLE01/1"],"done":[],"cost":null,"started":100,"ended":160,"turns":0}),
        )?,
    )?;
    let out = thread_report(&dir, Some("trial-A"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("echo:C0EXAMPLE01/1"));
    Ok(())
}

/// thread-report.sh refuses a directory with no session result, rather than report a cost of 0.
#[test]
fn thread_report_refuses_an_empty_population_instead_of_reporting_zero_cost() -> Result<()> {
    let h = Harness::new("thread-report-empty")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    let out = thread_report(&dir, Some("trial-A"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no session results"));
    Ok(())
}

/// thread-report.sh reports a session's real cost of 0 as 0, not as a missing cost.
#[test]
fn thread_report_accepts_a_real_zero_cost_without_treating_missing_cost_as_zero() -> Result<()> {
    let h = Harness::new("thread-report-zero-cost")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["A"],"cost":0,"started":100,"ended":101,"turns":1}),
        )?,
    )?;
    let out = thread_report(&dir, Some("trial-A"))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(
        text.lines()
            .nth(1)
            .context("A row")?
            .split('\t')
            .nth(3)
            .context("A cost")?
            .parse::<f64>()?,
        0.0
    );
    Ok(())
}

/// thread-report.sh reads the results `write_session_result` writes, over 128 KiB each, with each
/// worker session's own end time, and reports a thread's cost only when every turn of its session
/// has one: a turn with no cost fails the report, naming the thread.
#[test]
fn thread_report_reads_large_runner_results_with_each_childs_end_time_and_complete_cost_only(
) -> Result<()> {
    for missing in [true, false] {
        let h = Harness::new("thread-report-runner-results")?;
        for (worker, threads, costs, ended) in [
            (
                "w1",
                vec!["A"],
                vec![Some(0.125), if missing { None } else { Some(0.375) }],
                160,
            ),
            ("w2", vec!["B", "C"], vec![Some(0.25), Some(0.75)], 200),
        ] {
            let session = format!("trial-A.r1{worker}");
            std::fs::create_dir(h.root.join(&session))?;
            h.put(&format!("{session}/.started"), &json!(true))?;
            let touched = Command::new("touch")
                .args(["-d", "@100"])
                .arg(h.root.join(format!("{session}/.started")))
                .status()?;
            ensure!(touched.success(), "could not set fixture start time");
            h.put(&format!("{session}.ended"), &json!(ended))?;
            h.put("assignment",&json!({"threads":threads.iter().map(|key|json!({"thread_key":key})).collect::<Vec<_>>()}))?;
            let proofs = (0..5000)
                .map(|n| format!("echo:C0EXAMPLE01/{n:020}"))
                .collect::<Vec<_>>();
            h.put("result",&json!({"done":threads.iter().map(|key|json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":proofs}]})).collect::<Vec<_>>(),"notes":[]}))?;
            assert!(std::fs::metadata(h.root.join("result"))?.len() > 128 * 1024);
            let events=costs.into_iter().map(|cost|json!({"type":"message_end","message":{"role":"assistant","content":[],"usage":cost.map(|n|json!({"cost":{"total":n}}))}}).to_string()).collect::<Vec<_>>().join("\n");
            std::fs::write(
                h.root.join(format!("{session}.events.json")),
                format!("{events}\n"),
            )?;
            let out=h.run(&format!("ctx_session={session}; write_session_result \"$TEST_ROOT/{session}\" worker 0 \"$(thread_session_fields \"$TEST_ROOT/assignment\" \"$(cat \"$TEST_ROOT/result\")\")\""))?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let out = thread_report(&h.root, Some("trial-A"))?;
        if missing {
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("no cost for thread A"));
        } else {
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rows = String::from_utf8(out.stdout)?;
            assert!(
                rows.contains("A\ttrial-A.r1w1\twritten\t0.5\t60\t2\n"),
                "{rows}"
            );
            assert!(
                rows.contains("B\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(
                rows.contains("C\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(rows.contains("total\t\t\t1.5\t160\t4\n"), "{rows}");
        }
    }
    Ok(())
}

/// Each session's requests and commits carry its own name in `CTX_SESSION`, and the runner's own
/// requests carry the execution's: the marker move after a round's workers is the runner's, not
/// the last worker's.
#[test]
fn the_runner_names_the_execution_and_each_session_its_own_name() -> Result<()> {
    let h = Harness::new("thread-session-names")?;
    let first = answer(
        &[("w1", None)],
        &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
    );
    h.put("pending", &first)?;
    // The first round works the answer above; the next read finds nothing pending.
    h.put("pending-answers", &json!([answer(&[], &[])]))?;
    let omp = format!(
        "{READ_SESSION_DIR}printf '%s %s\\n' \"${{dir##*/}}\" \"${{CTX_SESSION-}}\" >> \"$TEST_ROOT/omp-sessions\"\n{ANSWER_DONE}"
    );
    let out = wait_for_run(&h, live_run(&h, &omp, "trial-test")?.spawn()?)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let seen = std::fs::read_to_string(h.root.join("omp-sessions"))?;
    let mut seen: Vec<&str> = seen.lines().collect();
    seen.sort_unstable();
    assert_eq!(
        seen,
        [
            "trial-test.r1w1 trial-test.r1w1",
            "trial-test.r1w2 trial-test.r1w2"
        ]
    );
    let named = std::fs::read_to_string(h.root.join("ctx-sessions"))?;
    ensure!(
        named.contains("trial-test --json marker advance w1"),
        "no marker advance: {named}"
    );
    ensure!(
        named
            .lines()
            .all(|line| line.split(' ').next() == Some("trial-test")),
        "a runner request carries a session's name: {named}"
    );
    Ok(())
}

/// The line about a worker its time limit stopped names that worker's own limit, 25 minutes, and
/// not the 50 minutes of a windows-mode session.
#[test]
fn a_worker_stopped_at_its_time_limit_names_its_own_limit() -> Result<()> {
    let h = Harness::new("thread-worker-time-limit")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    h.put("pending-answers", &json!([answer(&[], &[])]))?;
    let omp = format!(
        "{READ_SESSION_DIR}printf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{{\"type\":\"toolCall\",\"name\":\"bash\"}}]}}}}'\n"
    );
    let out = wait_for_run(&h, live_run(&h, &omp, "trial-test")?.spawn()?)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<&str> = stderr
        .lines()
        .filter(|line| line.contains("time limit"))
        .collect();
    assert_eq!(
        lines,
        ["run-cycle: the session stopped at its 25-minute time limit before it finished"],
        "{stderr}"
    );
    Ok(())
}

/// A termination signal can arrive while no session runs: after a round's workers end, or after
/// its cross-thread session ends. The run must record it there, start no further session and
/// begin no further round.
#[test]
fn a_termination_between_sessions_starts_no_further_session_or_round() -> Result<()> {
    let definitions = script_function("terminate_sessions")?;
    for (after, wanted) in [
        ("r1w1", vec!["start trial-test.r1w1"]),
        ("r1x", vec!["start trial-test.r1w1", "start trial-test.r1x"]),
    ] {
        let h = Harness::new("thread-termination-between-sessions")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
        )?;
        h.put(
            "pending-answers",
            &json!([answer(&[("w2", None)], &[thread("B", 1, &["w2"])])]),
        )?;
        h.put("answers",&json!([{"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]},{"written":["decisions/x.md"]}]))?;
        std::fs::write(
            h.root.join("after-session"),
            format!("#!/bin/sh\ncase \"$1\" in *.{after}) ;; *) exit 0 ;; esac\n: > \"$TEST_ROOT/termed\"\nkill -TERM \"$RUNNER_PID\"\n"),
        )?;
        let out = h.run(&format!(
            "{definitions}\nRUNNER_PID=$$; export RUNNER_PID\nrunning_sessions=\ntrap terminate_sessions TERM INT HUP\nrun_threads"
        ))?;
        let calls = h.calls();
        let starts: Vec<_> = calls.lines().filter(|l| l.starts_with("start ")).collect();
        assert!(h.root.join("termed").exists(), "{after}: {calls}");
        assert_eq!(starts, wanted, "{after}: {calls}");
        assert!(!calls.contains("pending"), "{after}: {calls}");
        assert!(!out.status.success(), "{after}: {calls}");
        if after == "r1w1" {
            assert!(!calls.contains("marker advance"), "{calls}");
        }
    }
    Ok(())
}

/// A termination signal that arrives while the runner reads a worker's context stops the run
/// before the next context read, so it ends within the 30 seconds its supervisor allows instead of
/// reading on for the rest of the round's 300-second context budget.
#[test]
fn a_termination_during_context_reads_stops_before_the_next_read_and_starts_no_session(
) -> Result<()> {
    let h = Harness::new("thread-termination-context")?;
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
        ),
    )?;
    let definitions = script_function("terminate_sessions")?;
    let out = h.run(&format!(
        r#"{definitions}
RUNNER_PID=$$; export RUNNER_PID
running_sessions=
trap terminate_sessions TERM INT HUP
timeout() {{
    [ "$1" != --foreground ] || shift
    shift
    if [ ! -f "$TEST_ROOT/termed" ]; then : > "$TEST_ROOT/termed"; kill -TERM "$RUNNER_PID"; fi
    "$@"
}}
run_threads"#
    ))?;
    let calls = h.calls();
    assert!(h.root.join("termed").exists(), "{calls}");
    assert_eq!(
        calls.lines().filter(|l| l.contains(" context ")).count(),
        1,
        "{calls}"
    );
    assert!(!calls.contains("start "), "{calls}");
    assert!(!out.status.success(), "{calls}");
    Ok(())
}

/// A termination signal can also arrive inside the cross-thread step before its session starts:
/// during `ctx rules`, during the round sweep, whether it finds a problem or none, or after a
/// first cross-thread session a model error ended and before its retry. No cross-thread session
/// starts after it, and the round moves no marker.
#[test]
fn a_termination_before_a_cross_thread_session_starts_no_cross_thread_session() -> Result<()> {
    let definitions = script_function("terminate_sessions")?;
    let note = json!({"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]});
    for during in ["rules", "sweep", "clean sweep", "retry"] {
        let h = Harness::new("thread-termination-before-cross")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
        )?;
        let answers = match during {
            "rules" => json!([note, {"written":["decisions/x.md"]}]),
            "sweep" | "clean sweep" => json!([{}, {"written":["decisions/x.md"]}]),
            _ => json!([note, {"stop":"error"}, {"written":["decisions/x.md"]}]),
        };
        h.put("answers", &answers)?;
        if during == "retry" {
            std::fs::write(
                h.root.join("after-session"),
                "#!/bin/sh\ncase \"$1\" in *.r1x) ;; *) exit 0 ;; esac\n: > \"$TEST_ROOT/termed\"\nprintf 'TERM\\n' >> \"$TEST_ROOT/calls\"\nkill -TERM \"$RUNNER_PID\"\n",
            )?;
        }
        // The step the signal arrives in, and whether the sweep finds a problem.
        let at = during.trim_start_matches("clean ");
        let finds = during == "sweep";
        let body = format!(
            r#"{definitions}
RUNNER_PID=$$; export RUNNER_PID
running_sessions=
trap terminate_sessions TERM INT HUP
term_once() {{
    if [ "$1" = {at} ] && [ ! -f "$TEST_ROOT/termed" ]; then
        : > "$TEST_ROOT/termed"; printf 'TERM\n' >> "$TEST_ROOT/calls"; kill -TERM "$RUNNER_PID"
    fi
}}
ctx() {{
    printf '%s\n' "$*" >> "$TEST_ROOT/calls"
    [ "${{1-}}" != --json ] || shift
    case "$*" in
    *pending*) cat "$TEST_ROOT/pending" ;;
    'rules '*) term_once rules; echo '{{"data":{{"cycle_log":null}}}}' ;;
    sweep*)
        term_once sweep
        if [ {finds} = true ]; then echo '{{"data":{{"findings":["planted"]}}}}'; return 1; fi ;;
    *'marker show'*) cat "$TEST_ROOT/marker" ;;
    'marker advance '*) jq -n --arg w "$3" '{{data:{{marker:{{window:$w}}}}}}' > "$TEST_ROOT/marker" ;;
    'record show '*) printf '%s\n' '{{"data":{{}}}}' ;;
    *context*) printf '%s\n' '{{"data":{{"subjects":[],"items":[]}}}}' ;;
    *) printf '%s\n' '{{"data":{{}}}}' ;;
    esac
}}
run_threads"#
        );
        let out = h.run(&body)?;
        let calls = h.calls();
        let after: Vec<&str> = calls.lines().skip_while(|l| *l != "TERM").collect();
        assert!(h.root.join("termed").exists(), "{during}: {calls}");
        assert!(
            !after.iter().any(|l| l.starts_with("start ")),
            "{during}: a session started after SIGTERM: {after:?}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !after.iter().any(|l| l.contains("marker advance")),
            "{during}: {after:?}"
        );
        assert!(!out.status.success(), "{during}: {calls}");
    }
    Ok(())
}
