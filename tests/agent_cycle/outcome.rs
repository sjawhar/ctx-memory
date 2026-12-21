//! What `run-cycle.sh` makes of a session once omp exits: its exit status says the work finished,
//! or one `run-cycle:` line says why it did not.
//!
//! The script runs as its container's root, so this pretend-root harness cannot take it through a
//! session (`filesystem.rs`). It runs instead what the script runs once its checks have passed,
//! from its mode selection on, read from the script, with the runner's library sourced as the
//! script sources it and `run_session` standing in for omp: each session it starts leaves the
//! events and exit status a test gives it, where the real one leaves omp's stdout and status. The
//! events are in the shape the pinned omp writes them; `live_session.rs` runs the same reading
//! over that omp's own output.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, ExitStatus};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner, runner_lib, scratch, script_function};

/// One session the runner starts: omp's exit status and what omp wrote to its stdout.
pub(crate) struct Attempt<'a> {
    pub(crate) status: i32,
    pub(crate) events: &'a str,
}

/// How the runner ended after its sessions.
pub(crate) struct Verdict {
    pub(crate) status: ExitStatus,
    pub(crate) stderr: String,
    /// What the runner wrote to standard output: its line about how each session exited, and the
    /// line that starts a fresh session.
    pub(crate) stdout: String,
    /// How many sessions the runner started.
    pub(crate) sessions: usize,
    /// What the retry's transcript directory keeps as `events.jsonl` once the runner is done.
    retry_kept: String,
    /// Each `ctx marker advance` and `ctx marker page` the runner ran, one line each:
    /// `marker advance <window>` or `marker page <window> <ends_at>`, then the number of lines
    /// the disposition ledger held when it ran.
    pub(crate) moves: Vec<String>,
    /// The disposition ledger once the runner is done: each window's file by window id.
    pub(crate) ledger: BTreeMap<String, String>,
    /// The stop threshold each session the runner started was given, in order (`run_session`'s
    /// fourth argument).
    pub(crate) stops: Vec<String>,
    /// The time limit, in minutes, each session the runner started was given, in order.
    pub(crate) limits: Vec<String>,
    /// The window of each `ctx context` read the runner ran, in order.
    pub(crate) context_reads: Vec<String>,
    /// The prompt each session the runner started was given, in order (`run_session`'s third
    /// argument).
    pub(crate) prompts: Vec<String>,
}

impl Verdict {
    /// The `run-cycle:` lines on standard output and standard error that hold `needle`.
    pub(crate) fn lines_saying(&self, needle: &str) -> Vec<&str> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .filter(|line| line.starts_with("run-cycle: ") && line.contains(needle))
            .collect()
    }
}

/// What the line a session stopped by its time limit says.
pub(crate) const TIME_LIMIT: &str = "time limit";

/// Runs what `run-cycle.sh` runs after an ingest cycle's sessions, where the sessions it starts
/// end as `attempts` say, in order, and the marker never moves. A maintenance pass runs its own
/// chunks (`passes.rs`).
pub(crate) fn runner_verdict(attempts: &[Attempt<'_>]) -> Result<Verdict> {
    verdict(attempts, &Around::default())
}

/// The window the marker holds before the runner's sessions start.
pub(crate) const MARKER_BEFORE: &str = "20261101T000000Z-0000";

/// The one window the runner's own `ctx pending` read lists when a test names none, with one new
/// message.
pub(crate) const FIRST_PENDING: &str = "20261101T010000Z-0001";

/// The cycle's wrapper nonce in this harness, which the prompt tells a session to wrap the window
/// text it repeats with.
pub(crate) const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// What a test sets up around the runner's sessions. The default: the marker holds
/// [`MARKER_BEFORE`] throughout, every `ctx pending` read lists [`FIRST_PENDING`], and nothing is
/// beside the retry's transcript directory.
#[derive(Default)]
pub(crate) struct Around<'a> {
    /// Where the marker is once a session has run: `(session, window)`, 1 for the first session,
    /// as a session that ran `ctx marker advance` leaves it, and 0 for where it is before the
    /// first session. A later entry wins, and an empty window is no marker at all, as on a tree
    /// no cycle has handled.
    pub(crate) marker_moves: &'a [(usize, &'a str)],
    /// The page recorded of the window after the marker once a session has run:
    /// `(session, window, worked)`, as a session that ran `ctx marker page` leaves it, and 0 for
    /// the page recorded before the first session. A later entry wins, and `ctx marker show`
    /// carries it as its `page`.
    pub(crate) page_moves: &'a [(usize, &'a str, usize)],
    /// What `ctx pending --json` answers: the first entry before the first session (the read the
    /// runner hands the session), the second once one session has run (the retry's read). A read
    /// past the last entry answers the first, and an empty entry is a read that fails.
    pub(crate) pending: &'a [&'a str],
    /// Every `ctx marker show` fails, with status 3, once a session has run.
    pub(crate) marker_read_fails: bool,
    /// Every `ctx marker show` answers, with status 0, text that is not JSON once a session has
    /// run.
    pub(crate) marker_unreadable: bool,
    /// A capture beside the retry's transcript directory when the runner starts, as an earlier
    /// attempt of the same execution whose capture no seal could move leaves it.
    pub(crate) old_retry_capture: Option<&'a str>,
    /// The record paths `ctx record show` answers for; it refuses every other path.
    pub(crate) records: &'a [&'a str],
    /// Ledger files on the share when the runner starts: `(window, lines)`.
    pub(crate) ledger: &'a [(&'a str, &'a str)],
    /// Where a termination signal reaches the runner once its first session has run and the
    /// trap that `start_session` installs is in place: `"session"` right as that session ends,
    /// `"pending"` inside the `ctx pending` read that prepares the fresh session.
    pub(crate) term_at: Option<&'a str>,
    /// What the first session's status file holds in place of its exit status, as a write of it
    /// that failed partway leaves it.
    pub(crate) status_written: Option<&'a str>,
    /// The first session is stopped by the termination trap: its transcript directory is marked
    /// terminated and the run records the signal, as `terminate_sessions` leaves them.
    pub(crate) terminated: bool,
    /// The job's clock, in seconds: `(started, timeout, now, later)`. The job started at `started`
    /// with `CTX_JOB_TIMEOUT_SECONDS` set to `timeout`, and `date +%s` answers `now` until a
    /// session has run and `later` after. None: no job timeout is set.
    pub(crate) job_clock: Option<(u64, u64, u64, u64)>,
    /// What the context reads before the first session left of the cycle's 520 seconds for
    /// context (`context_seconds_left`). None: all of it, as reads that took no time leave.
    pub(crate) context_left: Option<i64>,
    /// Each `ctx context` read the runner runs takes this many seconds of a clock that starts at
    /// second 1000, the job's start, when no job timeout is set. None: reads take no time.
    pub(crate) read_seconds: Option<u64>,
}

/// The line of `run-cycle.sh` that starts a windows-mode cycle: what the script runs once its
/// checks have passed and no maintenance pass, release or thread run took the job, which these
/// tests run with its library's functions and stand-ins for the sessions.
const MODE_SELECTION: &str = "session_minutes() {";

/// Runs the post-session code of an ingest cycle with what `around` sets up.
pub(crate) fn verdict(attempts: &[Attempt<'_>], around: &Around<'_>) -> Result<Verdict> {
    let script = runner("run-cycle.sh")?;
    let lines: Vec<&str> = script.lines().collect();
    let selection = lines
        .iter()
        .position(|line| line.starts_with(MODE_SELECTION))
        .context("run-cycle.sh has no windows-mode cycle")?;
    let after_launch = lines.get(selection..).unwrap_or_default().join("\n");
    let setting = |name: &str| {
        lines
            .iter()
            .find_map(|line| line.strip_prefix(&format!("{name}=")))
            .with_context(|| format!("run-cycle.sh sets no {name}"))
    };
    let minutes = setting("SESSION_MINUTES")?;
    let stop = setting("SESSION_STOP_MINUTES")?;
    let reserve = setting("JOB_RESERVE_SECONDS")?;
    let held = setting("HELD_PROMPT_BYTES")?;

    let dir = scratch("verdict")?;
    let outcome = run_after_launch(
        &dir,
        (minutes, stop, reserve, held),
        &after_launch,
        attempts,
        around,
    );
    remove_scratch(&dir)?;
    outcome
}

/// A `ctx pending --json` answer listing `windows`, each `(window id, new messages)`, in the
/// shape the CLI prints it.
pub(crate) fn pending_answer(windows: &[(&str, usize)]) -> String {
    let windows: Vec<Listed<'_>> = windows
        .iter()
        .map(|&(window, new_messages)| (window, new_messages, None))
        .collect();
    paged_answer(&windows)
}

/// One window a `ctx pending` answer lists: its id, its new messages, and, when it is listed as
/// a page, `(worked, through)`: the messages earlier pages hold, and those and the ones this page
/// lists.
pub(crate) type Listed<'a> = (&'a str, usize, Option<(usize, usize)>);

