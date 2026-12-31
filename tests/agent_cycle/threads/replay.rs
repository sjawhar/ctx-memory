//! Operator replay and release through the current thread runner.

use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use super::harness::Harness;
use crate::filesystem::{AgentUser, CycleRig};

/// The `ctx` of these tests, in the harness's stand-in's place: it notes each call in `calls`,
/// resolves any pointers to two fixed threads, answers the harness's pending page, and fails each
/// replay extract while `fail-extraction` is there.
const SERVER: &str = r#"
job_ctx() {
    printf '%s\n' "$*" >> "$TEST_ROOT/calls"
    case "$*" in
        'pending --threads --json') cat "$TEST_ROOT/pending" ;;
        'thread --json '*)
            printf '%s\n' '{"data":{"threads":[{"thread_key":"echo:C0EXAMPLE01","records":[],"stored_messages":2},{"thread_key":"echo:C0EXAMPLE02","records":[],"stored_messages":1}]}}' ;;
        '--json thread --unit '*) printf '%s\n' '{"data":{"ledger":null}}' ;;
        'extract --replay '*)
            if [ -f "$TEST_ROOT/fail-extraction" ]; then
                return 1
            fi
            printf '%s\n' '{"type":"message_end"}' ;;
        'extract release '*) printf '%s\n' '{"data":{"released":true}}' ;;
        *) echo "unexpected ctx call: $*" >&2; return 1 ;;
    esac
}
"#;

/// A harness for these tests, with an empty pending page.
fn harness(label: &str) -> Result<Harness> {
    Harness::new(label, &[], &json!({}))
}

/// Runs `body` with [`SERVER`] as `ctx`.
fn run(h: &Harness, body: &str) -> Result<std::process::Output> {
    h.run(&format!("{SERVER}\n{body}"))
}

/// Every `ctx` call [`SERVER`] answered, one a line.
fn calls(h: &Harness) -> String {
    std::fs::read_to_string(h.root.join("calls")).unwrap_or_default()
}

#[test]
fn replay_runs_the_listed_threads_and_moves_no_marker() -> Result<()> {
    let h = harness("thread-replay")?;
    std::fs::write(
        h.root.join("replay.txt"),
        "echo:C0EXAMPLE01/reply\necho:C0EXAMPLE01/record\necho:C0EXAMPLE02/record\n",
    )?;
    let out = run(
        &h,
        "read_replay_threads \"$TEST_ROOT/replay.txt\"; run_threads",
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = calls(&h);
    assert!(!calls.contains("marker advance"), "{calls}");
    assert!(!calls.contains("pending"), "{calls}");
    assert!(
        calls.contains("extract --replay --session runner-test --first 1 echo:C0EXAMPLE01"),
        "{calls}"
    );
    assert!(
        calls.contains("extract --replay --session runner-test --first 2 echo:C0EXAMPLE02"),
        "{calls}"
    );
    assert_eq!(
        calls
            .lines()
            .filter(|line| line.starts_with("extract --replay "))
            .count(),
        2,
        "{calls}"
    );
    Ok(())
}

#[test]
fn replay_refuses_a_threads_file_with_a_line_that_is_not_a_pointer() -> Result<()> {
    let h = harness("thread-replay-bad")?;
    std::fs::write(
        h.root.join("replay.txt"),
        "echo:C0EXAMPLE01/record\nnot a pointer\n",
    )?;
    let out = run(&h, "read_replay_threads \"$TEST_ROOT/replay.txt\"")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("pointer"));
    assert!(!calls(&h).contains("extract "));
    Ok(())
}

