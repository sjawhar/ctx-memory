//! A termination signal stops a session that is starting as the signal comes. The runner's trap
//! (`terminate_sessions`) marks each session in `running_sessions` terminated and passes it the
//! signal, and each session's subshell passes the signal on to omp. A session that
//! `start_session` has started in the background but not yet put in `running_sessions`, or whose
//! subshell has not yet started omp or noted omp's process, must still stop: else the runner waits
//! for it until its time limit, or, before the first session's trap is in place, dies and leaves
//! it running. One termination sends each process one signal.
//!
//! Each test runs the runner's own session functions in windows mode, as `run-cycle.sh` runs
//! them: `run_session`, `judge_session`, then `seal_opened_sessions`. omp is a stand-in that runs
//! until a termination signal stops it or its own time limit, which stands in for `--max-time`,
//! passes. The signal comes at a fixed point, from a hook put into the runner's functions at that
//! point, never from a timer.

use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

use anyhow::{ensure, Context as _, Result};
use serde_json::Value;

use crate::filesystem::CycleRig;
use crate::fixtures::{
    remove_scratch, runner_lib_setting, scratch, script_function, write_executable, SETPRIV,
};
use crate::outcome::{answer, wrote};

/// The stand-in omp. The session named `finished` gives its final answer at once. Any other notes
/// `<dir>.omp-started`, then runs until a termination signal, which it notes in
/// `<dir>.omp-terminated` and exits 143 on, or until its time limit passes, about 20 seconds,
/// where it notes `<dir>.omp-time-limit` and ends as omp ends a session its `--max-time` stopped
/// while the model answered.
const OMP: &str = r#"#!/bin/sh
dir="$TEST_ROOT/data/agent-sessions/$CTX_SESSION"
if [ "$CTX_SESSION" = finished ]; then
	printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":"done"}]}}'
	exit 0
fi
trap ': >"$dir.omp-terminated"; exit 143' TERM
: >"$dir.omp-started"
i=0
while [ "$i" -lt 1000 ]; do sleep 0.02; i=$((i + 1)); done
: >"$dir.omp-time-limit"
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"aborted","errorMessage":"Deadline exceeded","content":[]}}'
exit 1
"#;

/// The variables that turn the hooks of [`HOOKS`] on, each naming the session it acts for, except
/// `SECOND_TERM`, which acts once for any session.
const HOOK_VARIABLES: &[&str] = &[
    "TERM_RUNNER_BEFORE_START",
    "UNMARKABLE_BEFORE_START",
    "DANGLING_MARK_BEFORE_START",
    "TERM_RUNNER_AFTER_START",
    "TERM_RUNNER_AFTER_REGISTER",
    "UNMARKABLE_AFTER_OMP",
    "MARK_BEFORE_OMP",
    "TERM_BEFORE_OMP",
    "TERM_AFTER_OMP",
    "TERM_AFTER_OMP_EXIT",
    "SECOND_TERM",
];

