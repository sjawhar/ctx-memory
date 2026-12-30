//! The thread runner's thread mode against a real server and this build's `ctx extract`: its
//! release, its extraction, the marker it moves from each thread's `extract_end` line, and the
//! cost line a `ctx extract` killed after its model call keeps, run alone and by the runner.

use std::os::unix::process::ExitStatusExt as _;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::{
    answered, citing, crafted_pointers, number, question_thread, typed_lines, World, FIXTURE_COST,
    ROOT_Q, W1,
};

/// The thread runner's setup, which the agent-cycle tests' thread-runner harness shares.
const THREAD_RUNNER: &str = include_str!("../fixtures/thread-runner.sh");

/// `job_ctx` as these tests define it: it writes each call's arguments, one line a call, to the
/// file [`job_ctx_calls`] reads, and runs this build's `ctx`.
const JOB_CTX: &str = r#"job_ctx() { printf '%s\n' "$*" >> "$JOB_CTX_CALLS"; "$CTX_BIN" "$@"; }"#;

/// [`JOB_CTX`], whose `ctx extract` calls each write their process id to `$PID_FILE` first, so a
/// stand-in server can kill the call by that id.
const KILLABLE_JOB_CTX: &str = r#"job_ctx() {
	printf '%s\n' "$*" >> "$JOB_CTX_CALLS"
	case "$1" in
	extract) sh -c 'printf "%s\n" "$$" >"$PID_FILE" && exec "$CTX_BIN" "$@"' sh "$@" ;;
	*) "$CTX_BIN" "$@" ;;
	esac
}"#;

/// Runs `body` after the thread runner's setup, from the runner library that
/// `CTX_TEST_RELEASE_RUNNER_LIB` names or this checkout's, with [`JOB_CTX`] running this build's
/// `ctx` as a client of the world's server and its fake model.
fn run_runner(world: &World, body: &str) -> Result<std::process::Output> {
    run_runner_with(world, &world.origin()?, JOB_CTX, body, &[])
}

/// [`run_runner`] with the server at `origin`, `job_ctx` defined as `job_ctx`, and `environment`
/// added.
fn run_runner_with(
    world: &World,
    origin: &str,
    job_ctx: &str,
    body: &str,
    environment: &[(&str, &std::path::Path)],
) -> Result<std::process::Output> {
    let runner = std::env::var_os("CTX_TEST_RELEASE_RUNNER_LIB").map_or_else(
        || std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("runner/lib"),
        std::path::PathBuf::from,
    );
    Ok(std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{THREAD_RUNNER}\n{job_ctx}\n{body}\n"))
        .env("RUNNER_LIB", runner)
        .env("CTX_BIN", env!("CARGO_BIN_EXE_ctx"))
        .env("JOB_CTX_CALLS", world.root.join("job-ctx-calls"))
        .env("CTX_SERVER", origin)
        .env("CTX_MODEL_BASE_URL", world.model.url())
        .env("CTX_MODEL", super::MODEL)
        .env("CTX_MODELS_FILE", super::models_file())
        .env("CTX_MODEL_KEY_FILE", world.root.join("model-key"))
        .env("TMPDIR", world.root.join("state"))
        .envs(environment.iter().copied())
        .env_remove("CTX_MEMORY")
        .env_remove("CTX_SESSION")
        .env_remove("CTX_SERVER_AUDIENCE")
        .output()?)
}

/// The arguments of each `job_ctx` call the runner made, in order.
fn job_ctx_calls(world: &World) -> Result<Vec<String>> {
    let calls = std::fs::read_to_string(world.root.join("job-ctx-calls"))
        .context("the runner made no job_ctx call")?;
    Ok(calls.lines().map(str::to_owned).collect())
}

/// How many ledger reads (`thread --unit`) the runner made.
fn ledger_reads(world: &World) -> Result<usize> {
    Ok(job_ctx_calls(world)?
        .iter()
        .filter(|call| call.contains("thread --unit"))
        .count())
}

/// Fails when the runner read a thread's ledger entry with `thread --unit`, or made no
/// `ctx extract` call for `key`, which would leave the first check nothing to see.
fn read_no_ledger_entry(world: &World, key: &str) -> Result<()> {
    let calls = job_ctx_calls(world)?;
    assert!(
        calls
            .iter()
            .any(|call| call.starts_with("extract ") && call.ends_with(&format!(" {key}"))),
        "the runner made no ctx extract call for {key}: {calls:?}"
    );
    assert!(
        !calls.iter().any(|call| call.contains("thread --unit")),
        "the runner read a ledger entry: {calls:?}"
    );
    Ok(())
}