#[test]
fn a_replay_that_succeeds_after_a_prior_failure_does_not_keep_a_transient_blocked_exit(
) -> Result<()> {
    let h = harness("thread-replay-recovered")?;
    std::fs::write(h.root.join("replay.txt"), "echo:C0EXAMPLE01/record\n")?;
    std::fs::write(h.root.join("fail-extraction"), "")?;
    let body = "read_replay_threads \"$TEST_ROOT/replay.txt\"; run_threads";
    let first = run(&h, body)?;
    assert!(
        !first.status.success(),
        "failed extraction reported success"
    );
    std::fs::remove_file(h.root.join("fail-extraction"))?;
    let second = run(&h, body)?;
    ensure!(
        second.status.success(),
        "all replay keys recovered but the replay failed: {}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!calls(&h).contains("marker advance"));
    Ok(())
}

#[test]
fn thread_release_uses_the_server_ledger() -> Result<()> {
    let h = harness("thread-release")?;
    let out = run(&h, "release_thread echo:C0EXAMPLE01 nothing-new")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(value, json!({"data":{"released":true}}));
    assert_eq!(
        calls(&h),
        "extract release echo:C0EXAMPLE01 --reason nothing-new\n"
    );
    assert!(!h.root.join("data/dispositions").exists());
    assert!(!h
        .root
        .join("data/agent-sessions/thread-state.json")
        .exists());
    Ok(())
}

/// A windows-mode release's share: the sessions' directory, which the entrypoint makes, and a
/// pending page with one thread of two new messages.
fn windows_release_fixture(h: &Harness) -> Result<()> {
    std::fs::create_dir_all(h.root.join("data/agent-sessions"))?;
    h.pending(&json!({"data":{
        "windows":[{"window":"20261212T001500Z-0000",
            "window_end":"2026-12-12T00:15:00Z",
            "listed_pointers":["echo:A/0","echo:A/1"]}],
        "threads":[{"thread_key":"echo:A","new_pointers":["echo:A/0","echo:A/1"],
            "windows":["20261212T001500Z-0000"],"delivered":[]}]
    }}))
}

/// A windows-mode release makes the disposition ledger root's alone, writes a line with its reason
/// for each of the thread's new messages and the thread's state, and calls no `ctx extract`; the
/// next cycle's ledger read then passes the window.
#[test]
fn release_records_its_reason_and_lets_the_next_cycle_pass_the_window() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let h = harness("windows-release")?;
    windows_release_fixture(&h)?;
    let out = run(
        &h,
        r#"CTX_INGEST_MODE=windows
        release_thread echo:A nothing-new
        marker_action "$pending" "$(passable_windows "$pending")"
    "#,
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("advance 20261212T001500Z-0000"));
    let state: Value = serde_json::from_slice(&std::fs::read(
        h.root.join("data/agent-sessions/thread-state.json"),
    )?)?;
    assert_eq!(
        state.pointer("/handled/echo:A/outcome"),
        Some(&json!("released:nothing-new"))
    );
    let mode = |path: &str| -> Result<u32> {
        Ok(std::fs::metadata(h.root.join(path))?.permissions().mode() & 0o777)
    };
    assert_eq!(mode("data/dispositions")?, 0o700);
    assert_eq!(
        mode("data/dispositions/20261212T001500Z-0000.jsonl")?,
        0o600
    );
    let ledger =
        std::fs::read_to_string(h.root.join("data/dispositions/20261212T001500Z-0000.jsonl"))?;
    let entries: Vec<Value> = ledger
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?;
    assert_eq!(entries.len(), 2);
    for (entry, pointer) in entries.iter().zip(["echo:A/0", "echo:A/1"]) {
        assert_eq!(entry.get("pointer"), Some(&json!(pointer)));
        assert_eq!(entry.get("reason"), Some(&json!("released:nothing-new")));
    }
    assert!(!calls(&h).contains("extract "));
    Ok(())
}

#[test]
fn release_refuses_a_key_the_pending_answer_does_not_list_and_a_reason_not_in_the_list(
) -> Result<()> {
    let h = harness("windows-release-bad")?;
    windows_release_fixture(&h)?;
    for body in [
        "CTX_INGEST_MODE=windows; release_thread echo:Z nothing-new",
        "CTX_INGEST_MODE=windows; release_thread echo:A maybe",
    ] {
        assert!(!run(&h, body)?.status.success());
    }
    assert!(!calls(&h).contains("extract "));
    assert!(!h
        .root
        .join("data/agent-sessions/thread-state.json")
        .exists());
    Ok(())
}

/// The `ctx` of a replay through the whole runner, `run-cycle.sh replay`: it notes each call in
/// `calls` in `root`, answers the runner's read of the marker, resolves any pointer to the thread
/// `echo:C0EXAMPLE01`, and after the call of a replay extract notes `credential given` when that
/// call holds the model key in the file `CTX_MODEL_KEY_FILE` names and not in its environment.
/// Any other call it notes and fails.
fn whole_runner_server(root: &Path) -> String {
    let root = root.display();
    format!(
        r#"#!/bin/sh
printf '%s\n' "$*" >> '{root}/calls'
case "$*" in
    'marker show --json')
        printf '%s\n' '{{"version":1,"command":"marker show","data":{{"marker":{{"version":1,"window":"20261127T010000Z-0000"}}}}}}' ;;
    'thread --json '*)
        printf '%s\n' '{{"data":{{"threads":[{{"thread_key":"echo:C0EXAMPLE01","records":[],"stored_messages":2}}]}}}}' ;;
    'extract --replay '*)
        if [ -z "${{ANTHROPIC_API_KEY-}}" ] && [ "$(cat "$CTX_MODEL_KEY_FILE")" = not-a-key ]; then
            echo 'credential given' >> '{root}/calls'
        fi
        printf '%s\n' '{{"type":"extract_end","thread":"echo:C0EXAMPLE01","covered_through":"20261127T020000Z-0000"}}' ;;
    *) echo "unexpected ctx call: $*" >&2; exit 1 ;;
esac
"#
    )
}

