//! Maintenance passes: `run_pass` runs a pass over the open records in chunks (`chunk_records`),
//! up to `CTX_INGEST_WORKERS` chunk sessions at once, gives a chunk the model refused or a model
//! error ended one fresh session, reads the marker after each round, and exits 0 only when every
//! chunk completed. The runner's own functions run under `sh`, with stand-ins for `ctx` and for
//! the sessions: each chunk session leaves the events and exit status a test gives it, in the
//! shape the pinned omp writes them (`outcome.rs` builds them).

use std::path::PathBuf;
use std::process::{Command, ExitStatus};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{maintenance_passes, remove_scratch, runner_lib, scratch, script_function};
use crate::job_log::field_at as at;
use crate::outcome::{
    ended_on_a_model_error, finished, refused, stopped_after_a_tool_call, FRESH_SESSION,
    MODEL_ERROR, TIME_LIMIT,
};
use crate::policy::pass_complete_line;

/// The runner's functions a pass runs, from `run-cycle.sh` and its library.
const FUNCTIONS: &[&str] = &[
    "refuse",
    "read_marker_before",
    "check_pass_marker",
    "judge_session",
    "session_refused",
    "last_model_message",
    "last_answer_line",
    "error_class_def",
    "model_error_fields",
    "pass_complete_line",
    "shell_rule",
    "maintenance_prompt",
    "write_session_result",
    "seal_session",
    "chunk_records",
    "write_pass_context",
    "run_pass",
];

/// The execution these tests run a pass as.
const EXECUTION: &str = "pass-test";

/// Where the marker is before a pass starts, and who moved it there: another run.
const MARKER_BEFORE: &str = r#"{"version":1,"command":"marker show","data":{"marker":{"version":1,"window":"20261101T000000Z-0000","advanced_at":"2026-11-01T00:00:00Z","by":"cycle@example.com (ingest-run-1)"}}}"#;