/// The hooks the tests' runner defines, and its `chown` and `kill`.
/// - `wait_for` waits until one of the files it names exists, and `wait_for_omp_started` until
///   the session's omp has started or its process has ended. Either gives up after 30 seconds
///   with a line that says so and ends the shell that runs it, so the test fails.
/// - `chown`, which `start_session` calls before it starts the session: a termination signal to
///   the runner, `$TERM_RUNNER_BEFORE_START`; or a directory where the session's mark goes, so
///   the mark cannot be written and the directory reads as the mark, then that signal,
///   `$UNMARKABLE_BEFORE_START`; or a dangling link there, so the mark cannot be written and
///   nothing reads as a mark, as a full disk would leave it, then that signal,
///   `$DANGLING_MARK_BEFORE_START`. `after_session_start` then holds the runner until omp has
///   started or the session's process has ended, so the runner's next step comes after it; for
///   `$TERM_RUNNER_BEFORE_START`, until omp has started or the subshell has noted that omp exited
///   (`after_omp_exit` writes `<dir>.exit-noted`), and `after_omp_exit` then holds the subshell
///   until `start_session` has returned, so the runner's stop after the listing comes before the
///   session's end is written and does not pass over it as ended.
/// - `after_session_start`, right after `start_session` has started the session in the
///   background: a termination signal to the runner, `$TERM_RUNNER_AFTER_START`.
/// - `after_session_registered`, right after `start_session` has put the session in
///   `running_sessions`: once the subshell has noted omp's process (`session_noted`), a
///   termination signal to the runner, `$TERM_RUNNER_AFTER_REGISTER`; or, once omp has started,
///   a directory where the session's mark goes, then that signal, `$UNMARKABLE_AFTER_OMP`. For
///   both, `after_omp_exit` holds the subshell until `start_session` has returned
///   (`session_start_returned`), so the runner's stop after the listing comes before omp's end
///   is noted.
/// - `before_omp_start`, in the session's subshell right before it starts omp: the mark
///   `terminate_sessions` leaves on a session it stops, with no signal after it,
///   `$MARK_BEFORE_OMP`. A child the shell has just forked runs the shell's trap until it resets
///   its traps, and a signal that comes then is lost; the mark is how such a stop still reaches
///   the session. Or a termination signal to the subshell with no mark, as when the runner could
///   not write the mark, `$TERM_BEFORE_OMP`.
/// - `after_omp_start`, in the subshell right after it has started omp's process, before it
///   notes that process: once omp runs, the stop `terminate_sessions` makes, the mark and then a
///   termination signal to the subshell, `$TERM_AFTER_OMP`.
/// - `before_pass_on`, in the subshell once it has noted omp's process and before it passes on
///   a signal it kept: for `$TERM_BEFORE_OMP`, holds the subshell until omp has started or omp's
///   process has exited (`ps` reads it as a zombie or finds it gone), so the signal passed on
///   never lands in the moment a just-forked process loses it. With no `ps` on `PATH` it says so
///   and ends the subshell, so that test fails rather than catch its fault only some of the time;
///   other tests do not need `ps`.
/// - `session_noted`, in the subshell once it has noted omp's process: writes `<dir>.noted`.
/// - `after_omp_exit`, in the subshell once it has noted that omp exited: a termination signal
///   to the subshell, `$TERM_AFTER_OMP_EXIT`.
/// - `session_start_returned`, as `start_session` returns: writes `<dir>.returned`.
/// - `during_termination`, in `terminate_sessions` right before it marks a session: a second
///   termination signal to the runner, once, `$SECOND_TERM`.
/// - `kill`, which notes each process a termination signal is sent to in `term-sends` under the
///   run's root. The hooks' own signals use `command kill` and are not noted.
const HOOKS: &str = r#"wait_for() {
	waited=0
	while :; do
		for wanted in "$@"; do [ ! -e "$wanted" ] || return 0; done
		[ "$waited" -lt 3000 ] || { echo "test hook: none of $* appeared within 30 s" >&2; exit 1; }
		sleep 0.01
		waited=$((waited + 1))
	done
}
wait_for_omp_started() {
	wait_for "$1.omp-started" "$1.ended"
}
chown() {
	case "${2##*/}" in
	"${TERM_RUNNER_BEFORE_START-}") command kill -TERM $$ ;;
	"${UNMARKABLE_BEFORE_START-}") mkdir "$2.terminated"; command kill -TERM $$ ;;
	"${DANGLING_MARK_BEFORE_START-}") ln -s "$TEST_ROOT/nowhere/mark" "$2.terminated"; command kill -TERM $$ ;;
	esac
}
after_session_start() {
	[ "${1##*/}" != "${TERM_RUNNER_AFTER_START-}" ] || command kill -TERM $$
	case "${1##*/}" in
	"${TERM_RUNNER_BEFORE_START-}") wait_for "$1.omp-started" "$1.exit-noted" ;;
	"${UNMARKABLE_BEFORE_START-}" | "${DANGLING_MARK_BEFORE_START-}") wait_for_omp_started "$1" ;;
	esac
}
after_session_registered() {
	case "${1##*/}" in
	"${TERM_RUNNER_AFTER_REGISTER-}") wait_for "$1.noted"; command kill -TERM $$ ;;
	"${UNMARKABLE_AFTER_OMP-}") wait_for_omp_started "$1"; mkdir "$1.terminated"; command kill -TERM $$ ;;
	esac
}
before_omp_start() {
	[ "${1##*/}" != "${MARK_BEFORE_OMP-}" ] || : >"$1.terminated"
	[ "${1##*/}" != "${TERM_BEFORE_OMP-}" ] || sh -c 'kill -TERM "$PPID"'
}
after_omp_start() {
	[ "${1##*/}" = "${TERM_AFTER_OMP-}" ] || return 0
	wait_for_omp_started "$1"
	: >"$1.terminated"
	sh -c 'kill -TERM "$PPID"'
}
before_pass_on() {
	[ "${1##*/}" = "${TERM_BEFORE_OMP-}" ] || return 0
	command -v ps >/dev/null || { echo "test hook: no ps" >&2; exit 1; }
	waited=0
	until [ -e "$1.omp-started" ]; do
		state=$(ps -o stat= -p "$2" 2>/dev/null | tr -d ' ')
		case "$state" in Z* | "") return 0 ;; esac
		[ "$waited" -lt 3000 ] || { echo "test hook: omp neither started nor exited within 30 s" >&2; exit 1; }
		sleep 0.01
		waited=$((waited + 1))
	done
}
session_noted() {
	: >"$1.noted"
}
after_omp_exit() {
	case "${1##*/}" in
	"${TERM_RUNNER_BEFORE_START-}") : >"$1.exit-noted"; wait_for "$1.returned" ;;
	"${TERM_RUNNER_AFTER_REGISTER-}" | "${UNMARKABLE_AFTER_OMP-}") wait_for "$1.returned" ;;
	esac
	[ "${1##*/}" != "${TERM_AFTER_OMP_EXIT-}" ] || sh -c 'kill -TERM "$PPID"'
}
session_start_returned() {
	: >"$1.returned"
}
during_termination() {
	{ [ -n "${SECOND_TERM-}" ] && mkdir "$TEST_ROOT/second-term" 2>/dev/null; } || return 0
	command kill -TERM $$
}
kill() {
	[ "$1" != -TERM ] || printf '%s\n' "$2" >>"$TEST_ROOT/term-sends"
	command kill "$@"
}"#;