/// The pointer of new message `n` (1 for the oldest) of `window` in the answers these tests build.
pub(crate) fn listed_pointer(window: &str, n: usize) -> String {
    format!("echo:C0EXAMPLE01/{window}.{n}")
}

/// [`pending_answer`] whose windows may each be listed as a page. Each window lists the pointers
/// of the messages the answer holds of it, as `listed_pointers`, and a page names its last as
/// `ends_at`.
pub(crate) fn paged_answer(windows: &[Listed<'_>]) -> String {
    let windows: Vec<Value> = windows
        .iter()
        .map(|&(window, new_messages, page)| {
            let (first, through) =
                page.map_or((1, new_messages), |(worked, through)| (worked + 1, through));
            let listed: Vec<String> = (first..=through)
                .map(|n| listed_pointer(window, n))
                .collect();
            let mut entry = json!({
                "window": window, "dir": format!("windows/{window}"),
                "window_end": "2026-11-01T01:00:00Z", "status": "ok",
                "new_messages": new_messages,
                "listed_messages": listed.len(),
                "listed_pointers": listed
            });
            if let (Some((worked, through)), Some(fields)) = (page, entry.as_object_mut()) {
                let mut view =
                    json!({"worked": worked, "through": through, "last": through == new_messages});
                if let (true, Some(view)) = (through > worked, view.as_object_mut()) {
                    view.insert("ends_at".to_owned(), json!(listed_pointer(window, through)));
                }
                fields.insert("page".to_owned(), view);
            }
            entry
        })
        .collect();
    json!({
        "version": 1, "command": "pending",
        "data": {"marker": {"version": 1, "window": MARKER_BEFORE}, "windows": windows, "later_windows": 0}
    })
    .to_string()
}

/// Leaves in `dir` what the sessions in `attempts` end with and what `around` sets up, where the
/// stand-ins of [`run_after_launch`] read them.
fn stage(dir: &Path, attempts: &[Attempt<'_>], around: &Around<'_>) -> Result<()> {
    if let Some(capture) = around.old_retry_capture {
        let sessions = dir.join("data/agent-sessions");
        std::fs::create_dir_all(sessions.join("ctx-agent-test-1-retry"))?;
        std::fs::write(sessions.join("ctx-agent-test-1-retry.events.json"), capture)?;
    }
    for (index, attempt) in attempts.iter().enumerate() {
        std::fs::write(dir.join(format!("events-{}", index + 1)), attempt.events)?;
        std::fs::write(
            dir.join(format!("status-{}", index + 1)),
            attempt.status.to_string(),
        )?;
    }
    for (session, window) in around.marker_moves {
        std::fs::write(dir.join(format!("marker-{session}")), window)?;
    }
    for (session, window, worked) in around.page_moves {
        std::fs::write(
            dir.join(format!("page-{session}")),
            format!("{window} {worked}"),
        )?;
    }
    if around.marker_read_fails {
        std::fs::write(dir.join("marker-fails"), "")?;
    }
    if around.marker_unreadable {
        std::fs::write(dir.join("marker-unreadable"), "")?;
    }
    if let Some(at) = around.term_at {
        std::fs::write(dir.join(format!("term-{at}")), "")?;
    }
    if let Some(written) = around.status_written {
        std::fs::write(dir.join("status-written-1"), written)?;
    }
    if around.terminated {
        std::fs::write(dir.join("terminated-1"), "")?;
    }
    if let Some(seconds) = around.read_seconds {
        std::fs::write(dir.join("read-seconds"), seconds.to_string())?;
    }
    std::fs::write(dir.join("records"), around.records.join("\n") + "\n")?;
    let ledger = dir.join("data/dispositions");
    std::fs::create_dir_all(&ledger)?;
    for (window, lines) in around.ledger {
        std::fs::write(ledger.join(format!("{window}.jsonl")), lines)?;
    }
    let first_pending = pending_answer(&[(FIRST_PENDING, 1)]);
    let reads = if around.pending.is_empty() {
        &[first_pending.as_str()][..]
    } else {
        around.pending
    };
    for (index, answer) in reads.iter().enumerate() {
        std::fs::write(dir.join(format!("pending-{index}")), answer)?;
    }
    Ok(())
}

/// The stand-in for `run_session`: it leaves the session's events in the capture beside its
/// transcript directory, its status beside it (or what `status-written-<n>` holds) and its time
/// limit there as `start_session` keeps it, notes the stop threshold it was given in `stops` and
/// its prompt in `prompt-<n>`, installs the termination trap `start_session` installs, marks the
/// session terminated as `terminate_sessions` does when `terminated-<n>` is there, and sends the
/// runner that signal as the first session ends when `term-session` is there.
const SESSION_STAND_IN: &str = r#"run_session() {
	trap terminate_sessions TERM INT HUP
	attempt=$(($(cat "$VERDICT_DIR/sessions" 2>/dev/null || echo 0) + 1))
	echo "$attempt" >"$VERDICT_DIR/sessions"
	if [ ! -f "$VERDICT_DIR/events-$attempt" ]; then
		echo "the runner started session $attempt, which this test did not expect" >&2
		return 99
	fi
	cp "$VERDICT_DIR/events-$attempt" "$1.events.json"
	cp "$VERDICT_DIR/status-$attempt" "$1.status"
	printf '%s\n' "$2" >"$1.minutes"
	printf '%s\n' "${4-}" >>"$VERDICT_DIR/stops"
	printf '%s\n' "$2" >>"$VERDICT_DIR/limits"
	printf '%s' "$3" >"$VERDICT_DIR/prompt-$attempt"
	if [ -f "$VERDICT_DIR/status-written-$attempt" ]; then
		cp "$VERDICT_DIR/status-written-$attempt" "$1.status"
	fi
	if [ -f "$VERDICT_DIR/terminated-$attempt" ]; then
		: >"$1.terminated"
		run_terminated=1
	fi
	if [ "$attempt" = 1 ] && [ -f "$VERDICT_DIR/term-session" ]; then kill -TERM $$; fi
	return "$(cat "$VERDICT_DIR/status-$attempt")"
}"#;

/// Runs `after_launch`, run-cycle.sh's post-session code, with its `SESSION_MINUTES`,
/// `SESSION_STOP_MINUTES`, `JOB_RESERVE_SECONDS` and `HELD_PROMPT_BYTES` (`minutes`, `stop`,
/// `reserve`, `held`), after staging what `attempts` and `around` set up.
fn run_after_launch(
    dir: &Path,
    (minutes, stop, reserve, held): (&str, &str, &str, &str),
    after_launch: &str,
    attempts: &[Attempt<'_>],
    around: &Around<'_>,
) -> Result<Verdict> {
    stage(dir, attempts, around)?;
    // What the script holds when its sessions start: the runner's library, sourced as the script
    // sources it, the script's own functions its post-session code calls, and stand-ins for what
    // reaches past this machine: ctx-agent's checks pass, chown changes nothing, `ctx` answers as
    // `ctx_stand_in` says, and a session leaves its events in the capture beside its transcript
    // directory, where the real run_session's omp writes them, and installs the termination trap
    // start_session installs, sending the runner that signal as it ends when `term-session` is
    // there. `timeout` runs the command it is handed, so a context read reaches the `ctx` stand-in
    // and not a real one.
    let prelude = format!(
        r#"set -eu
. '{runner_lib}/sessions.sh'
. '{runner_lib}/ledger.sh'
. '{runner_lib}/context.sh'
. '{runner_lib}/threads.sh'
{refuse}
{validate_pending}
{write_context}
{prepare_context}
{shell_rule}
{cycle_prompt}
{held_pointers}
{read_marker_window}
{completed_windows}
{unreadable_windows}
{share_writable}
{refuse_unreadable_windows}
{check_passed_windows}
cycle_checked_through={MARKER_BEFORE}
passed_unreadable=
SESSION_MINUTES={minutes} SESSION_STOP_MINUTES={stop} JOB_RESERVE_SECONDS={reserve} HELD_PROMPT_BYTES={held}
AGENT_USER=ctx-agent
pass=
windows=1
CTX_DATA_DIR="$VERDICT_DIR/data"
runner_lib='{runner_lib}'
ledger_dir="$CTX_DATA_DIR/dispositions"
execution=ctx-agent-test-1
run_name="$execution"
CTX_SESSION="$run_name"
session_dir="$CTX_DATA_DIR/agent-sessions/$run_name"
mkdir -p "$session_dir"
nonce={NONCE}
{job}
prompt='The prompt the script sets before its mode selection.'
context_prompt=
CONTEXT_BYTES=49152 CONTEXT_SECONDS=60 CONTEXT_SUBJECTS=30 CONTEXT_CYCLE_SECONDS=520 context_seconds_left={left}
pending="$(cat "$VERDICT_DIR/pending-0")"
as_agent_user() {{ case "$*" in *"test -w "*context.json | *"test -w "*dispositions) return 1 ;; esac; }}
chown() {{ :; }}
timeout() {{ [ "$1" != --foreground ] || shift; shift; "$@"; }}
{ctx}
{session_stand_in}
"#,
        refuse = script_function("refuse")?,
        validate_pending = script_function("validate_pending")?,
        write_context = script_function("write_context")?,
        prepare_context = script_function("prepare_context")?,
        shell_rule = script_function("shell_rule")?,
        cycle_prompt = script_function("cycle_prompt")?,
        held_pointers = script_function("held_pointers")?,
        read_marker_window = script_function("read_marker_window")?,
        completed_windows = script_function("completed_windows")?,
        unreadable_windows = script_function("unreadable_windows")?,
        share_writable = script_function("share_writable")?,
        refuse_unreadable_windows = script_function("refuse_unreadable_windows")?,
        check_passed_windows = script_function("check_passed_windows")?,
        ctx = ctx_stand_in(),
        job = job_clock(around),
        session_stand_in = SESSION_STAND_IN,
        left = around.context_left.unwrap_or(520),
        runner_lib = runner_lib().display(),
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("{prelude}\n{after_launch}\n"))
        .env("VERDICT_DIR", dir)
        .env_remove("CTX_JOB_TIMEOUT_SECONDS")
        .output()
        .context("running run-cycle.sh's post-session code")?;
    let sessions = std::fs::read_to_string(dir.join("sessions"))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    let ledger = ledger_files(&dir.join("data/dispositions"))?;
    let prompts = (1..=sessions)
        .map(|attempt| {
            std::fs::read_to_string(dir.join(format!("prompt-{attempt}"))).unwrap_or_default()
        })
        .collect();
    Ok(Verdict {
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        sessions,
        retry_kept: std::fs::read_to_string(
            dir.join("data/agent-sessions/ctx-agent-test-1-retry/events.jsonl"),
        )
        .unwrap_or_default(),
        moves: lines_in(&dir.join("moves")),
        ledger,
        limits: lines_in(&dir.join("limits")),
        stops: lines_in(&dir.join("stops")),
        context_reads: lines_in(&dir.join("context-reads")),
        prompts,
    })
}

/// The lines that set the job's start and, where `around` sets one, the clock `date +%s` reads:
/// `job_clock`'s, or one that starts at second 1000 and moves on as each context read takes its
/// `read_seconds` (kept in `waited`).
fn job_clock(around: &Around<'_>) -> String {
    match (around.job_clock, around.read_seconds) {
        (Some((started, timeout, now, later)), _) => format!(
            "job_started_at={started}\nCTX_JOB_TIMEOUT_SECONDS={timeout}\ndate() {{ if [ \"$*\" = +%s ]; then if [ -s \"$VERDICT_DIR/sessions\" ]; then echo {later}; else echo {now}; fi; else command date \"$@\"; fi; }}"
        ),
        (None, Some(_)) => "job_started_at=1000\ndate() { if [ \"$*\" = +%s ]; then echo $((1000 + $(cat \"$VERDICT_DIR/waited\" 2>/dev/null || echo 0))); else command date \"$@\"; fi; }".to_owned(),
        (None, None) => "job_started_at=$(date +%s)".to_owned(),
    }
}

/// The lines of the file at `path`, none when there is no file.
fn lines_in(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// Each ledger file in `dir` by its window id, what it holds once the runner is done.
fn ledger_files(dir: &Path) -> Result<BTreeMap<String, String>> {
    let mut ledger = BTreeMap::new();
    let Ok(files) = std::fs::read_dir(dir) else {
        return Ok(ledger);
    };
    for file in files {
        let path = file?.path();
        if let Some(window) = path
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.strip_suffix(".jsonl"))
        {
            ledger.insert(window.to_owned(), std::fs::read_to_string(&path)?);
        }
    }
    Ok(ledger)
}

/// The `ctx` the runner's post-session code calls, as a shell function. `ctx pending` answers
/// what `pending-<sessions run so far>` holds (`pending-0` when there is no such file; an empty
/// file fails the read); once one session has run, its first read sends the runner a termination
/// signal when `term-pending` is there. `ctx record show <path>` answers for the paths the
/// `records` file lists,
/// and refuses every other one. `ctx marker advance` and
/// `ctx marker page` note the move in `moves`, with how many lines the ledger held, and move the
/// marker or its page. `ctx marker show` answers [`MARKER_BEFORE`], or what `marker-0` names, until
/// a session whose `marker-<session>` names the window it moved the marker to has run (an empty
/// name is no marker), or the runner moved it, with the page that the newest `page-<session>` so
/// far records, `<window> <worked>`; once a session has run, it fails when `marker-fails` is there
/// and answers text that is not JSON when `marker-unreadable` is there.
fn ctx_stand_in() -> String {
    format!(
        r#"ctx() {{
	ran="$(cat "$VERDICT_DIR/sessions" 2>/dev/null || echo 0)"
	[ "$1" != --json ] || shift
	case "$1 $2" in
	"context "*)
		printf '%s %s\n' "$2" "$6" >>"$VERDICT_DIR/context-reads"
		[ ! -f "$VERDICT_DIR/read-seconds" ] ||
			echo $(($(cat "$VERDICT_DIR/waited" 2>/dev/null || echo 0) + $(cat "$VERDICT_DIR/read-seconds"))) >"$VERDICT_DIR/waited"
		printf '{{"version":1,"command":"context","data":{{"window":"%s","subjects":[],"items":[]}}}}\n' "$2"
		return 0
		;;
	"record show")
		if grep -qxF -- "$3" "$VERDICT_DIR/records"; then
			printf '%s\n' '{{"version":1,"command":"record show","data":{{"path":"x","text":""}}}}'
			return 0
		fi
		printf '%s\n' '{{"error":"no record at that path"}}'
		return 2
		;;
	"marker advance" | "marker page")
		held="$(cat "$CTX_DATA_DIR"/dispositions/*.jsonl 2>/dev/null | wc -l | tr -d ' ')"
		if [ "$2" = advance ]; then
			printf 'marker advance %s (ledger %s)\n' "$3" "$held" >>"$VERDICT_DIR/moves"
			printf '%s' "$3" >"$VERDICT_DIR/runner-marker-$ran"
			: >"$VERDICT_DIR/runner-page-$ran"
		else
			printf 'marker page %s %s (ledger %s)\n' "$3" "$4" "$held" >>"$VERDICT_DIR/moves"
			printf '%s 1' "$3" >"$VERDICT_DIR/runner-page-$ran"
		fi
		printf '%s\n' '{{"version":1,"command":"marker","data":{{}}}}'
		return 0
		;;
	esac
	case "$*" in
	*pending*)
		if [ "$ran" = 1 ] && [ -f "$VERDICT_DIR/term-pending" ] && [ ! -f "$VERDICT_DIR/termed" ]; then
			: >"$VERDICT_DIR/termed"
			kill -TERM $$
		fi
		answer="$VERDICT_DIR/pending-$ran"
		[ -f "$answer" ] || answer="$VERDICT_DIR/pending-0"
		if [ ! -s "$answer" ]; then
			printf '%s\n' '{{"error":"the server could not be reached"}}'
			return 1
		fi
		cat "$answer"
		return
		;;
	esac
	if [ "$ran" -gt 0 ] && [ -f "$VERDICT_DIR/marker-fails" ]; then
		printf '%s\n' '{{"error":"the server could not be reached"}}'
		return 3
	fi
	if [ "$ran" -gt 0 ] && [ -f "$VERDICT_DIR/marker-unreadable" ]; then echo 'Bad Gateway'; return 0; fi
	marker={MARKER_BEFORE}
	page=
	session=0
	while [ "$session" -le "$ran" ]; do
		[ ! -f "$VERDICT_DIR/marker-$session" ] || marker="$(cat "$VERDICT_DIR/marker-$session")"
		[ ! -f "$VERDICT_DIR/page-$session" ] || page="$(cat "$VERDICT_DIR/page-$session")"
		[ ! -f "$VERDICT_DIR/runner-marker-$session" ] || marker="$(cat "$VERDICT_DIR/runner-marker-$session")"
		[ ! -f "$VERDICT_DIR/runner-page-$session" ] || page="$(cat "$VERDICT_DIR/runner-page-$session")"
		session=$((session + 1))
	done
	if [ -n "$page" ]; then
		page="$(printf ',"page":{{"version":1,"window":"%s","worked":%s}}' ${{page}})"
	fi
	if [ -z "$marker" ]; then
		printf '{{"version":1,"command":"marker show","data":{{"marker":null%s}}}}\n' "$page"
	else
		printf '{{"version":1,"command":"marker show","data":{{"marker":{{"version":1,"window":"%s"}}%s}}}}\n' "$marker" "$page"
	fi
}}"#
    )
}