/// The window the server's marker names, if any.
fn marker_window(world: &World) -> Result<Option<String>> {
    let shown = crate::support::ctx_local(&world.tree(), &["--json", "marker", "show"])?;
    let shown: Value = serde_json::from_str(&shown.stdout)?;
    Ok(shown
        .pointer("/data/marker/window")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// The runner's thread-mode release reaches a real server. It writes only the thread ledger,
/// not the windows-mode disposition ledger or thread state.
#[test]
fn the_runner_releases_a_thread_through_the_server() -> Result<()> {
    let mut world = World::new("runner-thread-release")?;
    question_thread(&world)?;
    let delta = crate::support::ctx_local(&world.tree(), &["delta", "--window", W1, "--write"])?;
    assert_eq!(delta.exit_code, 0, "{delta:?}");
    world.start()?;
    let output = run_runner(&world, &format!("release_thread '{ROOT_Q}' nothing-new"))?;
    assert!(output.status.success(), "{output:?}");
    let entry = world
        .entry(ROOT_Q)?
        .context("the server wrote a thread entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("released")));
    assert_eq!(entry.get("reason"), Some(&json!("nothing-new")));
    assert_eq!(entry.get("covered_through"), Some(&json!(W1)));
    assert!(!world.data().join("dispositions").exists());
    assert!(!world
        .data()
        .join("agent-sessions/thread-state.json")
        .exists());
    assert_eq!(world.model.calls()?, 0);
    Ok(())
}

/// The runner's thread mode end to end: `run_threads` reads the server's pending thread view,
/// runs the real `ctx extract` with the fake model, and moves the server's marker past the window
/// the entry the server wrote covers, taken from the thread's `extract_end` line, with no ledger
/// read of its own. The refusal line is not printed for a call the model answered.
#[test]
fn the_runner_extracts_a_thread_and_moves_the_marker_through_the_server() -> Result<()> {
    let mut world = World::new("runner-thread-extract")?;
    question_thread(&world)?;
    let delta = crate::support::ctx_local(&world.tree(), &["delta", "--window", W1, "--write"])?;
    assert_eq!(delta.exit_code, 0, "{delta:?}");
    world.start()?;
    world.model.answer(&answered())?;
    let output = run_runner(&world, "read_thread_pending\nrun_threads")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(world.model.calls()?, 1);
    let entry = world
        .entry(ROOT_Q)?
        .context("the server wrote a thread entry")?;
    assert_eq!(entry.get("outcome"), Some(&json!("written")), "{entry}");
    assert_eq!(entry.get("covered_through"), Some(&json!(W1)), "{entry}");
    assert!(
        stdout.contains("\"session\":\"runner-test.t1\""),
        "{stdout}"
    );
    assert!(!stdout.contains("stopped by a model refusal"), "{stdout}");
    assert_eq!(marker_window(&world)?.as_deref(), Some(W1));
    read_no_ledger_entry(&world, ROOT_Q)
}

/// A thread whose entry already names its present thread and extractor versions costs the runner
/// no model request: the runner's own `ctx extract` call skips it, and the marker still moves past
/// the window the entry covers, taken from the skip's `extract_end` line with no ledger read. The
/// entry is written first by `ctx extract` called as the runner calls it, so a runner call that
/// changes the extractor version (another `--max-tokens`, say) asks the model again.
#[test]
fn the_runner_asks_no_model_for_a_thread_already_extracted_and_moves_the_marker() -> Result<()> {
    let mut world = World::new("runner-thread-skip")?;
    question_thread(&world)?;
    let delta = crate::support::ctx_local(&world.tree(), &["delta", "--window", W1, "--write"])?;
    assert_eq!(delta.exit_code, 0, "{delta:?}");
    world.start()?;
    world.model.answer(&answered())?;
    let first = world.extract(&["--session", "test-run", ROOT_Q])?;
    assert_eq!(first.exit_code, 0, "{first:?}");
    assert_eq!(world.model.calls()?, 1);
    assert_eq!(marker_window(&world)?, None);
    let output = run_runner(&world, "read_thread_pending\nrun_threads")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{stdout}");
    assert!(
        stdout.contains(&format!("ctx extract: {ROOT_Q} skipped: unchanged")),
        "{stdout}"
    );
    assert_eq!(marker_window(&world)?.as_deref(), Some(W1));
    read_no_ledger_entry(&world, ROOT_Q)
}

/// A thread killed after its model call returns and before its change is answered keeps that
/// call's `message_end` line, with the call's cost, on standard output, and prints no
/// `extract_end` line: a stand-in for the server passes every request on to it and kills
/// `ctx extract` with `SIGKILL` when its change arrives, so no change is answered and no entry is
/// written. Control: a build that holds the `message_end` line until the change is answered loses
/// the line.
#[test]
fn a_thread_killed_after_its_call_keeps_the_calls_cost_line() -> Result<()> {
    let mut world = World::new("extract-killed")?;
    question_thread(&world)?;
    world.start()?;
    world.model.answer(&answered())?;
    let pid_file = world.root.join("extract.pid");
    let proxy = world.killing_proxy(&pid_file)?;
    let output = world.extract_killable(&proxy, &["--session", "test-run", ROOT_Q], &pid_file)?;
    assert_eq!(output.status.signal(), Some(9), "{output:?}");
    assert_eq!(world.model.calls()?, 1, "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines = typed_lines(&stdout, "message_end");
    let [line] = lines.as_slice() else {
        anyhow::bail!("one message_end line, not {lines:?}: {output:?}");
    };
    assert_eq!(line.get("thread"), Some(&json!(ROOT_Q)), "{line}");
    assert_eq!(
        line.pointer("/message/stopReason"),
        Some(&json!("toolUse")),
        "{line}"
    );
    let cost = number(line.get("cost")).context("the line has a cost")?;
    assert!((cost - FIXTURE_COST).abs() < 1e-9, "{line}");
    assert!(typed_lines(&stdout, "extract_end").is_empty(), "{output:?}");
    assert_eq!(world.entry(ROOT_Q)?, None);
    Ok(())
}

/// A thread whose `ctx extract` is killed after its model call returns and before its change is
/// answered keeps that call's `message_end` cost line in the job log and prints no `extract_end`
/// line. The runner reads the thread once more, alone, and that call is killed the same way, so
/// its window waits on one ledger read for each reading, which find no entry: the marker stays. A
/// stand-in for the server passes every request on to it and kills the call with `SIGKILL` when
/// its change arrives. Control: a build that holds the `message_end` line until the change is
/// answered leaves no cost line and fails.
#[test]
fn a_thread_killed_after_its_call_keeps_its_cost_line_and_its_window_waits() -> Result<()> {
    let mut world = World::new("runner-thread-killed")?;
    question_thread(&world)?;
    let delta = crate::support::ctx_local(&world.tree(), &["delta", "--window", W1, "--write"])?;
    assert_eq!(delta.exit_code, 0, "{delta:?}");
    world.start()?;
    world.model.answer(&answered())?;
    let pid_file = world.root.join("extract.pid");
    let proxy = world.killing_proxy(&pid_file)?;
    let output = run_runner_with(
        &world,
        &proxy,
        KILLABLE_JOB_CTX,
        "read_thread_pending\nrun_threads",
        &[("PID_FILE", &pid_file)],
    )?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(world.model.calls()?, 2, "{output:?}");
    let lines = typed_lines(&stdout, "message_end");
    assert_eq!(lines.len(), 2, "{output:?}");
    for line in &lines {
        assert_eq!(line.get("thread"), Some(&json!(ROOT_Q)), "{line}");
        let cost = number(line.get("cost")).context("the line has a cost")?;
        assert!((cost - FIXTURE_COST).abs() < 1e-9, "{line}");
    }
    assert!(typed_lines(&stdout, "extract_end").is_empty(), "{output:?}");
    assert_eq!(world.entry(ROOT_Q)?, None);
    assert_eq!(marker_window(&world)?, None, "{output:?}");
    assert_eq!(ledger_reads(&world)?, 2, "{:?}", job_ctx_calls(&world)?);
    Ok(())
}

/// A held thread whose refused pointer the model crafted ([`crafted_pointers`]) moves no marker:
/// each of its two readings a run ends on an `extract_end` line that carries null, the runner
/// takes no coverage from any text line or from a JSON object quoted in one, reads the thread's
/// ledger entry once a reading, finds none, and the thread's window waits. Control: a runner that takes coverage from the thread's text lines
/// moves the marker past the window.
#[test]
fn a_pointer_the_model_crafted_moves_no_marker() -> Result<()> {
    let mut world = World::new("runner-thread-crafted")?;
    question_thread(&world)?;
    let delta = crate::support::ctx_local(&world.tree(), &["delta", "--window", W1, "--write"])?;
    assert_eq!(delta.exit_code, 0, "{delta:?}");
    world.start()?;
    for (run, crafted) in crafted_pointers().iter().enumerate() {
        world.model.answer(&citing(crafted))?;
        world.model.answer(&citing(crafted))?;
        let output = run_runner(&world, "read_thread_pending\nrun_threads")?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(world.model.calls()?, 4 * (run + 1), "{output:?}");
        assert!(
            stdout.contains(&format!("ctx extract: {ROOT_Q} held: ")),
            "{output:?}"
        );
        let ends = typed_lines(&stdout, "extract_end");
        let held = json!({"type": "extract_end", "thread": ROOT_Q, "covered_through": Value::Null});
        assert_eq!(ends, [held.clone(), held], "{output:?}");
        assert_eq!(world.entry(ROOT_Q)?, None);
        assert_eq!(marker_window(&world)?, None, "{output:?}");
        assert_eq!(
            ledger_reads(&world)?,
            2 * (run + 1),
            "{:?}",
            job_ctx_calls(&world)?
        );
    }
    Ok(())
}