/// `function` with line `anchor` replaced by `replacement`, where `anchor` is one whole line of
/// it, exactly once.
fn hooked(function: &str, anchor: &str, replacement: &str) -> Result<String> {
    ensure!(
        function.lines().filter(|line| *line == anchor).count() == 1,
        "the runner no longer has the line {anchor:?} once, where a hook goes: {function}"
    );
    Ok(function
        .lines()
        .map(|line| if line == anchor { replacement } else { line })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// The runner's session functions, with the hooks of [`HOOKS`] called in `start_session` and
/// `terminate_sessions`. Every anchor is a line main has too, so the tests run against main.
fn hooked_session_functions() -> Result<String> {
    let mut start = script_function("start_session")?;
    for (anchor, replacement) in [
        (
            "\tsession_pid=$!",
            "\tsession_pid=$!\n\tafter_session_start \"$start_dir\"",
        ),
        (
            "$session_pid $start_dir\"",
            "$session_pid $start_dir\"\n\tafter_session_registered \"$start_dir\"",
        ),
        (
            "\t\texport CTX_SESSION_ENDS_AT CTX_SESSION_STOP_AT_MINUTES",
            "\t\texport CTX_SESSION_ENDS_AT CTX_SESSION_STOP_AT_MINUTES\n\t\tbefore_omp_start \"$start_dir\"",
        ),
        (
            "\t\tsession_child=$!",
            "\t\tafter_omp_start \"$start_dir\"\n\t\tsession_child=$!\n\t\tbefore_pass_on \"$start_dir\" \"$session_child\"",
        ),
        (
            "\t\tchild_status=0",
            "\t\tsession_noted \"$start_dir\"\n\t\tchild_status=0",
        ),
        (
            "\t\tdate +%s >\"$start_dir.ended\"",
            "\t\tafter_omp_exit \"$start_dir\"\n\t\tdate +%s >\"$start_dir.ended\"",
        ),
        ("}", "\tsession_start_returned \"$start_dir\"\n}"),
    ] {
        start = hooked(&start, anchor, replacement)?;
    }
    let terminate = hooked(
        &script_function("terminate_sessions")?,
        "\t\t[ ! -e \"$terminating_dir.ended\" ] || continue",
        "\t\t[ ! -e \"$terminating_dir.ended\" ] || continue\n\t\tduring_termination",
    )?;
    let mut definitions = vec![start, terminate];
    for name in [
        "wait_session_process",
        "wait_sessions",
        "seal_session",
        "seal_opened_sessions",
        "error_class_def",
        "summarize_events",
        "run_session",
        "last_model_message",
        "judge_session",
    ] {
        definitions.push(script_function(name)?);
    }
    Ok(definitions.join("\n"))
}

/// What a run of [`run_sessions`] left.
struct Ran {
    root: PathBuf,
    out: Output,
}

impl Ran {
    /// The path beside session `name`'s directory that ends in `suffix`.
    fn beside(&self, name: &str, suffix: &str) -> PathBuf {
        self.root
            .join(format!("data/agent-sessions/{name}{suffix}"))
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.out.stderr).into_owned()
    }

    /// The process ID of each termination signal the runner's functions sent, one a line, in
    /// the order they were sent.
    fn term_sends(&self) -> String {
        std::fs::read_to_string(self.root.join("term-sends")).unwrap_or_default()
    }

    /// Checks that no process was sent a termination signal twice, and that no termination
    /// marked a directory other than a session's: the runner runs in `ws` under the root.
    fn check_signals(&self) -> Result<()> {
        let sends = self.term_sends();
        let mut pids: Vec<&str> = sends.lines().collect();
        pids.sort_unstable();
        let total = pids.len();
        pids.dedup();
        ensure!(
            pids.len() == total,
            "a process was sent a termination signal more than once ({sends:?}): {}",
            self.stderr()
        );
        ensure!(
            !self.root.join("ws/.terminated").exists(),
            "a termination marked the runner's working directory: {}",
            self.stderr()
        );
        Ok(())
    }
}

/// A run of sessions `sessions` (space-separated, in order) under a fresh scratch root, with
/// each of `hooks` (a hook variable and the session it names) set.
fn run_sessions(sessions: &str, hooks: &[(&str, &str)]) -> Result<Ran> {
    let root = scratch("termination")?;
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("ws"))?;
    write_executable(&bin.join("setpriv"), SETPRIV)?;
    write_executable(&bin.join("omp"), OMP)?;
    let script = format!(
        r#"set -eu
{lib}
{definitions}
{HOOKS}
AGENT_USER=ctx-agent
agent_group=0
runner_root="$TEST_ROOT"
CTX_MODEL=example/model
running_sessions=
running_summaries=
opened_sessions=
terminating_sessions=
run_terminated=
sessions="$TEST_ROOT/data/agent-sessions"
status=0
for name in $SESSIONS; do
	run_session "$sessions/$name" 1 'Run the probe.' >>"$TEST_ROOT/job.log" || status=$?
	judge_session "$sessions/$name" "" >"$sessions/$name.verdict"
done
seal_opened_sessions || status=1
trap - EXIT
exit "$status"
"#,
        lib = runner_lib_setting(),
        definitions = hooked_session_functions()?,
    );
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg(script)
        .current_dir(root.join("ws"))
        .env("TEST_ROOT", &root)
        .env("SESSIONS", sessions)
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .env_remove("CTX_SESSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    for variable in HOOK_VARIABLES {
        command.env_remove(variable);
    }
    for (variable, session) in hooks {
        command.env(variable, session);
    }
    let child = command.spawn().context("starting the runner's sessions")?;
    let out = crate::progress::wait_for_child(child, &root)?;
    Ok(Ran { root, out })
}

