//! The maintenance passes' harness and the builders of their inputs, shared by the pass checks
//! (`passes`) and the checks that run a pass beside other behaviour (`filesystem`,
//! `live_session`): `run_pass` and the runner functions it calls run under `sh`, with stand-ins
//! for `ctx` and for the sessions. Each chunk session leaves the events and exit status a test
//! gives it, in the shape the pinned omp writes them (`outcome.rs` builds them).

use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner_lib, scratch, script_function};
use crate::job_log::field_at as at;
use crate::outcome::{finished, TIME_LIMIT};
use crate::policy::pass_complete_line;

/// The runner's functions a pass runs, from `run-cycle.sh` and its library.
const FUNCTIONS: &[&str] = &[
    "refuse",
    "job_ctx",
    "read_marker_before",
    "check_pass_marker",
    "judge_session",
    "session_refused",
    "last_model_message",
    "answer_lines_def",
    "last_answer_line",
    "error_class_def",
    "model_error_fields",
    "pass_complete_line",
    "shell_rule",
    "maintenance_prompt",
    "write_session_result",
    "seal_session",
    "chunk_records",
    "write_pass_records",
    "bound_context",
    "write_pass_context",
    "run_pass",
];

/// The execution these tests run a pass as.
pub(crate) const EXECUTION: &str = "pass-test";

/// Where the marker is before a pass starts, and who moved it there: another run.
const MARKER_BEFORE: &str = r#"{"version":1,"command":"marker show","data":{"marker":{"version":1,"window":"20261101T000000Z-0000","advanced_at":"2026-11-01T00:00:00Z","by":"cycle@example.com (ingest-run-1)"}}}"#;