/// What the script holds when a pass starts, past its checks: stand-ins for what reaches past
/// this machine. `ctx open --json --threads` answers the `open` file (it fails with status 4 when
/// `open-fails` is there), `ctx marker show` the `marker` file, and `ctx --json context --record
/// <path>` one item for the record, noting each call in `context-calls`; without `--json` it
/// answers text, as the CLI does. A chunk session `<run>.<key>` leaves the events of
/// `events-<key>` (`events-done` when there is none) and the status of `status-<key>` (0 when
/// there is none), notes its start and prompt, and leaves the marker as `marker-after-<key>` says
/// when that file is there, as a session that moved it would.
const PRELUDE: &str = r#"
CTX_DATA_DIR="$TEST_ROOT/data"
runner_lib="$RUNNER_LIB"
execution=pass-test
run_name="$execution"
pass="$TEST_PASS"
nonce=0123456789abcdef0123456789abcdef
AGENT_USER=ctx-agent
SESSION_MINUTES=50
CTX_INGEST_WORKERS=2
CTX_SESSION="$run_name"
running_sessions=
running_summaries=
opened_sessions=
[ -z "${TEST_PER_CHUNK-}" ] || PASS_RECORDS_PER_SESSION="$TEST_PER_CHUNK"
as_agent_user() { return 1; }
chown() { :; }
timeout() { [ "$1" != --foreground ] || shift; shift; "$@"; }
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
        jq -nc --arg path "$3" '{version:1,command:"context",data:{window:("record:"+$path),subjects:["EX-1"],items:[{ref:"EX-1",title:"Example item",status:"done",links:[]}]}}' ;;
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
    jq -nc --arg session "${session_dir##*/}" --arg prompt "$3" '{session:$session,prompt:$prompt}' >> "$TEST_ROOT/prompts"
    session_events="$TEST_ROOT/events-$session_key"
    [ -f "$session_events" ] || session_events="$TEST_ROOT/events-done"
    cp "$session_events" "$session_dir.events.json"
    if [ -f "$TEST_ROOT/status-$session_key" ]; then cp "$TEST_ROOT/status-$session_key" "$session_dir.status"; else echo 0 > "$session_dir.status"; fi
    date +%s > "$session_dir.ended"
    [ ! -f "$TEST_ROOT/marker-after-$session_key" ] || cp "$TEST_ROOT/marker-after-$session_key" "$TEST_ROOT/marker"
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
fn pass_settings() -> Result<String> {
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

    /// Runs `run_pass` for `pass`, with chunks of at most `per_chunk` records when it is given.
    pub(crate) fn run(&self, pass: &str, per_chunk: Option<usize>) -> Result<PassVerdict> {
        let functions = FUNCTIONS
            .iter()
            .map(|name| script_function(name))
            .collect::<Result<Vec<_>>>()?
            .join("\n");
        let mut command = Command::new("sh");
        command
            .args(["-eu", "-c"])
            .arg(format!(
                "{functions}\n{}\n{PRELUDE}\nstatus=0\nrun_pass || status=$?\nexit \"$status\"\n",
                pass_settings()?
            ))
            .env("TEST_ROOT", &self.root)
            .env("RUNNER_LIB", runner_lib())
            .env("TEST_PASS", pass);
        if let Some(per_chunk) = per_chunk {
            command.env("TEST_PER_CHUNK", per_chunk.to_string());
        }
        let output = command.output().context("running run_pass")?;
        Ok(PassVerdict {
            status: output.status,
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            starts: self.text("starts").lines().map(str::to_owned).collect(),
        })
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
fn record_hash(path: &str) -> String {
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
fn report(ending: Option<&str>) -> String {
    let body = "Checked 3 open records; changed 1.\n\n- decisions/a.md: [] -> [Ada], settled by slack:C0/1.1\n";
    match ending {
        Some(line) => format!("{body}\n{line}\n"),
        None => body.to_owned(),
    }
}

fn ensure_succeeded(verdict: &PassVerdict, what: &str) -> Result<()> {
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
fn ensure_failed_saying(verdict: &PassVerdict, reason: &str, what: &str) -> Result<()> {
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

fn names(keys: &[&str]) -> Vec<String> {
    keys.iter()
        .map(|key| format!("{EXECUTION}.{key}"))
        .collect()
}

/// `chunk_records` over `ctx open --json --threads`' answer listing `items`, `per_chunk` a chunk.
/// The answer goes through a file: the runner hands it to the function in a variable, which no
/// argument-length limit bounds, as a command-line argument would be.
fn chunks_of(items: &[Value], per_chunk: usize) -> Result<std::process::Output> {
    let dir = scratch("chunk-records")?;
    let answer = dir.join("open.json");
    std::fs::write(
        &answer,
        json!({"version": 1, "command": "open", "data": {"items": items}}).to_string(),
    )?;
    let output = Command::new("sh")
        .args(["-eu", "-c"])
        .arg(format!(
            "{}\n{}\n{}\nchunk_records \"$(cat \"$1\")\" \"$2\"",
            pass_settings()?,
            script_function("refuse")?,
            script_function("chunk_records")?
        ))
        .arg("sh")
        .arg(&answer)
        .arg(per_chunk.to_string())
        .output()
        .context("running chunk_records");
    remove_scratch(&dir)?;
    output
}

/// The record paths of each chunk `chunk_records` answered.
fn chunk_paths(output: &std::process::Output) -> Result<Vec<Vec<String>>> {
    ensure!(
        output.status.success(),
        "chunk_records failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let chunks: Vec<Vec<Value>> = serde_json::from_slice(&output.stdout)?;
    Ok(chunks
        .iter()
        .map(|chunk| {
            chunk
                .iter()
                .map(|record| record["path"].as_str().unwrap_or_default().to_owned())
                .collect()
        })
        .collect())
}

/// The records of one thread go to one chunk, whatever its size: a chunk takes the groups of
/// consecutive thread keys up to the chunk size, and a group larger than that is a chunk of its
/// own. A record citing several threads goes with the smallest of them, and a record that cites
/// none is a group of its own, keyed by its path. Each entry carries the path and the hash the
/// open read gave.
#[test]
fn chunk_records_keeps_the_records_of_one_thread_together() -> Result<()> {
    let mut items: Vec<Value> = (0..26)
        .map(|n| open_record(&format!("questions/t{n:02}.md"), &["echo:T"]))
        .collect();
    items.extend((0..4).map(|n| open_record(&format!("questions/u{n}.md"), &["echo:U"])));
    let chunks = chunk_paths(&chunks_of(&items, 25)?)?;
    let expected_t: Vec<String> = (0..26).map(|n| format!("questions/t{n:02}.md")).collect();
    let expected_u: Vec<String> = (0..4).map(|n| format!("questions/u{n}.md")).collect();
    ensure!(
        chunks == vec![expected_t, expected_u],
        "the 26 records of T and the 4 of U are not two chunks: {chunks:?}"
    );

    let mixed = vec![
        open_record("questions/c.md", &[]),
        open_record("questions/x.md", &["echo:W", "echo:A"]),
        open_record("questions/y.md", &["echo:A"]),
        open_record("questions/a.md", &[]),
        open_record("questions/b.md", &[]),
    ];
    let chunks = chunk_paths(&chunks_of(&mixed, 2)?)?;
    ensure!(
        chunks
            == vec![
                vec!["questions/x.md".to_owned(), "questions/y.md".to_owned()],
                vec!["questions/a.md".to_owned(), "questions/b.md".to_owned()],
                vec!["questions/c.md".to_owned()],
            ],
        "a record went to a chunk other than its smallest thread's, or thread-less records did \
         not fill chunks in path order: {chunks:?}"
    );

    let output = chunks_of(&mixed, 2)?;
    let value: Value = serde_json::from_slice(&output.stdout)?;
    ensure!(
        value.pointer("/0/0")
            == Some(&json!({"path": "questions/x.md", "sha256": record_hash("questions/x.md")})),
        "a chunk entry is not the record's path and hash alone: {value}"
    );
    Ok(())
}

/// A pass with more chunks than the runner keeps apart is refused before any session.
#[test]
fn a_pass_with_too_many_chunks_is_refused() -> Result<()> {
    let settings = pass_settings()?;
    let most: usize = settings
        .lines()
        .find_map(|line| line.strip_prefix("MAX_CHUNKS="))
        .context("passes.sh sets no MAX_CHUNKS")?
        .parse()?;
    let output = chunks_of(&separate_records(most + 1), 1)?;
    ensure!(
        !output.status.success()
            && String::from_utf8_lossy(&output.stderr).contains(&format!("{} chunks", most + 1)),
        "{} chunks were not refused: {}",
        most + 1,
        String::from_utf8_lossy(&output.stderr)
    );
    let output = chunks_of(&separate_records(most), 1)?;
    ensure!(
        output.status.success(),
        "{most} chunks were refused: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// A pass runs every chunk, as many at once as `CTX_INGEST_WORKERS` allows, logs how many open
/// records it has in how many chunks and how each chunk ended, leaves each chunk's records file
/// and result, and exits 0 only when every chunk completed: a chunk that ends without its
/// completion report fails the pass, and the other chunks still run.
#[test]
fn a_pass_runs_every_chunk_and_fails_when_one_does_not_finish() -> Result<()> {
    let rig = PassRig::new("pass-every-chunk", "waiting-on", &separate_records(3))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "every chunk ended with its report")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass did not start one session for each chunk: {:?}",
        verdict.starts
    );
    ensure!(
        verdict
            .lines_saying("waiting-on: 3 open record(s) in 3 chunk(s)")
            .len()
            == 1,
        "the pass did not log its records and chunks: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    for k in 1..=3 {
        ensure!(
            verdict
                .lines_saying(&format!("waiting-on: chunk {k} complete"))
                .len()
                == 1,
            "chunk {k}'s end is not logged: {}{}",
            verdict.stdout,
            verdict.stderr
        );
        let records = rig.session_file(&format!("{EXECUTION}.c{k}.records.json"))?;
        let path = format!("questions/q{k}.md");
        ensure!(
            records
                == json!({"pass": "waiting-on", "records": [{"path": path, "sha256": record_hash(&path)}]}),
            "chunk {k}'s records file is {records}"
        );
        let result = rig.session_file(&format!("{EXECUTION}.c{k}.result.json"))?;
        ensure!(
            at(&result, "/kind") == "chunk"
                && at(&result, "/records") == &json!([path])
                && at(&result, "/session") == &json!(format!("{EXECUTION}.c{k}"))
                && at(&result, "/status") == 0,
            "chunk {k}'s result is {result}"
        );
    }

    let rig = PassRig::new("pass-one-chunk-fails", "waiting-on", &separate_records(3))?;
    rig.session("c2", 0, &finished(&report(None)))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure!(
        !verdict.status.success() && verdict.starts == names(&["c1", "c2", "c3"]),
        "a pass one of whose chunks did not finish exited {} after {:?}: {}",
        verdict.status,
        verdict.starts,
        verdict.stderr
    );
    ensure!(
        verdict.lines_saying("waiting-on: chunk 2 failed").len() == 1
            && verdict.lines_saying("chunk 1 complete").len() == 1
            && verdict.lines_saying("chunk 3 complete").len() == 1,
        "the chunks' ends are not logged as they ended: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

/// A pass that reads context, revisit, reads each record's context from the context source
/// before its chunk starts, in one `ctx --json context --record <path> --seconds 20` per record,
/// and names the chunk's context file in the prompt; waiting-on reads none and names none.
#[test]
fn only_a_pass_that_uses_context_reads_each_records_context() -> Result<()> {
    let rig = PassRig::new("pass-context", "revisit", &separate_records(3))?;
    let verdict = rig.run("revisit", Some(2))?;
    ensure_succeeded(
        &verdict,
        "the revisit pass's chunks ended with their reports",
    )?;
    let calls: Vec<String> = rig
        .text("context-calls")
        .lines()
        .map(str::to_owned)
        .collect();
    ensure!(
        calls
            == (1..=3)
                .map(|n| format!("context --record questions/q{n}.md --seconds 20"))
                .collect::<Vec<_>>(),
        "the revisit pass did not read each record's context once: {calls:?}"
    );
    let context = rig.session_file(&format!("{EXECUTION}.c1.context.json"))?;
    ensure!(
        at(&context, "/records")
            .as_array()
            .is_some_and(|records| records.len() == 2)
            && context.pointer("/records/0/path") == Some(&json!("questions/q1.md"))
            && context.pointer("/records/0/items/0/ref") == Some(&json!("EX-1")),
        "chunk 1's context file does not hold its two records' context: {context}"
    );
    for (session, prompt) in rig.prompts()? {
        let chunk = session.trim_end_matches('r');
        ensure!(
            prompt.contains(&format!("{chunk}.records.json"))
                && prompt.contains(&format!("{chunk}.context.json"))
                && prompt.contains("skill://ctx-memory-ingest/maintenance/revisit.md"),
            "{session}'s prompt does not name its records and context files: {prompt}"
        );
    }

    let rig = PassRig::new("pass-no-context", "waiting-on", &separate_records(3))?;
    let verdict = rig.run("waiting-on", Some(2))?;
    ensure_succeeded(
        &verdict,
        "the waiting-on pass's chunks ended with their reports",
    )?;
    ensure!(
        rig.text("context-calls").is_empty(),
        "the waiting-on pass read context: {}",
        rig.text("context-calls")
    );
    for (session, prompt) in rig.prompts()? {
        ensure!(
            prompt.contains(&format!("{session}.records.json")) && !prompt.contains("context.json"),
            "{session}'s prompt names a context file, or no records file: {prompt}"
        );
    }
    Ok(())
}

/// The most bytes `runner/lib/passes.sh` lets a chunk's context file hold (`PASS_CONTEXT_BYTES`).
const PASS_CONTEXT_BYTES: usize = 196_608;

/// `count` record paths of 240 bytes each, `questions/0000-qq…q.md`, `questions/0001-qq…q.md`, …
fn long_record_paths(count: usize) -> Vec<String> {
    (0..count)
        .map(|n| format!("questions/{n:04}-{}.md", "q".repeat(240 - 18)))
        .collect()
}

/// The text of `{"records": entries}` as jq's compact output spells it, for each path `entry`
/// gives: the size a context file of those entries has.
fn context_text(paths: &[String], entry: impl Fn(&str) -> Value) -> String {
    json!({"records": paths.iter().map(|path| entry(path)).collect::<Vec<_>>()}).to_string()
}

/// Runs the revisit pass over `paths`, all citing one thread, so they are one chunk however many
/// they are, and answers the text of that chunk's context file.
fn context_file_of_one_thread(label: &str, paths: &[String]) -> Result<String> {
    let items: Vec<Value> = paths
        .iter()
        .map(|path| open_record(path, &["echo:C0EXAMPLE01/T"]))
        .collect();
    let rig = PassRig::new(label, "revisit", &items)?;
    let verdict = rig.run("revisit", None)?;
    ensure_succeeded(
        &verdict,
        "the revisit pass's one chunk ended with its report",
    )?;
    ensure!(
        verdict.starts == names(&["c1"]),
        "the records of one thread ran as more than one chunk: {:?}",
        verdict.starts
    );
    Ok(rig.text(&format!("data/agent-sessions/{EXECUTION}.c1.context.json")))
}

/// A chunk's context file stays within its bound even when dropping every item and subject is
/// not enough: 620 records of one thread, whose paths are long, still pass the bound then. Each
/// entry is then only its path and why it has no context, and the file fits.
#[test]
fn a_context_file_past_its_bound_with_no_items_or_subjects_keeps_each_path_unavailable(
) -> Result<()> {
    let paths = long_record_paths(620);
    let stripped = context_text(
        &paths,
        |path| json!({"path": path, "subjects": [], "items": [], "unavailable": "context exceeded the file limit"}),
    );
    let short = context_text(
        &paths,
        |path| json!({"path": path, "unavailable": "its context is larger than the pass allows"}),
    );
    ensure!(
        stripped.len() >= PASS_CONTEXT_BYTES && short.len() < PASS_CONTEXT_BYTES,
        "the records do not pass the bound with no items and no subjects ({} bytes) and fit with \
         only their paths ({} bytes), so this test checks nothing",
        stripped.len(),
        short.len()
    );

    let text = context_file_of_one_thread("pass-context-paths-only", &paths)?;
    ensure!(
        text.len() <= PASS_CONTEXT_BYTES,
        "the context file holds {} bytes, past its bound of {PASS_CONTEXT_BYTES}",
        text.len()
    );
    let context: Value = serde_json::from_str(&text)?;
    let expected: Value = serde_json::from_str(&short)?;
    ensure!(
        context == expected,
        "the context file is not each path with its context unavailable; its first entry: {}",
        at(&context, "/records/0")
    );
    Ok(())
}

/// When even each record's path and reason pass the bound, 700 records of one thread here, the
/// whole context file says the context is unavailable, in a few bytes: revisit.md reads a
/// record with no entry as one with no context, as context.md reads a file that is unavailable.
#[test]
fn a_context_file_whose_paths_alone_pass_its_bound_says_the_whole_context_is_unavailable(
) -> Result<()> {
    let paths = long_record_paths(700);
    let short = context_text(
        &paths,
        |path| json!({"path": path, "unavailable": "its context is larger than the pass allows"}),
    );
    ensure!(
        short.len() >= PASS_CONTEXT_BYTES,
        "the records' paths and reasons fit the bound ({} bytes), so this test checks nothing",
        short.len()
    );

    let text = context_file_of_one_thread("pass-context-unavailable", &paths)?;
    let context: Value = serde_json::from_str(&text)?;
    ensure!(
        context
            == json!({"records": [], "unavailable": "the context is larger than the pass allows"}),
        "the context file of {} bytes is not the whole context unavailable; it starts {}",
        text.len(),
        text.chars().take(300).collect::<String>()
    );
    Ok(())
}

/// A chunk session that moved the marker fails the pass, and no chunk starts after its round:
/// a pass that moved the marker skipped messages no cycle comes back to.
#[test]
fn a_pass_whose_chunk_moved_the_marker_starts_no_further_chunk() -> Result<()> {
    let rig = PassRig::new("pass-moved-marker", "waiting-on", &separate_records(3))?;
    rig.marker_after(
        "c2",
        &moved_marker(Some("agent@example.com (pass-test.c2)")),
    )?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_failed_saying(&verdict, "moved the marker", "chunk 2 moved the marker")?;
    ensure!(
        verdict.starts == names(&["c1", "c2"]),
        "a chunk started after a round whose chunk moved the marker: {:?}",
        verdict.starts
    );
    Ok(())
}

/// Another run moves the marker while a pass runs: the ingest runs beside a pass, under its own
/// lease, and its runner moves the marker past what its sessions wrote. Such a move, stamped
/// with a session that is not this pass's, is logged and becomes what the next round is checked
/// against, and the pass goes on. The control: the same move stamped with a chunk session of
/// this pass, a fresh session of one, or the pass's own run name fails the pass.
#[test]
fn a_move_by_another_run_between_rounds_is_logged_and_the_pass_goes_on() -> Result<()> {
    let rig = PassRig::new("pass-other-run", "waiting-on", &separate_records(3))?;
    let by = "agent@example.com (ingest-run-7)";
    rig.marker_after("c1", &moved_marker(Some(by)))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "only another run moved the marker")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass stopped after another run moved the marker: {:?}",
        verdict.starts
    );
    let logged =
        format!("run-cycle: waiting-on: the marker moved by another run ({by}); continuing");
    ensure!(
        verdict.lines_saying("moved by another run") == vec![logged.as_str()],
        "the other run's move is not logged once, as {logged:?}: {}{}",
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-other-run-page", "waiting-on", &separate_records(3))?;
    rig.marker_after("c2", &recorded_page("agent@example.com (ingest-run-8)"))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "only another run recorded a page")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass stopped after another run recorded a page: {:?}",
        verdict.starts
    );

    for own in [
        "agent@example.com (pass-test.c1)",
        "agent@example.com (pass-test.c2r)",
        "agent@example.com (pass-test)",
        "agent@example.com (pass-test.a1.c1)",
    ] {
        let rig = PassRig::new("pass-own-move", "waiting-on", &separate_records(3))?;
        rig.marker_after("c1", &moved_marker(Some(own)))?;
        let verdict = rig.run("waiting-on", Some(1))?;
        ensure_failed_saying(
            &verdict,
            "moved the marker",
            &format!("a move stamped {own}"),
        )?;
        ensure!(
            verdict.starts == names(&["c1", "c2"])
                && verdict.lines_saying("another run").is_empty(),
            "a move stamped {own} let the pass go on: {:?} {}",
            verdict.starts,
            verdict.stderr
        );
    }
    Ok(())
}

/// A move whose stamp names no session, or no stamp at all, cannot be told apart from one of
/// the pass's own, so it fails the pass as one would, and no chunk starts after its round.
#[test]
fn a_move_with_no_readable_stamp_fails_the_pass() -> Result<()> {
    let no_marker = json!({"version": 1, "command": "marker show", "data": {"marker": null}});
    for (what, answer) in [
        ("a move with no stamp", moved_marker(None)),
        (
            "a move stamped with no session",
            moved_marker(Some("agent@example.com")),
        ),
        ("a marker taken away", no_marker),
        ("a page stamped with no session", recorded_page("somebody")),
    ] {
        let rig = PassRig::new("pass-unstamped-move", "waiting-on", &separate_records(3))?;
        rig.marker_after("c1", &answer)?;
        let verdict = rig.run("waiting-on", Some(1))?;
        ensure_failed_saying(&verdict, "names no session", what)?;
        ensure!(
            verdict.starts == names(&["c1", "c2"]),
            "{what} let the pass go on: {:?}",
            verdict.starts
        );
    }
    Ok(())
}

/// A pass whose open records cannot be read fails with the read's own status and starts no
/// session; a tree with no open record has nothing to do and exits 0.
#[test]
fn a_pass_that_cannot_list_the_open_records_starts_no_session() -> Result<()> {
    let rig = PassRig::new("pass-open-fails", "waiting-on", &separate_records(2))?;
    std::fs::write(rig.root.join("open-fails"), "")?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.status.code() == Some(4) && verdict.starts.is_empty(),
        "a failed open read exited {} after {:?}: {}",
        verdict.status,
        verdict.starts,
        verdict.stderr
    );

    let rig = PassRig::new("pass-nothing-open", "waiting-on", &[])?;
    let verdict = rig.run("waiting-on", None)?;
    ensure_succeeded(&verdict, "no record is open")?;
    ensure!(
        verdict.starts.is_empty()
            && verdict
                .lines_saying("waiting-on: 0 open record(s) in 0 chunk(s)")
                .len()
                == 1,
        "a pass with no open record started {:?}: {}",
        verdict.starts,
        verdict.stderr
    );
    Ok(())
}

/// A chunk is done when its last message is its report and the report ends with the pass's
/// completion line, the line its prompt tells it to end with; a report with no such line, or with
/// more after it, is a chunk that did not get to its end. Markdown emphasis around the line is
/// still the line.
#[test]
fn a_maintenance_pass_must_end_with_its_completion_report() -> Result<()> {
    let complete = pass_complete_line("waiting-on")?;
    for (events, what) in [
        (
            finished(&report(Some(&complete))),
            "the pass ended with its completion report",
        ),
        (
            finished(&report(Some(&format!("**{complete}**")))),
            "the pass ended with its completion line in bold",
        ),
    ] {
        let rig = PassRig::new("pass-report", "waiting-on", &separate_records(1))?;
        rig.session("c1", 0, &events)?;
        ensure_succeeded(&rig.run("waiting-on", None)?, what)?;
    }

    for (events, what) in [
        (
            finished(&report(None)),
            "the pass's report has no completion line",
        ),
        (
            finished(&format!(
                "{}\nNext I will run ctx sweep.",
                report(Some(&complete))
            )),
            "the pass's report goes on past its completion line",
        ),
    ] {
        let rig = PassRig::new("pass-no-report", "waiting-on", &separate_records(1))?;
        rig.session("c1", 0, &events)?;
        ensure_failed_saying(&rig.run("waiting-on", None)?, "completion report", what)?;
    }
    Ok(())
}

/// The time limit fails a chunk as it fails a cycle, with the same one line, and a chunk it
/// stopped gets no fresh session, because it was not refused.
#[test]
fn a_maintenance_pass_its_time_limit_stopped_fails() -> Result<()> {
    let rig = PassRig::new("pass-time-limit", "waiting-on", &separate_records(1))?;
    rig.session("c1", 0, &stopped_after_a_tool_call())?;
    let verdict = rig.run("waiting-on", None)?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "omp exited 0 after its time limit stopped the chunk after a tool call",
    )?;
    ensure!(
        verdict.starts == names(&["c1"]),
        "the runner gave a fresh session to a chunk its time limit stopped: {:?}",
        verdict.starts
    );
    Ok(())
}

/// A refused chunk gets one fresh session, as a refused cycle does: a pass moves no marker, so
/// running a chunk again is safe. The fresh session is judged like the first, and the marker is
/// read after its round too: a chunk that ends with its report completes; a second refusal, a
/// report-less end or a moved marker fails the pass. A chunk whose first session moved the marker
/// gets no fresh session.
#[test]
fn a_refused_maintenance_pass_gets_one_fresh_session_judged_like_the_first() -> Result<()> {
    let refused = refused();
    let first_refused_then = |label: &str, events: &str| -> Result<PassVerdict> {
        let rig = PassRig::new(label, "waiting-on", &separate_records(1))?;
        rig.session("c1", 1, &refused)?;
        rig.session("c1r", 0, events)?;
        rig.run("waiting-on", None)
    };

    let complete = pass_complete_line("waiting-on")?;
    let verdict = first_refused_then("pass-refused-done", &finished(&report(Some(&complete))))?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_succeeded(
        &verdict,
        "the refused chunk's fresh session ended with its report",
    )?;
    ensure!(
        verdict.lines_saying("model refusal").len() == 1
            && verdict.lines_saying(FRESH_SESSION).len() == 1,
        "the refusal and the fresh session are not one line: {}{}",
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-refused-twice", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.session("c1r", 1, &refused)?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]) && verdict.status.code() == Some(1),
        "a chunk refused twice did not fail with status 1 after two sessions ({:?}, {}): {}",
        verdict.starts,
        verdict.status,
        verdict.stderr
    );

    let verdict = first_refused_then("pass-refused-no-report", &finished(&report(None)))?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "completion report",
        "the refused chunk's fresh session ended without its report",
    )?;

    let rig = PassRig::new("pass-refused-moved", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.marker_after(
        "c1r",
        &moved_marker(Some("agent@example.com (pass-test.c1r)")),
    )?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused chunk's fresh session moved the marker",
    )?;

    let rig = PassRig::new("pass-moved-refused", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.marker_after(
        "c1",
        &moved_marker(Some("agent@example.com (pass-test.c1)")),
    )?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1"]),
        "the runner gave a fresh session to a refused chunk that had moved the marker: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused chunk's first session moved the marker",
    )
}

/// A chunk a model error ended gets one fresh session, as a refused chunk does, with one line
/// naming the error's class and status and none of its prose; the fresh session is judged like
/// the first.
#[test]
fn a_maintenance_pass_that_ended_on_a_model_error_gets_one_fresh_session() -> Result<()> {
    let rig = PassRig::new("pass-model-error", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &ended_on_a_model_error(Some(503)))?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a chunk a model error ended did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a chunk a model error ended finished with its report",
    )?;
    let lines = verdict.lines_saying(MODEL_ERROR);
    ensure!(
        lines.len() == 1
            && lines.iter().all(|line| line.contains(FRESH_SESSION)
                && line.contains("(errorClass server_error, errorStatus 503)"))
            && !verdict.stdout.contains("SECRET")
            && !verdict.stderr.contains("SECRET"),
        "the model error is not one line naming its class and status and starting a fresh \
         session, or the runner repeated its prose: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

/// The daily pass, revisit, is one the runner knows, and it reads context: each of its chunks
/// gets a context file, named in its prompt beside the records file.
#[test]
fn the_revisit_pass_is_known_and_reads_context() -> Result<()> {
    ensure!(
        maintenance_passes()?.contains(&"revisit".to_owned()),
        "run-cycle.sh does not run the revisit pass: {:?}",
        maintenance_passes()?
    );
    let rig = PassRig::new("pass-revisit", "revisit", &separate_records(2))?;
    let verdict = rig.run("revisit", None)?;
    ensure_succeeded(&verdict, "the revisit pass's chunk ended with its report")?;
    let prompts = rig.prompts()?;
    ensure!(
        prompts.len() == 1,
        "two records of separate threads under the default chunk size are not one chunk: {prompts:?}"
    );
    for (session, prompt) in prompts {
        let context = rig.session_file(&format!("{session}.context.json"))?;
        ensure!(
            at(&context, "/records").as_array().map(Vec::len) == Some(2)
                && prompt.contains(&format!("{session}.context.json")),
            "{session} has no context file of its records, or its prompt does not name it: \
             {context} {prompt}"
        );
    }
    Ok(())
}

/// A pass's chunk results lie beside the thread workers' on the share, and `thread-report.sh`
/// read over the whole directory reports threads: a chunk's result, which names records, adds no
/// row and no cost to its total, and one with no cost does not fail it.
#[test]
fn the_thread_report_leaves_out_a_passs_chunk_results() -> Result<()> {
    let dir = scratch("thread-report-chunks")?;
    let write = |name: &str, result: &Value| -> Result<()> {
        std::fs::write(dir.join(format!("{name}.result.json")), result.to_string())?;
        Ok(())
    };
    let outcome = (|| -> Result<std::process::Output> {
        write(
            "trial-A.r1w1",
            &json!({"session": "trial-A.r1w1", "threads": ["A"], "done": [], "cost": 0.42, "started": 100, "ended": 160, "turns": 2}),
        )?;
        write(
            "pass-1.c1",
            &json!({"session": "pass-1.c1", "kind": "chunk", "threads": [], "records": ["questions/q1.md"], "done": [], "cost": 2.0, "started": 100, "ended": 400, "turns": 9}),
        )?;
        write(
            "pass-1.c2",
            &json!({"session": "pass-1.c2", "kind": "chunk", "threads": [], "records": ["questions/q2.md"], "done": [], "cost": null, "started": 100, "ended": 400, "turns": 0}),
        )?;
        Ok(Command::new("sh")
            .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
            .arg(&dir)
            .output()?)
    })();
    remove_scratch(&dir)?;
    let out = outcome?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = String::from_utf8(out.stdout)?;
    ensure!(
        rows.lines().collect::<Vec<_>>()
            == vec![
                "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
                "A\ttrial-A.r1w1\tnot-done\t0.42\t60\t2",
                "total\t\t\t0.42\t60\t2",
            ],
        "the report counted a chunk's result: {rows}"
    );
    Ok(())
}

/// A chunk session whose status file holds no number, as a write of it that failed partway
/// leaves it, counts as a failure, status 1, whatever its last message says: the pass fails, and
/// the runner neither reads the text as a status nor stops on it.
#[test]
fn a_chunk_whose_status_file_holds_no_number_fails_with_status_1() -> Result<()> {
    for written in ["", "garbage\n"] {
        let rig = PassRig::new("pass-status-garbage", "waiting-on", &separate_records(1))?;
        std::fs::write(rig.root.join("status-c1"), written)?;
        let verdict = rig.run("waiting-on", None)?;
        ensure!(
            verdict.status.code() == Some(1)
                && verdict.starts == names(&["c1"])
                && !verdict.stderr.contains("Illegal number")
                && !verdict.stderr.contains("integer expression"),
            "status file {written:?}: exit {}, sessions {:?}: {}{}",
            verdict.status,
            verdict.starts,
            verdict.stdout,
            verdict.stderr
        );
    }
    Ok(())
}

/// Another run's start-up sweep seals a transcript directory whose start stamp is older than a
/// session's time limit, which a chunk that ended early in a long round can reach while the round
/// still waits for its later chunks (a revisit round reads each chunk's context before it starts
/// it). Each chunk is waited for and judged as soon as it ends, in start order, and sealed then,
/// so a sweep while the round waits for a later chunk finds nothing left to take: a chunk that
/// finished is judged finished, and a refused one still gets its fresh session.
#[test]
fn a_chunk_another_run_seals_while_its_round_waits_is_judged_as_it_ended() -> Result<()> {
    let rig = PassRig::new("pass-sweep-finished", "waiting-on", &separate_records(2))?;
    rig.sweep_while_waiting("c2", "c1")?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "the first chunk finished before the sweep")?;
    ensure!(
        verdict.starts == names(&["c1", "c2"])
            && verdict.lines_saying("waiting-on: chunk 1 complete").len() == 1,
        "a finished chunk the sweep sealed was not judged finished ({:?}): {}{}",
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-sweep-refused", "waiting-on", &separate_records(2))?;
    rig.session("c1", 1, &refused())?;
    rig.sweep_while_waiting("c2", "c1")?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "the refused first chunk's fresh session finished")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c1r"])
            && verdict.lines_saying("model refusal").len() == 1,
        "a refused chunk the sweep sealed lost its fresh session ({:?}): {}{}",
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}