/// Runs sessions `sessions` with `hooks` set, and checks that the signal stopped session
/// `signalled`, the last of them: the runner exited with a status of its own after the step that
/// follows the session (its verdict), omp did not run until its time limit, the session is marked
/// and judged terminated, its transcript is sealed, and [`Ran::check_signals`] holds. Then runs
/// `more` on the run and removes its root.
fn check_stopped(
    sessions: &str,
    hooks: &[(&str, &str)],
    more: impl FnOnce(&Ran) -> Result<()>,
) -> Result<()> {
    let ran = run_sessions(sessions, hooks)?;
    let stderr = ran.stderr();
    let beside = |suffix: &str| ran.beside("signalled", suffix);
    ensure!(
        ran.out.status.code().is_some(),
        "the runner died on the signal ({}) and left its session: {stderr}",
        ran.out.status
    );
    ensure!(
        !beside(".omp-time-limit").exists(),
        "omp ran until its time limit; the signal did not stop the session: {stderr}"
    );
    ensure!(
        beside(".verdict").exists(),
        "the runner ended ({}) before the step after the session: {stderr}",
        ran.out.status
    );
    ensure!(
        beside(".terminated").exists(),
        "the session was not marked terminated: {stderr}"
    );
    let verdict: Value = serde_json::from_str(
        &std::fs::read_to_string(beside(".verdict")).context("reading the verdict")?,
    )?;
    ensure!(
        verdict.get("stop").and_then(Value::as_str) == Some("terminated"),
        "the session was judged {verdict}, not terminated: {stderr}"
    );
    ensure!(
        beside("/events.jsonl").exists(),
        "the session's transcript was not sealed: {stderr}"
    );
    ran.check_signals()?;
    more(&ran)?;
    remove_scratch(&ran.root)
}