/// What the script holds when a pass starts, past its checks: stand-ins for what reaches past
/// this machine. `ctx open --json --threads` answers the `open` file (it fails with status 4 when
/// `open-fails` is there), `ctx marker show` the `marker` file, and `ctx --json context --record
/// <path>` the record's entry of `context-answers.json` when that file is there, else one item for
/// the record, noting each call in `context-calls`; without `--json` it answers text, as the CLI
/// does. The clock's `date -u +%s` is the `now` file, 0 when there is none. A chunk session
/// `<run>.<key>` leaves the events of `events-<key>` (`events-done` when there is none) and the
/// status of `status-<key>` (0 when there is none), notes its start and prompt, leaves the marker
/// as `marker-after-<key>` says when that file is there, as a session that moved it would, and
/// is stopped by a termination signal while it runs when `terminate-<key>` is there.
const PRELUDE: &str = r#"
CTX_DATA_DIR="$TEST_ROOT/data"
runner_lib="$RUNNER_LIB"
execution=pass-test
run_name="$execution"
pass="$TEST_PASS"
nonce=0123456789abcdef0123456789abcdef
AGENT_USER=ctx-agent
SESSION_MINUTES=50
SESSION_STOP_MINUTES=25
CTX_INGEST_WORKERS=2
CTX_SESSION="$run_name"
running_sessions=
running_summaries=
opened_sessions=
[ -z "${TEST_PER_CHUNK-}" ] || PASS_RECORDS_PER_SESSION="$TEST_PER_CHUNK"
as_agent_user() { return 1; }
chown() { :; }
timeout() { [ "$1" != --foreground ] || shift; shift; "$@"; }
date() { if [ "$*" = "-u +%s" ]; then cat "$TEST_ROOT/now" 2>/dev/null || echo 0; else command date "$@"; fi; }
ctx() {
    ctx_json=
    [ "${1-}" != --json ] || { ctx_json=1; shift; }
    case "$*" in
    'open --json --threads')
        if [ -f "$TEST_ROOT/open-fails" ]; then echo '{"error":"the server could not be reached"}'; return 4; fi
        cat "$TEST_ROOT/open" ;;
    'marker show --json') cat "$TEST_ROOT/marker" ;;
    'context --record '*)
        printf '%s\n' "$*" >> "$TEST_ROOT/context-calls"
        [ -n "$ctx_json" ] || { echo "record:$3: 1 item (EX-1)"; return 0; }
        if [ -f "$TEST_ROOT/context-answers.json" ]; then
            jq -c --arg path "$3" '{version:1,command:"context",data:.[$path]}' "$TEST_ROOT/context-answers.json"
        else
            jq -nc --arg path "$3" '{version:1,command:"context",data:{window:("record:"+$path),subjects:["EX-1"],items:[{ref:"EX-1",title:"Example item",status:"done",links:[]}]}}'
        fi ;;
    *) echo '{"data":{}}' ;;
    esac
}
start_session() {
    session_dir="$1"
    mkdir -p "$session_dir"
    : > "$session_dir/.started"
    printf '%s\n' "$2" > "$session_dir.minutes"
    session_key="${session_dir##*/}"
    session_key="${session_key#"$run_name".}"
    printf '%s\n' "${session_dir##*/}" >> "$TEST_ROOT/starts"
    printf '%s %s\n' "${session_dir##*/}" "${4-}" >> "$TEST_ROOT/stops"
    jq -nc --arg session "${session_dir##*/}" --arg prompt "$3" '{session:$session,prompt:$prompt}' >> "$TEST_ROOT/prompts"
    session_events="$TEST_ROOT/events-$session_key"
    [ -f "$session_events" ] || session_events="$TEST_ROOT/events-done"
    cp "$session_events" "$session_dir.events.json"
    if [ -f "$TEST_ROOT/status-$session_key" ]; then cp "$TEST_ROOT/status-$session_key" "$session_dir.status"; else echo 0 > "$session_dir.status"; fi
    date +%s > "$session_dir.ended"
    [ ! -f "$TEST_ROOT/marker-after-$session_key" ] || cp "$TEST_ROOT/marker-after-$session_key" "$TEST_ROOT/marker"
    if [ -f "$TEST_ROOT/terminate-$session_key" ]; then run_terminated=1; : > "$session_dir.terminated"; fi
    running_sessions="${running_sessions-}
$$ $session_dir"
}
# While the runner waits for chunk session <key>, another run's start-up sweep seals the
# directory of the chunk `sweep-while-waiting-<key>` names, as it seals one whose start stamp is
# older than a session's time limit: it moves the capture into the directory.
sweep_while_waiting() {
    waiting_key="${1##*/}"
    waiting_key="${waiting_key#"$run_name".}"
    [ -f "$TEST_ROOT/sweep-while-waiting-$waiting_key" ] || return 0
    swept="$CTX_DATA_DIR/agent-sessions/$run_name.$(cat "$TEST_ROOT/sweep-while-waiting-$waiting_key")"
    [ ! -e "$swept.events.json" ] || mv "$swept.events.json" "$swept/events.jsonl"
}
wait_session() {
    sweep_while_waiting "$1"
    running_sessions="$(printf '%s\n' "${running_sessions-}" | grep -vxF "$$ $1" || :)"
}
wait_sessions() {
    while read -r waiting_pid waiting_dir; do
        [ -n "$waiting_pid" ] || continue
        sweep_while_waiting "$waiting_dir"
    done <<EOF
${running_sessions-}
EOF
    running_sessions=
}
"#;