/// omp's stdout for a session whose messages are `messages`, one event per line, as the pinned
/// release writes it: its header, a `message_start` and a `message_end` for each message, and
/// `agent_end`. omp starts each assistant message with an empty body and a placeholder
/// `stopReason` of "stop", so only its `message_end` says how that turn ended. An entry that is
/// an event of its own, with a `type` (a tool's `tool_execution_start` or `tool_execution_end`),
/// is written as it is, where it stands, and is not one of the messages.
pub(crate) fn events(messages: &[Value]) -> String {
    let mut lines = vec![
        json!({"type": "session", "version": 3, "id": "test-session"}),
        json!({"type": "agent_start"}),
    ];
    let mut conversation = Vec::new();
    for message in messages {
        if message.get("type").is_some() {
            lines.push(message.clone());
            continue;
        }
        conversation.push(message);
        let mut start = message.clone();
        if let Some(fields) = start
            .as_object_mut()
            .filter(|fields| fields.get("role").and_then(Value::as_str) == Some("assistant"))
        {
            fields.insert("content".to_owned(), json!([]));
            fields.insert("stopReason".to_owned(), json!("stop"));
            fields.remove("errorMessage");
            fields.remove("stopDetails");
        }
        lines.push(json!({"type": "message_start", "message": start}));
        lines.push(json!({"type": "message_end", "message": message}));
    }
    lines.push(json!({
        "type": "agent_end", "messages": conversation, "isTerminal": true, "yielded": true
    }));
    let mut stdout = String::new();
    for line in lines {
        stdout.push_str(&line.to_string());
        stdout.push('\n');
    }
    stdout
}