/// Checks that omp did not start in session `signalled` of `ran`.
fn check_no_omp(ran: &Ran) -> Result<()> {
    ensure!(
        !ran.beside("signalled", ".omp-started").exists(),
        "omp started in a session that was stopped before it started: {}",
        ran.stderr()
    );
    Ok(())
}

/// A termination signal that reaches the runner after `start_session` has started the first
/// session in the background, and before the session is in `running_sessions`, stops that
/// session. On main the runner has no trap yet there: it dies and leaves the session running
/// until its time limit.
#[test]
fn a_termination_as_the_first_session_starts_stops_it() -> Result<()> {
    check_stopped(
        "signalled",
        &[("TERM_RUNNER_AFTER_START", "signalled")],
        |_| Ok(()),
    )
}

/// A termination signal that reaches the runner after `start_session` has started a later session
/// in the background, and before the session is in `running_sessions`, stops that session. On
/// main the trap the first session put in place passes over it, and the runner waits for it until
/// its time limit.
#[test]
fn a_termination_as_a_later_session_starts_stops_it() -> Result<()> {
    check_stopped(
        "finished signalled",
        &[("TERM_RUNNER_AFTER_START", "signalled")],
        |_| Ok(()),
    )
}

/// A termination signal that reaches the runner while `start_session` prepares a later session,
/// after its caller checked that no signal had come, stops that session before omp starts: the
/// session is marked before it starts and is sent no signal. On main the session starts after the
/// signal and runs until its time limit; with the session left unmarked before it starts, the
/// runner's stop after the listing sends it a signal.
#[test]
fn a_termination_before_a_session_starts_starts_no_omp() -> Result<()> {
    check_stopped(
        "finished signalled",
        &[("TERM_RUNNER_BEFORE_START", "signalled")],
        |ran| {
            let sends = ran.term_sends();
            ensure!(
                sends.is_empty(),
                "a session started after the signal was sent a signal ({sends:?}): {}",
                ran.stderr()
            );
            check_no_omp(ran)
        },
    )
}

