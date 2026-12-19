use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;

use anyhow::{ensure, Context as _, Result};

use crate::filesystem::AgentUser;
use crate::fixtures::{runner_lib, scratch, script_function, write_executable};

const REVIEW_OMP: &str = r#"#!/bin/sh
printf '%s\n' "$@" > "$REVIEW_TEST_ROOT/signals/$CTX_SESSION-args"
for argument in "$@"; do
    case "$argument" in --session-dir) printf '%s\n' "$*" > "$REVIEW_TEST_ROOT/signals/session-dir-used" ;; esac
done
wait_for() {
    attempt=0
    while [ ! -f "$1" ] && [ "$attempt" -lt 500 ]; do attempt=$((attempt+1)); sleep 0.02; done
}
inputs="$REVIEW_TEST_ROOT/data/agent-sessions/$CTX_SESSION.inputs"
if cat "$inputs/review.json" "$inputs/threads.json" "$inputs/index.json" "$inputs/records/0.json" "$inputs/cited/0.json" >/dev/null 2>&1; then
    : > "$REVIEW_TEST_ROOT/signals/$CTX_SESSION-inputs-read"
fi
case "$CTX_SESSION" in
test.r1w9)
    printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"record-review {}"}]}}'
    : > "$REVIEW_TEST_ROOT/signals/worker-ready"
    wait_for "$REVIEW_TEST_ROOT/signals/second-done" ;;
test.r1v1)
    printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"review-verdict {}"}]}}'
    : > "$REVIEW_TEST_ROOT/signals/first-ready"
    wait_for "$REVIEW_TEST_ROOT/signals/second-done" ;;
*)
    wait_for "$REVIEW_TEST_ROOT/signals/first-ready"
    wait_for "$REVIEW_TEST_ROOT/signals/worker-ready"
    if cat "$REVIEW_TEST_ROOT/data/agent-sessions/test.r1v1.events.json" >/dev/null 2>&1; then
        : > "$REVIEW_TEST_ROOT/signals/second-read"
    fi
    if cat "$REVIEW_TEST_ROOT/data/agent-sessions/test.r1w9.events.json" >/dev/null 2>&1; then
        : > "$REVIEW_TEST_ROOT/signals/worker-capture-read"
    fi
    if [ -n "$(find "$REVIEW_TEST_ROOT/data/agent-sessions/test.r1v1" -maxdepth 0 -user 0 ! -perm /022 -print 2>/dev/null)" ]; then
        : > "$REVIEW_TEST_ROOT/signals/review-dir-sealed"
    fi
    : > "$REVIEW_TEST_ROOT/signals/second-done" ;;
esac
"#;

const SESSION_FUNCTIONS: &[&str] = &[
    "start_session",
    "wait_session_process",
    "wait_sessions",
    "terminate_sessions",
    "seal_session",
    "seal_opened_sessions",
    "summarize_events",
    "error_class_def",
];

/// A scratch root the review user can enter, with `bin`, `data/agent-sessions` and a `signals`
/// directory every session can write.
fn session_root(label: &str, omp: &str) -> Result<std::path::PathBuf> {
    let root = scratch(label)?;
    let bin = root.join("bin");
    let sessions = root.join("data/agent-sessions");
    let signals = root.join("signals");
    for dir in [&bin, &sessions, &signals] {
        std::fs::create_dir_all(dir)?;
    }
    for dir in [root.clone(), root.join("data"), sessions] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    }
    std::fs::set_permissions(&signals, std::fs::Permissions::from_mode(0o1777))?;
    write_executable(&bin.join("omp"), omp)?;
    Ok(root)
}

fn functions(names: &[&str]) -> Result<String> {
    Ok(names
        .iter()
        .map(|name| script_function(name))
        .collect::<Result<Vec<_>>>()?
        .join("\n"))
}

fn run_script(root: &Path, script: &str, control: bool) -> Result<std::process::Output> {
    let mut command = std::process::Command::new("sh");
    command
        .args(["-c", script])
        .env(
            "PATH",
            format!("{}:{}", root.join("bin").display(), std::env::var("PATH")?),
        )
        .env("REVIEW_TEST_ROOT", root)
        .env("RUNNER_LIB", runner_lib());
    if control {
        command.env("REVIEW_CAPTURE_CONTROL", "1");
    }
    command.output().context("running the sessions")
}