pub(crate) fn prompt() -> Value {
    json!({"role": "user", "content": [{"type": "text", "text": "Run one ingest cycle."}]})
}

/// A model turn that asks for `ctx rules`.
fn tool_call(id: &str) -> Value {
    json!({
        "role": "assistant",
        "content": [{"type": "toolCall", "id": id, "name": "bash", "arguments": {"command": "ctx rules"}}],
        "stopReason": "toolUse"
    })
}

fn tool_result(id: &str, text: &str, error: bool) -> Value {
    json!({
        "role": "toolResult", "toolCallId": id, "toolName": "bash",
        "content": [{"type": "text", "text": text}], "isError": error
    })
}

/// A model turn that ends the session with `text` as its final answer.
pub(crate) fn answer(text: &str) -> Value {
    json!({"role": "assistant", "content": [{"type": "text", "text": text}], "stopReason": "stop"})
}

/// The turn omp writes when its time limit passes while the model is still answering.
pub(crate) fn aborted_at_the_time_limit() -> Value {
    json!({
        "role": "assistant", "content": [], "stopReason": "aborted",
        "errorMessage": "Deadline exceeded"
    })
}

/// A model refusal, as the pinned omp writes one.
pub(crate) fn refusal() -> Value {
    json!({
        "role": "assistant", "content": [], "stopReason": "error",
        "errorMessage": "The model refused this request.",
        "stopDetails": {
            "category": "reasoning_extraction", "explanation": "blocked (see terms) }",
            "type": "refusal"
        }
    })
}

/// A session that finished: it ran a tool and gave its final answer.
pub(crate) fn finished(text: &str) -> String {
    events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", "Tree rules", false),
        answer(text),
    ])
}

/// `text` and, as its last line, the window-result line that gives the one message
/// [`FIRST_PENDING`] lists in the default `ctx pending` answer a disposition.
pub(crate) fn disposed(text: &str) -> String {
    let result = json!({"windows": [{"window": FIRST_PENDING, "dispositions": [
        {"reason": "nothing-new", "pointers": [listed_pointer(FIRST_PENDING, 1)]}
    ]}]});
    format!("{text}\n\nwindow-result {result}")
}

/// A cycle's session that finished: [`finished`], with the window-result line of [`disposed`].
fn finished_cycle(text: &str) -> String {
    finished(&disposed(text))
}

/// A `ctx pending` answer that lists one window with no new message, which a session finishes
/// with nothing to report.
fn nothing_listed() -> String {
    pending_answer(&[(FIRST_PENDING, 0)])
}

/// A session the time limit stopped while its tool ran: omp aborts the tool, pairs the call with
/// that result and ends the session, and its model never gives a final answer.
pub(crate) fn stopped_after_a_tool_call() -> String {
    events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", "Command aborted", true),
    ])
}

fn stopped_while_the_model_answers() -> String {
    events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", "Tree rules", false),
        aborted_at_the_time_limit(),
    ])
}

pub(crate) fn refused() -> String {
    events(&[prompt(), refusal()])
}

/// A session that called the record tools as `calls` say, each `(tool, accepted)`, and then
/// ended on `last`: for each call, the model's turn that asks for it, omp's
/// `tool_execution_start` and `tool_execution_end` events, and the call's result, in the shape
/// the pinned omp writes them (`live_session.rs` reads a live session's). A write the server
/// refused fails with its findings, as runner/ctx-record.ts reports one.
pub(crate) fn wrote(calls: &[(&str, bool)], last: Value) -> String {
    let calls: Vec<(&str, &[&str], bool)> = calls
        .iter()
        .map(|&(tool, accepted)| (tool, &["decisions/example.md"][..], accepted))
        .collect();
    wrote_to(&calls, last)
}

/// [`wrote`], where each call names the record paths it writes, or the one it removes.
pub(crate) fn wrote_to(calls: &[(&str, &[&str], bool)], last: Value) -> String {
    let mut messages = vec![prompt()];
    for (index, &(tool, paths, accepted)) in calls.iter().enumerate() {
        messages.extend(record_call(
            &format!("toolu_{index}"),
            tool,
            paths,
            accepted,
        ));
    }
    messages.push(last);
    events(&messages)
}

/// One call of record tool `tool` with id `id` that writes `paths`, or removes the first of them:
/// the model's turn that asks for it, omp's `tool_execution_start` and `tool_execution_end`
/// events, and the call's result. A call the server took carries, in its details, the per-record
/// change evidence runner/ctx-record.ts returns from ctx's answer, one change for each path; one
/// the server refused fails with its findings and carries none.
pub(crate) fn record_call(id: &str, tool: &str, paths: &[&str], accepted: bool) -> [Value; 4] {
    let arguments = if tool == "ctx_record_rm" {
        json!({"path": paths.first()})
    } else {
        let records: Vec<Value> = paths
            .iter()
            .map(|path| json!({"path": path, "content": "---\ntype: decision\n---\n"}))
            .collect();
        json!({"records": records})
    };
    let (text, details) = if accepted {
        let changes: Vec<Value> = paths
            .iter()
            .map(|path| json!({"path": path, "changed": true}))
            .collect();
        ("stored", json!({"exitCode": 0, "changes": changes}))
    } else {
        (
            "refused decisions/example.md\n  quote — the quote is not in its source",
            json!({}),
        )
    };
    let content = json!([{"type": "text", "text": text}]);
    [
        json!({
            "role": "assistant", "stopReason": "toolUse",
            "content": [{"type": "toolCall", "id": id, "name": tool, "arguments": arguments}]
        }),
        json!({"type": "tool_execution_start", "toolCallId": id, "toolName": tool, "args": arguments}),
        json!({
            "type": "tool_execution_end", "toolCallId": id, "toolName": tool,
            "result": {"content": content, "details": details}, "isError": !accepted
        }),
        json!({
            "role": "toolResult", "toolCallId": id, "toolName": tool,
            "content": content, "isError": !accepted
        }),
    ]
}