/// As [`a_termination_before_a_session_starts_starts_no_omp`], with a directory where the
/// session's mark goes, so the mark written before the session starts fails: the runner says so
/// and goes on to the step after the session, and the session starts no omp. The hook's directory
/// is what reads as the mark, to omp's process and to the verdict, so the session is judged
/// terminated here; the next test leaves nothing at the path. Writing that mark with `:` ends the
/// runner when it fails, before the step after the session.
#[test]
fn a_session_unmarkable_before_it_starts_is_still_stopped() -> Result<()> {
    check_stopped(
        "finished signalled",
        &[("UNMARKABLE_BEFORE_START", "signalled")],
        |ran| {
            ensure!(
                ran.stderr().contains("terminated before it started"),
                "the runner did not say it could not mark the session before it started: {}",
                ran.stderr()
            );
            check_no_omp(ran)
        },
    )
}

/// As [`a_session_unmarkable_before_it_starts_is_still_stopped`], with a dangling link where the
/// mark goes, so the mark cannot be written and nothing at the path reads as a mark, as a full
/// disk would leave it: omp's process still starts no omp, since the run had been told to stop
/// when the session started. The runner says it could not mark the session, and judges it by
/// its status, as for any session it could not mark.
#[test]
fn a_session_started_after_the_signal_starts_no_omp_with_no_mark() -> Result<()> {
    let ran = run_sessions(
        "finished signalled",
        &[("DANGLING_MARK_BEFORE_START", "signalled")],
    )?;
    let stderr = ran.stderr();
    ensure!(
        ran.out.status.code().is_some() && ran.beside("signalled", ".verdict").exists(),
        "the runner did not end on its own after the session ({}): {stderr}",
        ran.out.status
    );
    ensure!(
        stderr.contains("terminated before it started"),
        "the runner did not say it could not mark the session before it started: {stderr}"
    );
    ensure!(
        !ran.beside("signalled", ".omp-time-limit").exists(),
        "omp ran until its time limit; the signal did not stop the session: {stderr}"
    );
    check_no_omp(&ran)?;
    ran.check_signals()?;
    remove_scratch(&ran.root)
}

/// A termination signal that reaches the runner once the session is in `running_sessions` and
/// its subshell has noted omp's process reaches the session through the trap alone, and each
/// process is sent the signal once. This checks the one-signal rule, not a fault of main: it
/// passes there.
#[test]
fn a_termination_once_a_session_is_listed_signals_it_once() -> Result<()> {
    check_stopped(
        "signalled",
        &[("TERM_RUNNER_AFTER_REGISTER", "signalled")],
        |_| Ok(()),
    )
}

/// A second termination signal that comes while the trap stops the sessions changes nothing:
/// each process is sent one signal, and only sessions are marked. On main the trap runs again
/// inside itself over the same variables, and the first run then marks the runner's working
/// directory.
#[test]
fn a_second_termination_during_the_trap_changes_nothing() -> Result<()> {
    check_stopped(
        "signalled",
        &[
            ("TERM_RUNNER_AFTER_REGISTER", "signalled"),
            ("SECOND_TERM", "1"),
        ],
        |ran| {
            ensure!(
                ran.root.join("second-term").exists(),
                "the second signal was not sent: {}",
                ran.stderr()
            );
            Ok(())
        },
    )
}