fn run_two_reviews(label: &str, control: bool) -> Result<()> {
    let root = session_root(label, REVIEW_OMP)?;
    let definitions = functions(
        &[
            SESSION_FUNCTIONS,
            &["write_session_result", "job_ctx", "review_inputs"],
        ]
        .concat(),
    )?;
    let script = format!(
        r#"
set -eu
umask 022
{definitions}
runner_lib="$RUNNER_LIB"
runner_root="$REVIEW_TEST_ROOT"
CTX_MODEL=example/model
AGENT_USER=ctx-agent
agent_group=$(id -g ctx-agent)
CTX_DATA_DIR="$REVIEW_TEST_ROOT/data"
round=1
ctx() {{
    case "$*" in
    *'record show'*) printf '%s\n' '{{"data":{{"cites":["echo:C0EXAMPLE01/1"]}}}}' ;;
    *resolve*) printf '%s\n' '{{"data":{{"text":"source"}}}}' ;;
    *) return 1 ;;
    esac
}}
printf '%s\n' '{{"replay":false,"threads":[{{"thread_key":"A","stored_messages":1}}]}}' >"$CTX_DATA_DIR/agent-sessions/test.r1w1.threads.json"
umask 077
for review in test.r1v1 test.r1v2; do
    printf '%s\n' '{{"worker":"test.r1w1","records":["decisions/x.md"],"threads":["A"]}}' >"$CTX_DATA_DIR/agent-sessions/$review.review.json"
    review_inputs "$CTX_DATA_DIR/agent-sessions/$review"
done
umask 022
start_session "$CTX_DATA_DIR/agent-sessions/test.r1w9" 1 prompt
[ "${{REVIEW_CAPTURE_CONTROL-}}" != 1 ] || chmod 0644 "$CTX_DATA_DIR/agent-sessions/test.r1w9.events.json"
start_session "$CTX_DATA_DIR/agent-sessions/test.r1v1" 1 prompt
[ "${{REVIEW_CAPTURE_CONTROL-}}" != 1 ] || chmod 0644 "$CTX_DATA_DIR/agent-sessions/test.r1v1.events.json"
start_session "$CTX_DATA_DIR/agent-sessions/test.r1v2" 1 prompt
wait_sessions
write_session_result "$CTX_DATA_DIR/agent-sessions/test.r1v1" review 0 '{{"threads":["A"],"worker":"test.r1w1"}}'
[ "${{REVIEW_CAPTURE_CONTROL-}}" != 1 ] || chmod 0644 "$CTX_DATA_DIR/agent-sessions/test.r1v1.result.json"
if setpriv --reuid=ctx-agent --regid="$agent_group" --init-groups cat "$CTX_DATA_DIR/agent-sessions/test.r1v1.result.json" >/dev/null 2>&1; then
    : > "$REVIEW_TEST_ROOT/signals/result-read"
fi
"#
    );
    let output = run_script(&root, &script, control)?;
    ensure!(
        output.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    check_two_reviews(&root.join("signals"), label, control)
}

fn check_two_reviews(signals: &Path, label: &str, control: bool) -> Result<()> {
    let seen = |name: &str| signals.join(name).exists();
    ensure!(
        seen("first-ready") && seen("second-done"),
        "{label}: the review sessions did not overlap"
    );
    ensure!(
        seen("second-read") == control,
        "{label}: second review read the first capture: {}",
        seen("second-read")
    );
    ensure!(
        !seen("session-dir-used"),
        "{label}: a session wrote an omp transcript"
    );
    ensure!(
        !seen("review-dir-sealed"),
        "{label}: a running review's directory looks sealed, so a run starting beside it would move its capture"
    );
    ensure!(
        seen("result-read") == control,
        "{label}: ctx-agent read the first review's result: {}",
        seen("result-read")
    );
    for review in ["test.r1v1", "test.r1v2"] {
        ensure!(
            seen(&format!("{review}-inputs-read")),
            "{label}: {review} could not read its own inputs"
        );
    }
    ensure!(
        seen("worker-ready"),
        "{label}: the worker did not run beside the reviews"
    );
    ensure!(
        seen("worker-capture-read") == control,
        "{label}: a review read a running worker's capture: {}",
        seen("worker-capture-read")
    );
    same_arguments_for_every_session(signals, label)
}

/// Every session kind runs the same omp command: no session keeps an omp transcript, and the tools,
/// policy, model and time limit do not change with the kind.
fn same_arguments_for_every_session(signals: &Path, label: &str) -> Result<()> {
    let review = std::fs::read_to_string(signals.join("test.r1v1-args"))?;
    let worker = std::fs::read_to_string(signals.join("test.r1w9-args"))?;
    ensure!(
        review == worker
            && review.lines().any(|line| line == "--no-session")
            && review.lines().any(|line| line == "--model")
            && review.lines().any(|line| line == "--config"),
        "{label}: review arguments {review:?} differ from the worker's {worker:?}"
    );
    Ok(())
}

/// Two reviews of one wave share ctx-agent, and a review's capture and result hold its verdicts, so
/// both are root's 0600 while its inputs stay readable to it; the 0644 control shows each read is real.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn a_live_review_capture_is_unreadable_by_another_review_session_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    run_two_reviews("review-capture-closed", false)?;
    run_two_reviews("review-capture-open", true)
}

/// A stand-in omp that keeps a transcript in its session directory when given one, as omp does,
/// and stays live until the scan is done.
const OTHER_RUN_OMP: &str = r#"#!/bin/sh
previous=
for argument in "$@"; do
    if [ "$previous" = --session-dir ]; then
        printf '%s\n' '{"type":"message","text":"record-review {\"thread\":\"A\",\"verdict\":\"unchanged\"}"}' > "$argument/session.jsonl"
    fi
    previous="$argument"