fn ensure_succeeded(verdict: &Verdict, what: &str) -> Result<()> {
    ensure!(
        verdict.status.success(),
        "{what}, yet the runner exited with {}: {}",
        verdict.status,
        verdict.stderr
    );
    ensure!(
        verdict.lines_saying(TIME_LIMIT).is_empty(),
        "{what}, yet the runner says it stopped at its time limit: {}",
        verdict.stderr
    );
    Ok(())
}

/// The runner failed, with exactly one `run-cycle:` line on standard error holding `reason`.
fn ensure_failed_saying(verdict: &Verdict, reason: &str, what: &str) -> Result<()> {
    ensure!(
        !verdict.status.success(),
        "{what}, yet the runner exited 0: {}",
        verdict.stderr
    );
    let lines = verdict.lines_saying(reason);
    ensure!(
        lines.len() == 1,
        "{what}, and the runner should say so in one line holding {reason:?}; it wrote: {}",
        verdict.stderr
    );
    Ok(())
}

/// The pinned omp exits 0 when its time limit stops a session after a tool call
/// (`agent-loop.ts:1906-1909`, `print-mode.ts:608-614,698-699`): the last turn asked for a tool
/// and the session ends without the model's final answer. The runner reads that from omp's events
/// and fails the cycle, with one line naming the time limit, rather than report a cut-short cycle
/// as done. A provider that ends a turn that calls a tool with stop reason "stop" ends the same
/// way: omp runs that turn's tools too, so its last message still asks for one.
#[test]
fn a_cycle_its_time_limit_stopped_after_a_tool_call_fails() -> Result<()> {
    let mut call_on_stop = tool_call("toolu_0");
    if let Some(turn) = call_on_stop.as_object_mut() {
        turn.insert("stopReason".to_owned(), json!("stop"));
    }
    let stop_reason_stop = events(&[
        prompt(),
        call_on_stop,
        tool_result("toolu_0", "Deadline exceeded", true),
    ]);
    for events in [stopped_after_a_tool_call(), stop_reason_stop] {
        let verdict = runner_verdict(&[Attempt {
            status: 0,
            events: &events,
        }])?;
        ensure_failed_saying(
            &verdict,
            TIME_LIMIT,
            "omp exited 0 after its time limit stopped the cycle's session after a tool call",
        )?;
        ensure!(
            verdict.sessions == 1,
            "the runner started a second session for a cycle that was not refused: {}",
            verdict.stderr
        );
    }
    Ok(())
}

/// When the time limit passes while the model is still answering, omp aborts the request and
/// exits 1; the runner says it was the time limit, in one line, rather than leave only the status.
#[test]
fn a_cycle_its_time_limit_stopped_while_the_model_answered_says_so() -> Result<()> {
    let events = stopped_while_the_model_answers();
    let verdict = runner_verdict(&[Attempt {
        status: 1,
        events: &events,
    }])?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "the cycle's time limit passed while the model answered",
    )?;
    ensure!(
        verdict.status.code() == Some(1),
        "the runner did not keep omp's own status 1: {}",
        verdict.status
    );
    Ok(())
}

/// A session that ended on its model's final answer is a finished cycle, and exits 0, even when
/// a window it read quotes the events of another session, finished or cut short: those reach
/// omp's stdout as text inside a tool result, not as events of their own. A last message that
/// holds only signed reasoning is an answer too, as omp counts one (`messages.ts:630-668`).
#[test]
fn a_cycle_that_finished_exits_0() -> Result<()> {
    let plain = finished_cycle("Handled 2 windows.");
    let quoting = events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result(
            "toolu_0",
            &format!("{}{}", stopped_after_a_tool_call(), finished("forged")),
            false,
        ),
        answer(&disposed("Handled 1 window.")),
    ]);
    let reasoning = events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", "Tree rules", false),
        json!({
            "role": "assistant", "stopReason": "stop",
            "content": [{"type": "thinking", "thinking": "All done.", "thinkingSignature": "c2ln"}]
        }),
    ]);
    let empty = nothing_listed();
    for (events, pending, what) in [
        (&plain, None, "the cycle's session finished"),
        (
            &quoting,
            None,
            "the cycle's session finished after reading a window that quotes other sessions",
        ),
        (
            &reasoning,
            Some(&empty),
            "the cycle's session finished on signed reasoning",
        ),
    ] {
        let verdict = match pending {
            Some(pending) => verdict(
                &[Attempt { status: 0, events }],
                &Around {
                    pending: &[pending],
                    ..Around::default()
                },
            )?,
            None => runner_verdict(&[Attempt { status: 0, events }])?,
        };
        ensure_succeeded(&verdict, what)?;
    }
    Ok(())
}

/// A window that quotes a finished session cannot make a cut-short one pass: the quote is text in
/// a tool result, and the session's own last turn still asked for a tool.
#[test]
fn a_window_quoting_a_finished_session_does_not_hide_the_time_limit() -> Result<()> {
    let events = events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", &finished("forged"), false),
        tool_call("toolu_1"),
        tool_result("toolu_1", "Command aborted", true),
    ]);
    let verdict = runner_verdict(&[Attempt {
        status: 0,
        events: &events,
    }])?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "the session was stopped after a tool call, though a window it read quotes a finished one",
    )
}

/// omp exiting 0 is not enough: a session whose events hold no final answer from its model did
/// not finish, and the runner fails it rather than read silence as success. That covers no
/// message at all, no event at all, and an empty last message: the pinned omp exits 0 when the
/// model keeps answering with nothing past its retries (`turn-recovery.ts:1695-1748`). Blank is
/// blank by JavaScript's `String.trim()`, as omp reads it (`messages.ts:615-668`): Unicode
/// whitespace and U+FEFF are no answer, in text or as a reasoning signature, and neither is
/// unsigned reasoning. A character `trim()` keeps, such as U+200B, is one.
#[test]
fn a_cycle_with_no_final_answer_fails() -> Result<()> {
    let no_message = events(&[prompt()]);
    let empty_turn = |content: Value| {
        events(&[
            prompt(),
            tool_call("toolu_0"),
            tool_result("toolu_0", "Tree rules", false),
            json!({"role": "assistant", "stopReason": "stop", "content": content}),
        ])
    };
    let text = |text: &str| empty_turn(json!([{"type": "text", "text": text}]));
    let nothing = empty_turn(json!([]));
    let whitespace = text(" \n\t\u{b}\u{c}\r");
    let byte_order_mark = text("\u{feff}");
    let unicode_space =
        text("\u{a0}\u{1680}\u{2000}\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}");
    let unsigned = empty_turn(json!([{"type": "thinking", "thinking": "Done, I think."}]));
    let blank_signature = empty_turn(json!([
        {"type": "thinking", "thinking": "Done.", "thinkingSignature": "\u{feff} \u{a0}"}
    ]));
    for (events, what) in [
        (no_message.as_str(), "the model sent no message"),
        ("", "omp wrote no event"),
        (nothing.as_str(), "the model's last message is empty"),
        (
            whitespace.as_str(),
            "the model's last message is whitespace",
        ),
        (
            byte_order_mark.as_str(),
            "the model's last message is U+FEFF",
        ),
        (
            unicode_space.as_str(),
            "the model's last message is Unicode whitespace",
        ),
        (
            unsigned.as_str(),
            "the model's last message is unsigned reasoning",
        ),
        (
            blank_signature.as_str(),
            "the model's last message is reasoning with a blank signature",
        ),
    ] {
        let verdict = runner_verdict(&[Attempt { status: 0, events }])?;
        ensure_failed_saying(
            &verdict,
            "did not finish",
            &format!("omp exited 0 although {what}"),
        )?;
    }
    // A session whose answer is one character can name no disposition, so it is handed a window
    // with nothing to report.
    let zero_width = text("\u{200b}");
    let empty = nothing_listed();
    let verdict = verdict(
        &[Attempt {
            status: 0,
            events: &zero_width,
        }],
        &Around {
            pending: &[&empty],
            ..Around::default()
        },
    )?;
    ensure_succeeded(
        &verdict,
        "the model's last message is U+200B, which String.trim() keeps",
    )
}

/// A windows-mode session, and the fresh session a refused cycle gets, are each given the
/// windows-mode stop threshold, 25 minutes (`SESSION_STOP_MINUTES` in `run-cycle.sh`), under which
/// `ctx_resolve`'s parts tell the session to stop reading. Its control: a session given another, or
/// none, fails the check.
#[test]
fn each_windows_session_is_given_its_stop_threshold() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ])?;
    ensure!(
        verdict.stops == ["25", "25"],
        "the cycle's sessions were not each given 25 minutes as their stop threshold: {:?}",
        verdict.stops
    );
    Ok(())
}