/// Whether a replay through the whole runner did what a replay does: it exited 0, called
/// `ctx extract --replay` for the thread of its one pointer with the model key in a file and not
/// in its environment, read no pending page, moved no marker and started no session. `calls` is
/// [`whole_runner_server`]'s log, `started` the stand-in session's, `said` the runner's output.
fn replayed_without_a_session(success: bool, calls: &str, started: &str, said: &str) -> Result<()> {
    ensure!(success, "the replay failed: {said}");
    ensure!(
        calls.contains(
            "extract --replay --session ctx-agent-test-1 --first 1 echo:C0EXAMPLE01\n\
             credential given\n"
        ),
        "the replay did not reach ctx extract with the model key in a file (calls: {calls:?}): \
         {said}"
    );
    ensure!(
        !calls
            .lines()
            .any(|line| line.starts_with("pending") || line.starts_with("marker advance")),
        "the replay read a pending page or moved the marker (calls: {calls:?}): {said}"
    );
    ensure!(
        started.is_empty(),
        "the replay started a session (started: {started:?}): {said}"
    );
    Ok(())
}

/// Runs `run-cycle.sh replay <absolute pointers file>`, the runner itself from its first line,
/// over `rig`, with a pointers file naming one message of the thread `echo:C0EXAMPLE01`,
/// [`whole_runner_server`] as `ctx`, and as `omp` a stand-in that notes each start in a directory
/// any user can write, so a session started as `ctx-agent` is noted too. Removes the rig, then
/// checks the run with [`replayed_without_a_session`].
fn replay_through_the_whole_runner(rig: CycleRig) -> Result<()> {
    let pointers = rig.root.join("pointers.txt");
    std::fs::write(&pointers, "echo:C0EXAMPLE01/reply\n")?;
    let sessions = rig.root.join("sessions");
    std::fs::create_dir(&sessions)?;
    std::fs::set_permissions(&sessions, std::fs::Permissions::from_mode(0o1777))?;
    let omp = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n",
        sessions.join("started").display()
    );
    let out = rig
        .stand_ins_command(&whole_runner_server(&rig.root), &omp, &[])?
        .arg("replay")
        .arg(&pointers)
        .output()?;
    let calls = std::fs::read_to_string(rig.root.join("calls")).unwrap_or_default();
    let started = std::fs::read_to_string(sessions.join("started")).unwrap_or_default();
    rig.remove()?;
    replayed_without_a_session(
        out.status.success(),
        &calls,
        &started,
        &format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

/// The whole runner takes `replay <absolute pointers file>` through its argument parsing, its
/// credential handoff and its dispatch to `ctx extract --replay` for the thread of each pointer,
/// and moves no marker and starts no session. The runner believes it started as root
/// ([`CycleRig::pretend_root`]); [`a_replay_through_the_whole_runner_extracts_its_thread_as_root`]
/// runs it as root.
#[test]
fn a_replay_through_the_whole_runner_extracts_its_thread() -> Result<()> {
    let rig = CycleRig::new("whole-runner-replay")?;
    rig.pretend_root()?;
    replay_through_the_whole_runner(rig)
}

/// [`a_replay_through_the_whole_runner_extracts_its_thread`] as a real root run, with `ctx-agent`
/// a real user, so `id`, `setpriv` and the `chown` of the key file to that user are the system's.
///
/// The test makes and removes the system user `ctx-agent`, so it runs as root only where
/// `CI=true` or `CTX_TEST_THROWAWAY_MACHINE=1` says the machine is a throwaway one; CI's step
/// "agent cycle as root, with a real second user" runs it (`.github/workflows/ci.yml`).
#[test]
#[ignore = "makes and removes the user ctx-agent: runs as root only with CI=true or CTX_TEST_THROWAWAY_MACHINE=1"]
fn a_replay_through_the_whole_runner_extracts_its_thread_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    replay_through_the_whole_runner(CycleRig::new("whole-runner-replay-as-root")?)
}

/// [`replayed_without_a_session`] passes a replay that extracted its thread with the key file, and
/// fails a failed run, a run that never reached `ctx extract`, an extract given no key file, a
/// pending read, a marker move and a session, so the root test, which only CI runs, can fail.
#[test]
fn the_whole_runner_replay_check_fails_each_broken_replay() -> Result<()> {
    let extracted = "marker show --json\nthread --json echo:C0EXAMPLE01/reply\n\
                     extract --replay --session ctx-agent-test-1 --first 1 echo:C0EXAMPLE01\n\
                     credential given\n";
    replayed_without_a_session(true, extracted, "", "")?;
    for (what, success, calls, started) in [
        ("a failed run", false, extracted.to_owned(), ""),
        ("no extract", true, "marker show --json\n".to_owned(), ""),
        (
            "an extract with no key file",
            true,
            extracted.replace("credential given\n", ""),
            "",
        ),
        (
            "a pending read",
            true,
            format!("pending --threads --json\n{extracted}"),
            "",
        ),
        (
            "a marker move",
            true,
            format!("{extracted}marker advance 20261127T020000Z-0000\n"),
            "",
        ),
        ("a session", true, extracted.to_owned(), "--mode json\n"),
    ] {
        ensure!(
            replayed_without_a_session(success, &calls, started, "").is_err(),
            "control: the check passes {what}"
        );
    }
    Ok(())
}