done
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":"record-review {}"}]}}'
: > "$REVIEW_TEST_ROOT/signals/$CTX_SESSION-ready"
attempt=0
while [ ! -f "$REVIEW_TEST_ROOT/signals/scan-done" ] && [ "$attempt" -lt 500 ]; do attempt=$((attempt+1)); sleep 0.02; done
"#;

fn scan_beside_another_run(label: &str, worker_keeps_a_transcript: bool) -> Result<String> {
    let root = session_root(label, OTHER_RUN_OMP)?;
    // The scan's roots: ctx-agent's HOME, TMPDIR, and omp's run-time directories.
    for dir in [
        "home",
        "tmp",
        "xdg",
        "xdg/data",
        "xdg/data/omp",
        "xdg/state",
        "xdg/state/omp",
        "xdg/cache",
        "xdg/cache/omp",
    ] {
        std::fs::create_dir(root.join(dir))?;
        std::fs::set_permissions(root.join(dir), std::fs::Permissions::from_mode(0o755))?;
    }
    ensure!(std::process::Command::new("usermod")
        .arg("-d")
        .arg(root.join("home"))
        .arg("ctx-agent")
        .status()?
        .success());
    let mut definitions = functions(
        &[
            SESSION_FUNCTIONS,
            &["review_isolation_check", "as_agent_user"],
        ]
        .concat(),
    )?;
    if worker_keeps_a_transcript {
        // The worker alone gets `--session-dir <its directory>` back; the word split of the
        // unquoted substitution gives omp the flag and the path as two arguments.
        let no_session = "--no-session \\";
        ensure!(
            definitions.contains(no_session),
            "{label}: start_session passes omp no `--no-session` to restore"
        );
        definitions = definitions.replace(
            no_session,
            r#"$(case "${start_dir##*/}" in *w[0-9]*) printf '%s\n' "--session-dir $start_dir" ;; *) printf '%s\n' --no-session ;; esac) \"#,
        );
    }
    let script = format!(
        r#"
set -eu
umask 022
{definitions}
runner_lib="$RUNNER_LIB"
runner_root="$REVIEW_TEST_ROOT"
CTX_MODEL=example/model
AGENT_USER=ctx-agent
agent_group=$(id -g ctx-agent)
CTX_DATA_DIR="$REVIEW_TEST_ROOT/data"
TMPDIR="$REVIEW_TEST_ROOT/tmp"
XDG_DATA_HOME="$REVIEW_TEST_ROOT/xdg/data"
XDG_STATE_HOME="$REVIEW_TEST_ROOT/xdg/state"
XDG_CACHE_HOME="$REVIEW_TEST_ROOT/xdg/cache"
round=1
start_session "$CTX_DATA_DIR/agent-sessions/other.r1w1" 1 prompt
start_session "$CTX_DATA_DIR/agent-sessions/maintain.c1" 1 prompt
attempt=0
while {{ [ ! -f "$REVIEW_TEST_ROOT/signals/other.r1w1-ready" ] || [ ! -f "$REVIEW_TEST_ROOT/signals/maintain.c1-ready" ]; }} && [ "$attempt" -lt 500 ]; do
    attempt=$((attempt+1)); sleep 0.02
done
if review_isolation_check 2>"$REVIEW_TEST_ROOT/scan-errors"; then scan=passed; else scan=failed; fi
: > "$REVIEW_TEST_ROOT/signals/scan-done"
wait_sessions
printf '%s\n' "$scan"
"#
    );
    let output = run_script(&root, &script, false)?;
    ensure!(
        output.status.success(),
        "{label}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    for session in ["other.r1w1", "maintain.c1"] {
        ensure!(
            root.join(format!("signals/{session}-ready")).exists(),
            "{label}: {session} was not live during the scan"
        );
    }
    let errors = std::fs::read_to_string(root.join("scan-errors"))?;
    Ok(format!(
        "{}{errors}",
        String::from_utf8_lossy(&output.stdout)
    ))
}

/// A worker of a run that overran its lease and a maintenance chunk can both be live during a wave.
/// With no omp transcript, neither leaves a readable verdict, so the scan passes and the wave can
/// start. The control restores `--session-dir` for the worker: the scan finds its transcript and
/// stops the round's reviews.
#[test]
#[ignore = "creates ctx-agent; run only as root on a throwaway machine"]
fn live_sessions_of_another_run_leave_no_readable_transcript_as_root() -> Result<()> {
    let _user = AgentUser::make()?;
    let closed = scan_beside_another_run("review-beside-other-run", false)?;
    ensure!(
        closed.lines().any(|line| line == "passed"),
        "the scan failed beside live sessions: {closed}"
    );
    let open = scan_beside_another_run("review-beside-other-run-transcript", true)?;
    ensure!(
        open.lines().any(|line| line == "failed"),
        "the scan missed the worker's transcript: {open}"
    );
    ensure!(
        open.contains("other.r1w1/session.jsonl holds a worker's record-review line"),
        "{open}"
    );
    Ok(())
}
