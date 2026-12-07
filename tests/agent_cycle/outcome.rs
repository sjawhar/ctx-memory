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
use crate::policy::pass_complete_line;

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

/// Runs what `run-cycle.sh` runs after its sessions, for an ingest cycle (`pass` is `None`) or a
/// maintenance pass, where the sessions it starts end as `attempts` say, in order, and the marker
/// never moves.
pub(crate) fn runner_verdict(pass: Option<&str>, attempts: &[Attempt<'_>]) -> Result<Verdict> {
    verdict(pass, attempts, &Around::default())
}

/// [`runner_verdict`], where the marker has moved once session `moved_by` (1 for the first) has
/// run, as a pass that ran `ctx marker advance` leaves it.
fn runner_verdict_moving_marker(
    pass: Option<&str>,
    attempts: &[Attempt<'_>],
    moved_by: usize,
) -> Result<Verdict> {
    verdict(
        pass,
        attempts,
        &Around {
            marker_moves: &[(moved_by, FIRST_PENDING)],
            ..Around::default()
        },
    )
}

/// The window the marker holds before the runner's sessions start.
pub(crate) const MARKER_BEFORE: &str = "20261101T000000Z-0000";

/// The one window the runner's own `ctx pending` read lists when a test names none, with one new
/// message.
pub(crate) const FIRST_PENDING: &str = "20261101T010000Z-0001";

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
}

/// The line of `run-cycle.sh` its mode selection starts with: what the script runs once its checks
/// have passed, which these tests run with its library's functions and stand-ins for the sessions.
const MODE_SELECTION: &str = "if [ \"${CTX_INGEST_MODE:-windows}\" = threads ]";

/// Runs the post-session code with what `around` sets up.
pub(crate) fn verdict(
    pass: Option<&str>,
    attempts: &[Attempt<'_>],
    around: &Around<'_>,
) -> Result<Verdict> {
    let script = runner("run-cycle.sh")?;
    let lines: Vec<&str> = script.lines().collect();
    let selection = lines
        .iter()
        .position(|line| line.starts_with(MODE_SELECTION))
        .context("run-cycle.sh has no mode selection")?;
    let after_launch = lines.get(selection..).unwrap_or_default().join("\n");
    let minutes = lines
        .iter()
        .find_map(|line| line.strip_prefix("SESSION_MINUTES="))
        .context("run-cycle.sh sets no SESSION_MINUTES")?;

    let dir = scratch("verdict")?;
    let outcome = run_after_launch(&dir, pass, minutes, &after_launch, attempts, around);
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
/// limit there as `start_session` keeps it, installs the termination trap `start_session`
/// installs, marks the session terminated as `terminate_sessions` does when `terminated-<n>` is
/// there, and sends the runner that signal as the first session ends when `term-session` is there.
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

fn run_after_launch(
    dir: &Path,
    pass: Option<&str>,
    minutes: &str,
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
. '{runner_lib}/threads.sh'
{refuse}
{validate_pending}
{complete}
{write_context}
{prepare_context}
{shell_rule}
{cycle_prompt}
{read_marker_window}
{completed_windows}
{unreadable_windows}
{share_writable}
{refuse_unreadable_windows}
{check_passed_windows}
cycle_checked_through={MARKER_BEFORE}
passed_unreadable=
SESSION_MINUTES={minutes}
AGENT_USER=ctx-agent
pass='{pass}'
windows=1
CTX_DATA_DIR="$VERDICT_DIR/data"
runner_lib='{runner_lib}'
ledger_dir="$CTX_DATA_DIR/dispositions"
execution=ctx-agent-test-1
run_name="$execution"
CTX_SESSION="$run_name"
session_dir="$CTX_DATA_DIR/agent-sessions/$run_name"
mkdir -p "$session_dir"
nonce=0123456789abcdef0123456789abcdef
prompt='The prompt the script sets before its mode selection.'
context_prompt=
CONTEXT_BYTES=49152
context_seconds_left=60
context_subjects_left=30
pending="$(cat "$VERDICT_DIR/pending-0")"
as_agent_user() {{ case "$*" in *"test -w "*context.json | *"test -w "*dispositions) return 1 ;; esac; }}
chown() {{ :; }}
timeout() {{ [ "$1" != --foreground ] || shift; shift; "$@"; }}
{ctx}
{session_stand_in}
"#,
        refuse = script_function("refuse")?,
        validate_pending = script_function("validate_pending")?,
        complete = script_function("pass_complete_line")?,
        write_context = script_function("write_context")?,
        prepare_context = script_function("prepare_context")?,
        shell_rule = script_function("shell_rule")?,
        cycle_prompt = script_function("cycle_prompt")?,
        read_marker_window = script_function("read_marker_window")?,
        completed_windows = script_function("completed_windows")?,
        unreadable_windows = script_function("unreadable_windows")?,
        share_writable = script_function("share_writable")?,
        refuse_unreadable_windows = script_function("refuse_unreadable_windows")?,
        check_passed_windows = script_function("check_passed_windows")?,
        ctx = ctx_stand_in(),
        session_stand_in = SESSION_STAND_IN,
        pass = pass.unwrap_or_default(),
        runner_lib = runner_lib().display(),
    );
    let output = Command::new("sh")
        .arg("-c")
        .arg(format!("{prelude}\n{after_launch}\n"))
        .env("VERDICT_DIR", dir)
        .output()
        .context("running run-cycle.sh's post-session code")?;
    let sessions = std::fs::read_to_string(dir.join("sessions"))
        .unwrap_or_default()
        .trim()
        .parse()
        .unwrap_or(0);
    let ledger = ledger_files(&dir.join("data/dispositions"))?;
    Ok(Verdict {
        status: output.status,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        sessions,
        retry_kept: std::fs::read_to_string(
            dir.join("data/agent-sessions/ctx-agent-test-1-retry/events.jsonl"),
        )
        .unwrap_or_default(),
        moves: std::fs::read_to_string(dir.join("moves"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect(),
        ledger,
    })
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
fn aborted_at_the_time_limit() -> Value {
    json!({
        "role": "assistant", "content": [], "stopReason": "aborted",
        "errorMessage": "Deadline exceeded"
    })
}

/// A model refusal, as the pinned omp writes one.
fn refusal() -> Value {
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
fn finished(text: &str) -> String {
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
fn stopped_after_a_tool_call() -> String {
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
        let id = format!("toolu_{index}");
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
            ("stored", json!({"exitCode": 0}))
        } else {
            (
                "refused decisions/example.md\n  quote — the quote is not in its source",
                json!({}),
            )
        };
        let content = json!([{"type": "text", "text": text}]);
        messages.extend([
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
        ]);
    }
    messages.push(last);
    events(&messages)
}

/// A maintenance pass's final report, ending with the line `ending` (none when `None`).
fn report(ending: Option<&str>) -> String {
    let body = "Checked 3 open records; changed 1.\n\n- decisions/a.md: [] -> [Ada], settled by slack:C0/1.1\n";
    match ending {
        Some(line) => format!("{body}\n{line}\n"),
        None => body.to_owned(),
    }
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
        let verdict = runner_verdict(
            None,
            &[Attempt {
                status: 0,
                events: &events,
            }],
        )?;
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
    let verdict = runner_verdict(
        None,
        &[Attempt {
            status: 1,
            events: &events,
        }],
    )?;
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
                None,
                &[Attempt { status: 0, events }],
                &Around {
                    pending: &[pending],
                    ..Around::default()
                },
            )?,
            None => runner_verdict(None, &[Attempt { status: 0, events }])?,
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
    let verdict = runner_verdict(
        None,
        &[Attempt {
            status: 0,
            events: &events,
        }],
    )?;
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
        let verdict = runner_verdict(None, &[Attempt { status: 0, events }])?;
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
        None,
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

/// A maintenance pass is done when its last message is its report and the report ends with the
/// pass's completion line, the line its prompt tells it to end with; a report with no such line,
/// or with more after it, is a pass that did not get to its end. Markdown emphasis around the
/// line is still the line.
#[test]
fn a_maintenance_pass_must_end_with_its_completion_report() -> Result<()> {
    let complete = pass_complete_line("waiting-on")?;
    let done = finished(&report(Some(&complete)));
    let emphasized = finished(&report(Some(&format!("**{complete}**"))));
    let verdict = runner_verdict(
        Some("waiting-on"),
        &[Attempt {
            status: 0,
            events: &done,
        }],
    )?;
    ensure_succeeded(&verdict, "the pass ended with its completion report")?;
    let verdict = runner_verdict(
        Some("waiting-on"),
        &[Attempt {
            status: 0,
            events: &emphasized,
        }],
    )?;
    ensure_succeeded(&verdict, "the pass ended with its completion line in bold")?;

    let no_line = finished(&report(None));
    let more_after = finished(&format!(
        "{}\nNext I will run ctx sweep.",
        report(Some(&complete))
    ));
    for (events, what) in [
        (&no_line, "the pass's report has no completion line"),
        (
            &more_after,
            "the pass's report goes on past its completion line",
        ),
    ] {
        let verdict = runner_verdict(Some("waiting-on"), &[Attempt { status: 0, events }])?;
        ensure_failed_saying(&verdict, "completion report", what)?;
    }
    Ok(())
}

/// The time limit fails a maintenance pass as it fails a cycle, with the same one line, and a pass
/// it stopped gets no retry, because it was not refused.
#[test]
fn a_maintenance_pass_its_time_limit_stopped_fails() -> Result<()> {
    let after_tool = stopped_after_a_tool_call();
    let verdict = runner_verdict(
        Some("waiting-on"),
        &[Attempt {
            status: 0,
            events: &after_tool,
        }],
    )?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "omp exited 0 after its time limit stopped the pass after a tool call",
    )?;
    ensure!(
        verdict.sessions == 1,
        "the runner retried a pass that was stopped by its time limit, not refused: {}",
        verdict.stderr
    );
    Ok(())
}

/// A refused maintenance pass gets one fresh session, as a refused cycle does: a pass moves no
/// marker, so running it again is safe. The fresh session is judged like the first, and the
/// marker is read after it too: a pass that ends with its report succeeds; a second refusal, a
/// report-less end or a moved marker fails the job. A pass whose first session moved the marker
/// gets no fresh session.
#[test]
fn a_refused_maintenance_pass_gets_one_fresh_session_judged_like_the_first() -> Result<()> {
    let pass = Some("waiting-on");
    let refused = refused();
    let done = finished(&report(Some(&pass_complete_line("waiting-on")?)));
    let no_report = finished(&report(None));
    let first_refused_then = |events: &str| -> Result<Verdict> {
        runner_verdict(
            pass,
            &[
                Attempt {
                    status: 1,
                    events: &refused,
                },
                Attempt { status: 0, events },
            ],
        )
    };

    let verdict = first_refused_then(&done)?;
    ensure!(
        verdict.sessions == 2,
        "a refused pass did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_succeeded(
        &verdict,
        "the refused pass's fresh session ended with its report",
    )?;

    let verdict = runner_verdict(
        pass,
        &[
            Attempt {
                status: 1,
                events: &refused,
            },
            Attempt {
                status: 1,
                events: &refused,
            },
        ],
    )?;
    ensure!(
        verdict.sessions == 2 && verdict.status.code() == Some(1),
        "a pass refused twice did not fail with status 1 after two sessions ({} sessions, {}): {}",
        verdict.sessions,
        verdict.status,
        verdict.stderr
    );

    let verdict = first_refused_then(&no_report)?;
    ensure!(
        verdict.sessions == 2,
        "a refused pass did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_failed_saying(
        &verdict,
        "completion report",
        "the refused pass's fresh session ended without its report",
    )?;

    let attempts = [
        Attempt {
            status: 1,
            events: &refused,
        },
        Attempt {
            status: 0,
            events: &done,
        },
    ];
    let verdict = runner_verdict_moving_marker(pass, &attempts, 2)?;
    ensure!(
        verdict.sessions == 2,
        "a refused pass did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused pass's fresh session moved the marker",
    )?;

    let verdict = runner_verdict_moving_marker(pass, &attempts, 1)?;
    ensure!(
        verdict.sessions == 1,
        "the runner gave a fresh session to a refused pass that had moved the marker: {}",
        verdict.stderr
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused pass's first session moved the marker",
    )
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

    let verdict = runner_verdict(
        None,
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
    )?;
    ensure!(
        verdict.sessions == 2,
        "a refused cycle did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_succeeded(&verdict, "the refused cycle's fresh session finished")?;

    let verdict = runner_verdict(
        None,
        &[
            Attempt {
                status: 1,
                events: &refused,
            },
            Attempt {
                status: 0,
                events: &after_tool,
            },
        ],
    )?;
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

    let verdict = runner_verdict(
        None,
        &[
            Attempt {
                status: 1,
                events: &refused,
            },
            Attempt {
                status: 1,
                events: &refused,
            },
        ],
    )?;
    ensure!(
        verdict.sessions == 2 && verdict.status.code() == Some(1),
        "a cycle refused twice did not fail with status 1 after two sessions ({} sessions, {}): {}",
        verdict.sessions,
        verdict.status,
        verdict.stderr
    );

    let verdict = runner_verdict(
        None,
        &[Attempt {
            status: 0,
            events: &after_tool,
        }],
    )?;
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
            None,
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
/// a maintenance pass fails, and the runner neither reads the text as a status nor stops on it.
#[test]
fn a_session_whose_status_file_holds_no_number_fails_with_status_1() -> Result<()> {
    let cycle = finished_cycle("Handled 1 window.");
    let pass = finished(&report(Some(&pass_complete_line("waiting-on")?)));
    for (mode, events) in [(None, &cycle), (Some("waiting-on"), &pass)] {
        for written in ["", "garbage\n"] {
            let outcome = verdict(
                mode,
                &[Attempt { status: 0, events }],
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
                "{mode:?}, status file {written:?}: exit {}, {} session(s), moves {:?}: {}{}",
                outcome.status,
                outcome.sessions,
                outcome.moves,
                outcome.stdout,
                outcome.stderr
            );
        }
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
        None,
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
fn model_error(status: Option<u16>) -> Value {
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
const MODEL_ERROR: &str = "ended on a model error";
const FRESH_SESSION: &str = "starting one fresh session";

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
        runner_verdict(
            None,
            &[
                Attempt {
                    status: 1,
                    events: first,
                },
                Attempt {
                    status: 0,
                    events: second,
                },
            ],
        )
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
    let verdict = runner_verdict(
        None,
        &[
            Attempt {
                status: 0,
                events: &unclassified,
            },
            Attempt {
                status: 0,
                events: &finished,
            },
        ],
    )?;
    ensure!(
        verdict.sessions == 2,
        "a session omp reported as a success but a model error ended got no fresh session: {}",
        verdict.stderr
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a cycle omp reported as a success but a model error ended finished",
    )?;

    let verdict = runner_verdict(
        None,
        &[
            Attempt {
                status: 1,
                events: &unclassified,
            },
            Attempt {
                status: 1,
                events: &overloaded,
            },
        ],
    )?;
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
    let verdict = runner_verdict(
        None,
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
    )?;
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

/// A maintenance pass a model error ended gets one fresh session, as a refused pass does: it moves
/// no marker, so running it again is safe, and the fresh session is judged like the first.
#[test]
fn a_maintenance_pass_that_ended_on_a_model_error_gets_one_fresh_session() -> Result<()> {
    let errored = ended_on_a_model_error(Some(503));
    let done = finished(&report(Some(&pass_complete_line("waiting-on")?)));
    let verdict = runner_verdict(
        Some("waiting-on"),
        &[
            Attempt {
                status: 1,
                events: &errored,
            },
            Attempt {
                status: 0,
                events: &done,
            },
        ],
    )?;
    ensure!(
        verdict.sessions == 2,
        "a pass a model error ended did not get its fresh session ({} sessions): {}",
        verdict.sessions,
        verdict.stderr
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a pass a model error ended finished with its report",
    )?;
    let line = model_error_line(&verdict)?;
    ensure!(
        line.contains("(errorClass server_error, errorStatus 503)"),
        "the line does not name the class and status of a 503: {line}"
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
        None,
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
        None,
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
        let failed = verdict(None, &[Attempt { status: 0, events }], &around)?;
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
        None,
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