/// A session whose mark cannot be written is still sent the signal, and the runner goes on to
/// wait for it and seal it, saying it could not mark it. The hook makes the mark's path a
/// directory, so the mark the test sees is the hook's, and the test rests on omp not running to
/// its time limit and on the runner's line. On main the trap's failed write ends the runner, and
/// the exit's own pass over the sessions fails on the same write, so the session runs until its
/// time limit; with the trap's guard but without the write that cannot end the runner, the exit's
/// pass returns at the guard instead.
#[test]
fn a_session_whose_mark_cannot_be_written_is_still_stopped() -> Result<()> {
    check_stopped(
        "signalled",
        &[("UNMARKABLE_AFTER_OMP", "signalled")],
        |ran| {
            ensure!(
                ran.stderr().contains("could not mark"),
                "the runner did not say it could not mark the session: {}",
                ran.stderr()
            );
            Ok(())
        },
    )
}

/// A session marked terminated before its subshell started omp, whose signal was lost, starts no
/// omp. The hook writes the mark, so the test rests on omp not starting. On main the subshell
/// starts omp, which runs until its time limit.
#[test]
fn a_session_marked_terminated_before_omp_starts_starts_no_omp() -> Result<()> {
    check_stopped(
        "signalled",
        &[("MARK_BEFORE_OMP", "signalled")],
        check_no_omp,
    )
}

/// A termination signal that reaches a session's subshell before it starts omp, with no mark,
/// as when the runner could not write the mark, starts no omp: the copy of the kept signal omp's
/// process gets at the fork stops it before it execs. The hook holds the subshell, before it
/// passes the kept signal on, until omp has started or its process has exited; without the check,
/// omp starts every time.
#[test]
fn a_signal_before_omp_starts_with_no_mark_starts_no_omp() -> Result<()> {
    let ran = run_sessions("signalled", &[("TERM_BEFORE_OMP", "signalled")])?;
    let stderr = ran.stderr();
    ensure!(
        ran.out.status.code().is_some() && ran.beside("signalled", ".verdict").exists(),
        "the runner did not end on its own after the session ({}): {stderr}",
        ran.out.status
    );
    ensure!(
        !ran.beside("signalled", ".omp-time-limit").exists(),
        "omp ran until its time limit; the signal did not stop the session: {stderr}"
    );
    ensure!(
        std::fs::read_to_string(ran.beside("signalled", ".status"))?.trim() == "143",
        "the session did not end on the signal: {stderr}"
    );
    check_no_omp(&ran)?;
    ran.check_signals()?;
    remove_scratch(&ran.root)
}

/// A termination signal that reaches a session's subshell after it has started omp's process,
/// and before it has noted that process, reaches omp. The hook writes the mark and sends the
/// signal, so the test rests on omp getting it. On main the subshell's trap has no process to pass
/// it to and drops it, and omp runs until its time limit: this is the dropped signal on main,
/// every time.
#[test]
fn a_termination_before_the_subshell_notes_omp_stops_omp() -> Result<()> {
    check_stopped("signalled", &[("TERM_AFTER_OMP", "signalled")], |ran| {
        ensure!(
            ran.beside("signalled", ".omp-terminated").exists(),
            "omp did not get the termination signal: {}",
            ran.stderr()
        );
        Ok(())
    })
}

/// A termination signal that reaches a session's subshell once it has noted that omp exited is
/// sent to no process: omp's process ID may belong to another process by then. The hook sits
/// after that point, so the moment between omp's exit and the subshell noting it, which shell
/// cannot close, is not tested. The session keeps the end it had. On main the subshell sends the
/// signal to omp's old process ID.
#[test]
fn a_termination_after_omp_exits_signals_no_process() -> Result<()> {
    let ran = run_sessions("finished", &[("TERM_AFTER_OMP_EXIT", "finished")])?;
    let stderr = ran.stderr();
    ensure!(
        ran.out.status.success(),
        "the run failed ({}): {stderr}",
        ran.out.status
    );
    let sends = ran.term_sends();
    ensure!(
        sends.is_empty(),
        "a termination signal was sent after omp exited ({sends:?}): {stderr}"
    );
    let verdict = std::fs::read_to_string(ran.beside("finished", ".verdict"))?;
    ensure!(
        verdict.contains("\"stop\":\"finished\""),
        "the session was judged {verdict}, not finished: {stderr}"
    );
    ran.check_signals()?;
    remove_scratch(&ran.root)
}