/// The fresh session a refused cycle gets runs inside the same job, so with the job's timeout set
/// (`CTX_JOB_TIMEOUT_SECONDS`), it is given the whole minutes left of the job, less 180 seconds
/// (`JOB_RESERVE_SECONDS`) for the job's start and the runner's work after the session, when they
/// are fewer than a session's 50: its `minutes_left` and stop threshold then tell it the truth. A
/// job that started at second 1000 with a 3,600-second timeout, whose first session started at
/// second 1100, has 20 whole minutes and the reserve left at second 3220; one second later, the
/// reserve takes a minute, and it has 19; at second 4500 it has none, starts no fresh session and
/// says so. At second 4570, 30 seconds before the job's timeout, the runner starts no `ctx` call
/// at all (`job_ctx`), so it ends at its marker check and starts no fresh session either. Its
/// control: with no job timeout set, the fresh session gets the 50 minutes it always had.
#[test]
fn a_fresh_session_gets_only_the_minutes_left_of_the_job() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let attempts = [
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ];
    for (later, left) in [(3220, "20"), (3221, "19")] {
        let short = verdict(
            &attempts,
            &Around {
                job_clock: Some((1000, 3600, 1100, later)),
                ..Around::default()
            },
        )?;
        ensure!(
            short.limits == ["50", left],
            "at second {later} the fresh session was not given the {left} minutes left of the job \
             less its reserve: {:?} {}",
            short.limits,
            short.stderr
        );
    }
    let none_left = verdict(
        &attempts,
        &Around {
            job_clock: Some((1000, 3600, 1100, 4500)),
            ..Around::default()
        },
    )?;
    ensure!(
        none_left.limits == ["50"]
            && none_left.stderr.contains(
                "run-cycle: no whole minute is left in the job's timeout; starting no fresh session"
            ),
        "a job with no minute left started a fresh session, or said nothing: {:?} {}",
        none_left.limits,
        none_left.stderr
    );
    let at_the_end = verdict(
        &attempts,
        &Around {
            job_clock: Some((1000, 3600, 1100, 4570)),
            ..Around::default()
        },
    )?;
    ensure!(
        at_the_end.limits == ["50"]
            && at_the_end.stderr.contains(
                "run-cycle: ctx marker show --json not started: the job is 30 s or less from its \
                 timeout"
            ),
        "a job 30 s from its timeout made a ctx call, or started a fresh session: {:?} {}",
        at_the_end.limits,
        at_the_end.stderr
    );
    let unbounded = runner_verdict(&attempts)?;
    ensure!(
        unbounded.limits == ["50", "50"],
        "control: with no job timeout, the fresh session was not given 50 minutes: {:?}",
        unbounded.limits
    );
    Ok(())
}

/// The first session runs inside the job too, after the runner's work before it, its context
/// reads and its read of the marker included. So with the job's timeout set, the first session
/// gets the whole minutes left of the job less the reserve when they are fewer than 50, and the
/// job is not stopped after the session's writes and before the runner moves the marker. A job
/// that started at second 1000 with a 3,600-second timeout, whose start took 96 seconds and whose
/// 8 context reads took 65 each (second 1616), has 46 whole minutes and the reserve left. A
/// session given fewer than 10 minutes cannot finish, as thread mode's rounds cannot, so at
/// second 3820 it still gets its 10, and a second later the job starts none, says so and fails.
/// Its control: a job whose work before the session was quick gives it its 50.
#[test]
fn the_first_session_gets_only_the_minutes_left_of_the_job() -> Result<()> {
    let finished = finished_cycle("Handled 8 windows.");
    let attempts = [Attempt {
        status: 0,
        events: &finished,
    }];
    for (now, left) in [(1616, "46"), (3820, "10")] {
        let late = verdict(
            &attempts,
            &Around {
                job_clock: Some((1000, 3600, now, now)),
                ..Around::default()
            },
        )?;
        ensure!(
            late.limits == [left],
            "a first session that started at second {now} was not given the {left} minutes \
             left of the job less its reserve: {:?} {}",
            late.limits,
            late.stderr
        );
    }
    for now in [3821, 4400] {
        let too_late = verdict(
            &attempts,
            &Around {
                job_clock: Some((1000, 3600, now, now)),
                ..Around::default()
            },
        )?;
        ensure!(
            too_late.limits.is_empty()
                && !too_late.status.success()
                && too_late.stderr.contains(
                    "run-cycle: fewer than 10 minutes are left in the job's timeout; starting no session"
                ),
            "a job with fewer than 10 minutes left at second {now} started its first session, \
             or did not fail and say so: {:?} {:?} {}",
            too_late.limits,
            too_late.status,
            too_late.stderr
        );
    }
    let quick = verdict(
        &attempts,
        &Around {
            job_clock: Some((1000, 3600, 1100, 1100)),
            ..Around::default()
        },
    )?;
    ensure!(
        quick.limits == ["50"],
        "control: a first session with the job's time to spare was not given 50 minutes: {:?} {}",
        quick.limits,
        quick.stderr
    );
    Ok(())
}

/// With no job timeout to read, the first session gives up the time the context reads took past
/// 65 seconds, what a cycle's reads could take before each window had its own budget, so a source
/// that hangs ends the job no later than it could then. Eight reads that each ran their 65
/// seconds (all 520 of the cycle's) leave 50 minutes less 455 seconds: 42 whole minutes, and so do
/// reads that ran 5 seconds past the budget. Its control: reads that took 65 seconds or less leave
/// the session its 50.
#[test]
fn the_first_session_without_a_job_timeout_gives_up_the_context_reads_time() -> Result<()> {
    let finished = finished_cycle("Handled 8 windows.");
    let attempts = [Attempt {
        status: 0,
        events: &finished,
    }];
    for (left, minutes) in [(0, "42"), (-5, "42"), (455, "50"), (520, "50")] {
        let outcome = verdict(
            &attempts,
            &Around {
                context_left: Some(left),
                ..Around::default()
            },
        )?;
        ensure!(
            outcome.limits == [minutes],
            "with no job timeout and {left} seconds of the cycle's context time left, the first \
             session was not given {minutes} minutes: {:?} {}",
            outcome.limits,
            outcome.stderr
        );
    }
    Ok(())
}

/// The fresh session gives up the context reads' time past 65 seconds too, both sessions' reads
/// together, when no job timeout is set. The first session's reads took 8 of the cycle's 520
/// seconds, so it gets its 50 minutes; it is refused, and the fresh session's eight reads take 64
/// seconds each, the other 512, so the fresh session gets 50 minutes less 455 seconds: 42.
#[test]
fn a_fresh_session_without_a_job_timeout_gives_up_both_sessions_reads_time() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 8 windows.");
    let attempts = [
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ];
    let windows: Vec<String> = (2..10)
        .map(|h| format!("20261101T0{h}0000Z-0001"))
        .collect();
    let listed: Vec<(&str, usize)> = windows.iter().map(|w| (w.as_str(), 1)).collect();
    let first = pending_answer(&[(FIRST_PENDING, 1)]);
    let retry = pending_answer(&listed);
    let outcome = verdict(
        &attempts,
        &Around {
            pending: &[&first, &retry],
            context_left: Some(512),
            read_seconds: Some(64),
            ..Around::default()
        },
    )?;
    ensure!(
        outcome.limits == ["50", "42"] && outcome.context_reads.len() == 8,
        "with no job timeout, a fresh session after 512 seconds of reads was not given 42 \
         minutes: {:?} {:?} {}",
        outcome.limits,
        outcome.context_reads,
        outcome.stderr
    );
    Ok(())
}

/// A fresh session that will not start reads no context for it: a job with no whole minute left,
/// or a run told to stop while it read what is pending, starts no fresh session and spends none
/// of the job's time on that session's context reads, which could otherwise run past the job's
/// end. Its control: a fresh session that starts reads the context of the window it is handed.
#[test]
fn a_fresh_session_that_cannot_start_reads_no_context() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let attempts = [
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ];
    let no_minute = verdict(
        &attempts,
        &Around {
            job_clock: Some((1000, 3600, 1100, 4570)),
            ..Around::default()
        },
    )?;
    ensure!(
        no_minute.limits == ["50"] && no_minute.context_reads.is_empty(),
        "a fresh session with no minute left read context for it: {:?} {:?} {}",
        no_minute.limits,
        no_minute.context_reads,
        no_minute.stderr
    );
    let stopped = verdict(
        &attempts,
        &Around {
            term_at: Some("pending"),
            ..Around::default()
        },
    )?;
    ensure!(
        stopped.limits == ["50"] && stopped.context_reads.is_empty(),
        "a run told to stop before its fresh session read context for it: {:?} {:?} {}",
        stopped.limits,
        stopped.context_reads,
        stopped.stderr
    );
    let started = verdict(
        &attempts,
        &Around {
            job_clock: Some((1000, 3600, 1100, 3220)),
            ..Around::default()
        },
    )?;
    ensure!(
        started.limits == ["50", "20"] && started.context_reads == [format!("{FIRST_PENDING} 60")],
        "control: a fresh session that starts did not read its window's context: {:?} {:?} {}",
        started.limits,
        started.context_reads,
        started.stderr
    );
    Ok(())
}