/// The settings of `runner/lib/passes.sh`, its lines that set an upper-case name, so a test runs
/// the pass with the script's own chunk size, context passes and bounds.
pub(crate) fn pass_settings() -> Result<String> {
    let path = runner_lib().join("passes.sh");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .filter(|line| {
            line.split_once('=').is_some_and(|(name, _)| {
                !name.is_empty() && name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
            })
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

/// A pass run's scratch directory, what its stand-ins read and what the run left there.
pub(crate) struct PassRig {
    pub(crate) root: PathBuf,
}

/// How a pass run ended.
pub(crate) struct PassVerdict {
    pub(crate) status: ExitStatus,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    /// The chunk sessions it started, in order, by name.
    pub(crate) starts: Vec<String>,
}

impl PassVerdict {
    /// The `run-cycle:` lines on standard output and standard error that hold `needle`.
    pub(crate) fn lines_saying(&self, needle: &str) -> Vec<&str> {
        self.stdout
            .lines()
            .chain(self.stderr.lines())
            .filter(|line| line.starts_with("run-cycle: ") && line.contains(needle))
            .collect()
    }
}

impl PassRig {
    /// A rig whose open records are `items` and whose chunk sessions all end with pass `pass`'s
    /// report unless a test says otherwise.
    pub(crate) fn new(label: &str, pass: &str, items: &[Value]) -> Result<Self> {
        let root = scratch(label)?;
        let rig = Self { root };
        std::fs::create_dir_all(rig.root.join("data/agent-sessions"))?;
        std::fs::write(rig.root.join("marker"), MARKER_BEFORE)?;
        std::fs::write(
            rig.root.join("open"),
            json!({"version": 1, "command": "open", "data": {"items": items}}).to_string(),
        )?;
        std::fs::write(
            rig.root.join("events-done"),
            finished(&report(Some(&pass_complete_line(pass)?))),
        )?;
        Ok(rig)
    }

    /// Chunk session `key` (`c1`, `c1r`, …) ends with omp's exit status `status` and `events`.
    pub(crate) fn session(&self, key: &str, status: i32, events: &str) -> Result<()> {
        std::fs::write(self.root.join(format!("events-{key}")), events)?;
        std::fs::write(self.root.join(format!("status-{key}")), status.to_string())?;
        Ok(())
    }

    /// While the runner waits for chunk session `key`, another run's sweep seals chunk
    /// session `swept`'s directory.
    pub(crate) fn sweep_while_waiting(&self, key: &str, swept: &str) -> Result<()> {
        std::fs::write(self.root.join(format!("sweep-while-waiting-{key}")), swept)?;
        Ok(())
    }

    /// Once chunk session `key` has run, `ctx marker show` answers `answer`.
    pub(crate) fn marker_after(&self, key: &str, answer: &Value) -> Result<()> {
        std::fs::write(
            self.root.join(format!("marker-after-{key}")),
            answer.to_string(),
        )?;
        Ok(())
    }

    /// The pass runs on UTC day `day`: the clock reads its first second.
    pub(crate) fn on_day(&self, day: u64) -> Result<()> {
        std::fs::write(self.root.join("now"), (day * 86_400).to_string())?;
        Ok(())
    }

    /// A termination signal reaches the run while chunk session `key` runs.
    pub(crate) fn terminate_during(&self, key: &str) -> Result<()> {
        std::fs::write(self.root.join(format!("terminate-{key}")), "")?;
        Ok(())
    }

    /// The context source answers `answers[path]` for each record's context read.
    pub(crate) fn context_answers(&self, answers: &Value) -> Result<()> {
        std::fs::write(self.root.join("context-answers.json"), answers.to_string())?;
        Ok(())
    }

    /// Runs `run_pass` for `pass`, with chunks of at most `per_chunk` records when it is given.
    pub(crate) fn run(&self, pass: &str, per_chunk: Option<usize>) -> Result<PassVerdict> {
        let output = self
            .command(pass, per_chunk, "")?
            .output()
            .context("running run_pass")?;
        Ok(PassVerdict {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            starts: self.text("starts").lines().map(str::to_owned).collect(),
        })
    }

    /// The `sh` command that runs `run_pass` for `pass`, with chunks of at most `per_chunk`
    /// records when it is given, and `definitions` after the stand-ins: a runner function defined
    /// there takes its stand-in's place.
    pub(crate) fn command(
        &self,
        pass: &str,
        per_chunk: Option<usize>,
        definitions: &str,
    ) -> Result<Command> {
        let functions = FUNCTIONS
            .iter()
            .map(|name| script_function(name))
            .collect::<Result<Vec<_>>>()?
            .join("\n");
        let mut command = Command::new("sh");
        command
            .args(["-eu", "-c"])
            .arg(format!(
                "{functions}\n{}\n{PRELUDE}\n{definitions}\nstatus=0\nrun_pass || status=$?\nexit \"$status\"\n",
                pass_settings()?
            ))
            .env("TEST_ROOT", &self.root)
            .env("RUNNER_LIB", runner_lib())
            .env("TEST_PASS", pass);
        if let Some(per_chunk) = per_chunk {
            command.env("TEST_PER_CHUNK", per_chunk.to_string());
        }
        Ok(command)
    }

    /// What the rig's file `name` holds, empty when there is none.
    pub(crate) fn text(&self, name: &str) -> String {
        std::fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    /// The JSON the pass left at `data/agent-sessions/<name>`.
    pub(crate) fn session_file(&self, name: &str) -> Result<Value> {
        let path = self.root.join("data/agent-sessions").join(name);
        serde_json::from_str(
            &std::fs::read_to_string(&path)
                .with_context(|| format!("reading {}", path.display()))?,
        )
        .with_context(|| format!("parsing {}", path.display()))
    }

    /// Each prompt the pass started a chunk session with, by session name.
    pub(crate) fn prompts(&self) -> Result<Vec<(String, String)>> {
        self.text("prompts")
            .lines()
            .map(|line| {
                let value: Value = serde_json::from_str(line)?;
                Ok((
                    at(&value, "/session")
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                    at(&value, "/prompt")
                        .as_str()
                        .unwrap_or_default()
                        .to_owned(),
                ))
            })
            .collect()
    }
}

impl Drop for PassRig {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.root);
    }
}

/// The hash an open record at `path` is listed with in these tests: 64 hex digits, one path's
/// own.
pub(crate) fn record_hash(path: &str) -> String {
    let hash: u64 = path.bytes().map(u64::from).sum();
    format!("{hash:064x}")
}

/// An open record as `ctx open --json --threads` lists it, citing `threads`.
pub(crate) fn open_record(path: &str, threads: &[&str]) -> Value {
    json!({
        "path": path, "sha256": record_hash(path), "kind": "question", "status": "open",
        "owner": null, "waiting_on": [], "tracked_by": [], "deadline": null,
        "days_overdue": null, "title": path, "threads": threads
    })
}

/// Open records `questions/q1.md`, `questions/q2.md`, … , each citing a thread of its own.
pub(crate) fn separate_records(count: usize) -> Vec<Value> {
    (1..=count)
        .map(|n| {
            open_record(
                &format!("questions/q{n}.md"),
                &[&format!("echo:C0EXAMPLE01/{n}")],
            )
        })
        .collect()
}

/// `ctx marker show`'s answer once a session stamped `by` (no stamp when `None`) moved the marker
/// to a later window.
pub(crate) fn moved_marker(by: Option<&str>) -> Value {
    let mut marker = json!({"version": 1, "window": "20261101T010000Z-0001", "advanced_at": "2026-11-01T01:00:00Z"});
    if let (Some(by), Some(fields)) = (by, marker.as_object_mut()) {
        fields.insert("by".to_owned(), json!(by));
    }
    json!({"version": 1, "command": "marker show", "data": {"marker": marker}})
}

/// `ctx marker show`'s answer once a session stamped `by` recorded a page of the window after an
/// unmoved marker.
pub(crate) fn recorded_page(by: &str) -> Value {
    let mut answer: Value = serde_json::from_str(MARKER_BEFORE).unwrap_or_default();
    if let Some(data) = answer.get_mut("data").and_then(Value::as_object_mut) {
        data.insert(
            "page".to_owned(),
            json!({"version": 1, "window": "20261101T010000Z-0001", "worked": 3, "recorded_at": "2026-11-01T01:00:00Z", "by": by}),
        );
    }
    answer
}

/// A maintenance pass's final report, ending with the line `ending` (none when `None`).
pub(crate) fn report(ending: Option<&str>) -> String {
    let body = "Checked 3 open records; changed 1.\n\n- decisions/a.md: [] -> [Ada], settled by slack:C0/1.1\n";
    match ending {
        Some(line) => format!("{body}\n{line}\n"),
        None => body.to_owned(),
    }
}

pub(crate) fn ensure_succeeded(verdict: &PassVerdict, what: &str) -> Result<()> {
    ensure!(
        verdict.status.success(),
        "{what}, yet the pass exited with {}: {}{}",
        verdict.status,
        verdict.stdout,
        verdict.stderr
    );
    ensure!(
        verdict.lines_saying(TIME_LIMIT).is_empty(),
        "{what}, yet the runner says a session stopped at its time limit: {}",
        verdict.stderr
    );
    Ok(())
}

/// The pass failed, with exactly one `run-cycle:` line holding `reason`.
pub(crate) fn ensure_failed_saying(verdict: &PassVerdict, reason: &str, what: &str) -> Result<()> {
    ensure!(
        !verdict.status.success(),
        "{what}, yet the pass exited 0: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    let lines = verdict.lines_saying(reason);
    ensure!(
        lines.len() == 1,
        "{what}, and the runner should say so in one line holding {reason:?}; it wrote: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

pub(crate) fn names(keys: &[&str]) -> Vec<String> {
    keys.iter()
        .map(|key| format!("{EXECUTION}.{key}"))
        .collect()
}