/// A run killed before its first session's trap leaves that session's transcript directory
/// open, with the capture `start_session` made beside it; a termination signal there does the
/// same, since no trap is set yet. The next run's start-up sweep seals the directory and moves the
/// capture into it. The whole runner runs twice under [`CycleRig::pretend_root`]: run 1 is killed
/// (SIGKILL, which no trap catches, so the test holds wherever the trap is set) from its `chmod`
/// of the session's `.minutes` file, in the middle of `start_session`, when `$KILL_RUNNER_AT_MINUTES`
/// is set; run 2, another execution, sweeps. A pretend root owns no file as root, so here every
/// start stamp reads as old and the sweep's wait for a live session's stamp to age is not
/// exercised; the as-root test of a run beside another run's live session covers that.
#[test]
fn a_run_killed_before_its_first_session_is_sealed_by_the_next_run() -> Result<()> {
    let rig = CycleRig::new("killed-before-trap")?;
    rig.pretend_root()?;
    write_executable(
        &rig.bin.join("chmod"),
        "#!/bin/sh\nfor last in \"$@\"; do :; done\n\
         if [ -n \"${KILL_RUNNER_AT_MINUTES-}\" ]; then case \"$last\" in *.minutes) kill -KILL \"$PPID\" ;; esac; fi\n\
         PATH=\"${PATH#*:}\" exec chmod \"$@\"\n",
    )?;
    let ctx = "#!/bin/sh\nprintf '%s\\n' '{\"data\":{\"windows\":[{\"window\":\"w1\",\"dir\":\"windows/w1\",\"listed_pointers\":[]}]}}'\n";
    let finished = wrote(&[], answer("Finished.\nwindow-result {\"windows\":[]}"));
    let omp = format!("#!/bin/sh\nprintf '%s\\n' '{}'\n", finished.trim());
    let sessions = rig.data.join("agent-sessions");
    let killed = sessions.join("ctx-agent-test-1");
    let capture = sessions.join("ctx-agent-test-1.events.json");
    let first = rig.run_through_the_session_with(ctx, &omp, &[("KILL_RUNNER_AT_MINUTES", "1")])?;
    let first_err = String::from_utf8_lossy(&first.stderr).into_owned();
    ensure!(
        first.status.code().is_none() && sessions.join("ctx-agent-test-1.minutes").exists(),
        "run 1 was not killed as its session started ({}): {first_err}",
        first.status
    );
    ensure!(
        capture.exists() && !killed.join("events.jsonl").exists(),
        "run 1 did not leave its capture beside its open directory: {first_err}"
    );
    let second =
        rig.run_through_the_session_with(ctx, &omp, &[("CTX_EXECUTION", "ctx-agent-test-2")])?;
    let second_out = String::from_utf8_lossy(&second.stdout).into_owned();
    let second_err = String::from_utf8_lossy(&second.stderr).into_owned();
    let sealed_line = format!(
        "run-cycle: sealed {}, which a cycle that did not finish left open",
        killed.display()
    );
    ensure!(
        second_out.contains(&sealed_line),
        "run 2 did not say it sealed run 1's directory: {second_out}{second_err}"
    );
    ensure!(
        killed.join("events.jsonl").exists() && !capture.exists(),
        "run 2 did not move run 1's capture into its directory: {second_out}{second_err}"
    );
    let mode = std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(&killed)?.permissions());
    ensure!(
        mode & 0o022 == 0,
        "run 1's directory is still open to writes (mode {mode:o}): {second_err}"
    );
    rig.remove()
}