/// With the job's timeout set, a fresh session's context reads also end a minute before the job's
/// reserve, so a source that was quick for the first session's reads and hangs for the fresh
/// one's cannot run them past the job's end. A job that started at second 1000 with a 3,600-second
/// timeout has, at second 4330, one whole minute for a fresh session and 30 seconds for its reads:
/// the read is given 30 seconds, not 60. Its control: at second 3220 the read gets its 60.
#[test]
fn a_fresh_sessions_context_reads_end_before_the_jobs_reserve() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let attempts = [
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ];
    for (later, minutes, read) in [(4330, "1", "30"), (3220, "20", "60")] {
        let outcome = verdict(
            &attempts,
            &Around {
                job_clock: Some((1000, 3600, 1100, later)),
                ..Around::default()
            },
        )?;
        ensure!(
            outcome.limits == ["50", minutes]
                && outcome.context_reads == [format!("{FIRST_PENDING} {read}")],
            "at second {later} the fresh session's read was not given {read} seconds: {:?} {:?} {}",
            outcome.limits,
            outcome.context_reads,
            outcome.stderr
        );
    }
    Ok(())
}

/// A refused cycle still gets its one fresh session, and only a refused one: the retry that
/// finishes makes the cycle a success; a retry stopped by the time limit fails it with the time
/// limit line; a second refusal is the cycle's outcome; and a first session the time limit
/// stopped is not retried, because it was not refused.
#[test]
fn a_refused_cycle_gets_one_fresh_session_judged_like_the_first() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let after_tool = stopped_after_a_tool_call();

    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ])?;
    ensure!(
        verdict.sessions == 2,
        "a refused cycle did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_succeeded(&verdict, "the refused cycle's fresh session finished")?;

    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &after_tool,
        },
    ])?;
    ensure!(
        verdict.sessions == 2,
        "a refused cycle did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "the refused cycle's fresh session was stopped by its time limit after a tool call",
    )?;

    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 1,
            events: &refused,
        },
    ])?;
    ensure!(
        verdict.sessions == 2 && verdict.status.code() == Some(1),
        "a cycle refused twice did not fail with status 1 after two sessions ({} sessions, {}): {}",
        verdict.sessions,
        verdict.status,
        verdict.stderr
    );

    let verdict = runner_verdict(&[Attempt {
        status: 0,
        events: &after_tool,
    }])?;
    ensure!(
        verdict.sessions == 1,
        "the runner retried a session that was stopped by its time limit, not refused: {}",
        verdict.stderr
    );
    Ok(())
}

/// A termination signal that reaches the runner after a refused first session starts no fresh
/// session: neither when it arrives as that session ends, nor when it arrives while the runner
/// reads what is pending for the fresh session. The cycle fails with the first session's status,
/// and one line says the signal is why. A signal that arrived before the retry was decided starts
/// no preparation for it either, so the runner does not say it starts a fresh session.
#[test]
fn a_termination_after_a_refused_session_starts_no_fresh_session() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    for term_at in ["session", "pending"] {
        let outcome = verdict(
            &[
                Attempt {
                    status: 1,
                    events: &refused,
                },
                Attempt {
                    status: 0,
                    events: &finished,
                },
            ],
            &Around {
                term_at: Some(term_at),
                ..Around::default()
            },
        )?;
        ensure!(
            outcome.sessions == 1 && outcome.status.code() == Some(1),
            "{term_at}: the runner started {} session(s) and exited with {} after a termination \
             signal: {}{}",
            outcome.sessions,
            outcome.status,
            outcome.stdout,
            outcome.stderr
        );
        ensure!(
            outcome
                .lines_saying("termination signal; starting no fresh session")
                .len()
                == 1,
            "{term_at}: no line says the signal stopped the fresh session: {}{}",
            outcome.stdout,
            outcome.stderr
        );
        ensure!(
            (term_at == "pending") != outcome.lines_saying(FRESH_SESSION).is_empty(),
            "{term_at}: {}{}",
            outcome.stdout,
            outcome.stderr
        );
    }
    Ok(())
}

/// A session whose status file holds no number, as a write of it that failed partway leaves it,
/// counts as a failure, status 1, whatever its last message says: a cycle passes no window for it,
/// and the runner neither reads the text as a status nor stops on it. A maintenance pass's chunk
/// is judged the same way (`passes.rs`).
#[test]
fn a_session_whose_status_file_holds_no_number_fails_with_status_1() -> Result<()> {
    let cycle = finished_cycle("Handled 1 window.");
    for written in ["", "garbage\n"] {
        let outcome = verdict(
            &[Attempt {
                status: 0,
                events: &cycle,
            }],
            &Around {
                status_written: Some(written),
                ..Around::default()
            },
        )?;
        ensure!(
            outcome.status.code() == Some(1)
                && outcome.sessions == 1
                && outcome.moves.is_empty()
                && !outcome.stderr.contains("Illegal number")
                && !outcome.stderr.contains("integer expression"),
            "status file {written:?}: exit {}, {} session(s), moves {:?}: {}{}",
            outcome.status,
            outcome.sessions,
            outcome.moves,
            outcome.stdout,
            outcome.stderr
        );
    }
    Ok(())
}

/// A session the termination trap stopped has no stop reason, and the runner, which runs under
/// `set -u`, reads that as empty: the cycle fails with the session's status, starts no fresh
/// session and passes no window, rather than stopping on an unset variable.
#[test]
fn a_terminated_session_fails_the_cycle_with_its_status() -> Result<()> {
    let cycle = finished_cycle("Handled 1 window.");
    let outcome = verdict(
        &[Attempt {
            status: 143,
            events: &cycle,
        }],
        &Around {
            terminated: true,
            ..Around::default()
        },
    )?;
    ensure!(
        outcome.status.code() == Some(143)
            && outcome.sessions == 1
            && outcome.moves.is_empty()
            && !outcome.stderr.contains("parameter not set"),
        "exit {}, {} session(s), moves {:?}: {}{}",
        outcome.status,
        outcome.sessions,
        outcome.moves,
        outcome.stdout,
        outcome.stderr
    );
    Ok(())
}

/// A model turn that ended in an error other than a refusal, as the pinned omp writes one: no stop
/// details, omp's classifier id (0 for an error it could not classify, which it does not retry;
/// the failed cycle of 2026-11-03 ended on one) and, when the provider answered with one, the HTTP
/// status. The error's prose holds `SECRET`, which stands for what a provider or gateway may say
/// and the runner must never repeat.
pub(crate) fn model_error(status: Option<u16>) -> Value {
    let mut turn = json!({
        "role": "assistant", "content": [], "stopReason": "error", "errorId": 0,
        "errorMessage": format!("{} SECRET: the gateway said something odd", status.unwrap_or(0)),
        "usage": {"input": 2, "output": 3, "cacheRead": 172_972, "cacheWrite": 17_722}
    });
    if let (Some(status), Some(fields)) = (status, turn.as_object_mut()) {
        fields.insert("errorStatus".to_owned(), json!(status));
    }
    turn
}

/// A session that ran a tool and then ended on [`model_error`].
pub(crate) fn ended_on_a_model_error(status: Option<u16>) -> String {
    events(&[
        prompt(),
        tool_call("toolu_0"),
        tool_result("toolu_0", "Tree rules", false),
        model_error(status),
    ])
}

/// What the runner's line about a session a model error ended says, and what every retry line says.
pub(crate) const MODEL_ERROR: &str = "ended on a model error";
pub(crate) const FRESH_SESSION: &str = "starting one fresh session";

/// The one `run-cycle:` line saying the session ended on a model error, checked to start the fresh
/// session and to hold none of the error's prose.
fn model_error_line(verdict: &Verdict) -> Result<String> {
    let lines = verdict.lines_saying(MODEL_ERROR);
    ensure!(
        lines.len() == 1,
        "the runner did not say in one line that the session ended on a model error: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    let line = lines.first().map_or_default(|line| (*line).to_owned());
    ensure!(
        line.contains(FRESH_SESSION)
            && !verdict.stdout.contains("SECRET")
            && !verdict.stderr.contains("SECRET"),
        "the model error's line does not start a fresh session, or the runner repeated the error's \
         prose: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(line)
}

/// A cycle whose session ended on a model error that is not a refusal, an error omp gave up on,
/// gets one fresh session, as a refused cycle does, and one `run-cycle:` line naming the error's
/// class and status and none of its prose. The fresh session is judged like the first: one that
/// finishes makes the cycle a success; one the time limit stopped fails it with that line; a
/// second model error is the cycle's outcome, with status 1 and no third session.
#[test]
fn a_cycle_that_ended_on_a_model_error_gets_one_fresh_session() -> Result<()> {
    let finished = finished_cycle("Handled 2 windows.");
    let after_tool = stopped_after_a_tool_call();
    let unclassified = ended_on_a_model_error(None);
    let overloaded = ended_on_a_model_error(Some(529));
    let first_errored_then = |first: &str, second: &str| -> Result<Verdict> {
        runner_verdict(&[
            Attempt {
                status: 1,
                events: first,
            },
            Attempt {
                status: 0,
                events: second,
            },
        ])
    };

    let verdict = first_errored_then(&unclassified, &finished)?;
    ensure!(
        verdict.sessions == 2,
        "a cycle a model error ended did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a cycle a model error ended finished",
    )?;
    let line = model_error_line(&verdict)?;
    ensure!(
        line.contains("(errorClass other)"),
        "the line does not name the class of an error omp recorded no status for: {line}"
    );

    let verdict = first_errored_then(&overloaded, &finished)?;
    ensure_succeeded(
        &verdict,
        "the fresh session of a cycle an overloaded model ended finished",
    )?;
    let line = model_error_line(&verdict)?;
    ensure!(
        line.contains("(errorClass overloaded, errorStatus 529)"),
        "the line does not name the class and status of a 529: {line}"
    );

    let verdict = first_errored_then(&unclassified, &after_tool)?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "the fresh session of a cycle a model error ended was stopped by its time limit",
    )?;

    // omp can exit 0 on a session whose last turn is an error; the runner reads that session as
    // unfinished, and the model's error stopped it, so it gets its fresh session too.
    let verdict = runner_verdict(&[
        Attempt {
            status: 0,
            events: &unclassified,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ])?;
    ensure!(
        verdict.sessions == 2,
        "a session omp reported as a success but a model error ended got no fresh session: {}",
        verdict.stderr
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a cycle omp reported as a success but a model error ended finished",
    )?;

    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &unclassified,
        },
        Attempt {
            status: 1,
            events: &overloaded,
        },
    ])?;
    ensure!(
        verdict.sessions == 2
            && verdict.status.code() == Some(1)
            && verdict.lines_saying(FRESH_SESSION).len() == 1,
        "a cycle two model errors ended did not fail with status 1 after two sessions and one \
         retry ({} sessions, {}): {}",
        verdict.sessions,
        verdict.status,
        verdict.stderr
    );
    Ok(())
}

/// A refusal is a turn whose stop reason is "error" too, and it still takes the refusal's path:
/// the retry line names the refusal, never a model error.
#[test]
fn a_refusal_still_takes_the_refusal_path() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let verdict = runner_verdict(&[
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &finished,
        },
    ])?;
    ensure_succeeded(&verdict, "the refused cycle's fresh session finished")?;
    ensure!(
        verdict.sessions == 2
            && verdict.lines_saying("model refusal").len() == 1
            && verdict.lines_saying(MODEL_ERROR).is_empty(),
        "a refusal did not take the refusal's path: {}",
        verdict.stderr
    );
    Ok(())
}

/// A capture an earlier attempt of the same execution left beside the retry's transcript
/// directory, which no seal could move, is moved into that directory before the retry's session
/// writes its own capture there, so the retry never overwrites it.
#[test]
fn a_retry_keeps_the_capture_an_earlier_attempt_left_beside_its_directory() -> Result<()> {
    let refused = refused();
    let finished = finished_cycle("Handled 2 windows.");
    let old = "{\"type\":\"agent_end\",\"note\":\"the earlier attempt's events\"}\n";
    let verdict = verdict(
        &[
            Attempt {
                status: 1,
                events: &refused,
            },
            Attempt {
                status: 0,
                events: &finished,
            },
        ],
        &Around {
            old_retry_capture: Some(old),
            ..Around::default()
        },
    )?;
    ensure_succeeded(&verdict, "the refused cycle's fresh session finished")?;
    ensure!(
        verdict.sessions == 2 && verdict.retry_kept == old,
        "the retry did not keep the earlier attempt's capture in its directory (kept {:?}): {}",
        verdict.retry_kept,
        verdict.stderr
    );
    Ok(())
}

/// Two windows after [`MARKER_BEFORE`], oldest first.
const FIRST: &str = "20261102T080000Z-0001";
const SECOND: &str = "20261102T090000Z-0002";

/// A refused cycle whose retry cannot read what is pending starts no fresh session: the runner
/// cannot tell which windows that session would be handed. The cycle fails with the read's
/// status, and the window with new messages the first session's read listed, which no ledger
/// line covers, is named as waiting; the empty window after it is not.
#[test]
fn a_refused_cycle_whose_retry_cannot_read_pending_starts_no_fresh_session() -> Result<()> {
    let first_read = pending_answer(&[(FIRST, 4), (SECOND, 0)]);
    let refused = refused();
    let finished = finished("Handled 1 window.");
    let verdict = verdict(
        &[
            Attempt {
                status: 1,
                events: &refused,
            },
            Attempt {
                status: 0,
                events: &finished,
            },
        ],
        &Around {
            pending: &[&first_read, ""],
            ..Around::default()
        },
    )?;
    ensure!(
        verdict.sessions == 1
            && verdict
                .lines_saying(
                    "ctx pending failed before the retry (exit 1); starting no fresh session"
                )
                .len()
                == 1,
        "the retry started after its pending read failed, or did not say why it did not: {}",
        verdict.stderr
    );
    let waiting = verdict.lines_saying("the marker waits before it");
    ensure!(
        waiting.len() == 1 && waiting.concat().contains(FIRST),
        "the window the first session's read listed with new messages is not named as waiting, \
         alone: {waiting:?}"
    );
    ensure!(
        verdict.status.code() == Some(1) && verdict.moves.is_empty(),
        "the cycle did not fail with the read's status, or moved the marker: {} {:?}",
        verdict.status,
        verdict.moves
    );
    Ok(())
}

/// A cycle reads the marker once its session is over, to check the windows the session passed,
/// and a read that fails ends the job with that read's status and one line saying so, as a
/// pass's marker read does: whether the cycle wrote a record or not, it cannot tell which windows
/// it passed.
#[test]
fn a_cycle_that_cannot_read_the_marker_afterwards_fails_with_that_status() -> Result<()> {
    let around = Around {
        marker_read_fails: true,
        ..Around::default()
    };
    let nothing = finished("Handled 1 window.");
    let put = wrote(&[("ctx_record_put", true)], answer("Handled 1 window."));
    for (events, what) in [
        (
            &nothing,
            "the marker read after a cycle that wrote nothing failed",
        ),
        (
            &put,
            "the marker read after a cycle that wrote a record failed",
        ),
    ] {
        let failed = verdict(&[Attempt { status: 0, events }], &around)?;
        ensure_failed_saying(
            &failed,
            "ctx marker show failed after the session (exit 3)",
            what,
        )?;
        ensure!(
            failed.status.code() == Some(3),
            "{what}, and the runner did not exit with the read's status 3: {}",
            failed.status
        );
    }
    Ok(())
}

/// A marker answer the runner cannot read as JSON, such as a gateway's error page, leaves it
/// unable to tell which windows the marker passed: the cycle fails, with one line saying so,
/// rather than pass as if no window had been passed.
#[test]
fn a_cycle_whose_marker_answer_cannot_be_read_fails_saying_so() -> Result<()> {
    let nothing = finished("Handled 1 window.");
    let verdict = verdict(
        &[Attempt {
            status: 0,
            events: &nothing,
        }],
        &Around {
            marker_unreadable: true,
            ..Around::default()
        },
    )?;
    ensure_failed_saying(
        &verdict,
        "could not read the marker ctx marker show answered after the session",
        "the marker answer after the session was not JSON",
    )?;
    ensure!(
        verdict.status.code() == Some(1),
        "the runner did not exit 1: {}",
        verdict.status
    );
    Ok(())
}
