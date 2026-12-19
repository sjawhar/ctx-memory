//! The thread runner's harness and the builders of its inputs, shared by the thread-mode checks
//! (`threads`), the note checks (`thread_notes`) and the trial's report check (`trial`): the
//! runner's own thread functions run under `sh`, with stand-ins for `ctx` and the sessions.

use std::path::PathBuf;
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, runner, runner_lib, scratch, script_function};

/// Numbers the script files `Harness::command` writes, so that no two commands share one.
static HARNESS_SCRIPTS: AtomicUsize = AtomicUsize::new(0);

const FUNCTIONS: &[&str] = &[
    "assign_threads",
    "thread_result",
    "lock_session",
    "lock_round_workers",
    "session_family_is_live",
    "lock_readable_sessions",
    "report_unbalanced_wrappers",
    "review_items",
    "review_inputs",
    "review_isolation_check",
    "review_prompt",
    "review_minutes_left",
    "review_count_attempts",
    "requeue_unjudged_reviews",
    "review_result",
    "review_phase",
    "seal_session",
    "session_is_live",
    "model_error_fields",
    "drop_missing_thread_records",
    "thread_dispositions",
    "ledger_complete",
    "undisposed",
    "window_gaps",
    "passable_windows",
    "marker_action",
    "write_dispositions",
    "drop_missing_records",
    "missing_records",
    "report_waiting_reviews",
    "drainable_reviews",
    "last_model_message",
    "answer_lines_def",
    "last_answer_line",
    "accepted_changes_def",
    "window_result_lines",
    "load_thread_state",
    "save_thread_state",
    "prune_thread_state",
    "done_thread_keys",
    "update_thread_state",
    "drop_stale_notes",
    "merge_thread_notes",
    "report_blocked_threads",
    "write_thread_context",
    "bound_context",
    "worker_prompt",
    "write_session_result",
    "run_cross_steps",
    "run_cross_chunk",
    "report_note_acks",
    "note_sessions_add",
    "note_session",
    "cross_chunk_failed",
    "cross_chunk_name",
    "thread_session_fields",
    "run_thread_round",
    "run_threads",
    "cross_complete_line",
    "cross_prompt",
    "cite_source_time",
    "cite_gate_candidates",
    "cite_gate_failures",
    "run_cite_gate",
    "run_cross_thread",
    "cross_result",
    "finalize_handoffs",
    "read_thread_pending",
    "read_replay_threads",
    "release_thread",
    "session_refused",
    "report_refused_session",
    "shell_rule",
    "record_changes",
    "sweep_findings",
    "refuse",
    "judge_session",
    "error_class_def",
    "job_ctx",
    "read_marker_before",
    "check_session_marker",
    "move_marker",
    "read_marker_window",
    "report_backlog",
    "validate_pending",
];

pub(super) fn thread(key: &str, count: usize, windows: &[&str]) -> Value {
    json!({"thread_key":key,"new_pointers":(0..count).map(|n|format!("{key}/{n}")).collect::<Vec<_>>(),
        "windows":windows,"records":[],"stored_messages":count,"streams":["example"]})
}

pub(super) fn field<'a>(value: &'a Value, pointer: &str) -> Result<&'a Value> {
    value
        .pointer(pointer)
        .with_context(|| format!("missing {pointer} in {value}"))
}

pub(super) struct Harness {
    pub(super) root: PathBuf,
}

const THREAD_PRELUDE: &str = r#"
CTX_DATA_DIR="$TEST_ROOT/data"
runner_lib="$RUNNER_LIB"
ledger_dir="$CTX_DATA_DIR/dispositions"
thread_state_file="$CTX_DATA_DIR/agent-sessions/thread-state.json"
execution=trial-test
run_name="$execution"
AGENT_USER=ctx-agent
SESSION_MINUTES=50
WORKER_MINUTES=25
CROSS_MINUTES=15
MIN_WORKER_MINUTES=10
REVIEW_MINUTES=15
REVIEW_RESERVE_MINUTES=10
MIN_REVIEW_MINUTES=5
REVIEW_RECORDS_PER_SESSION=8
RUN_MINUTES=50
MAX_ROUNDS=9
LAST_ROUND=99
MAX_ROUND_REVIEWS=999
MESSAGES_PER_SESSION=150
CTX_INGEST_WORKERS=4
CTX_REVIEW_WORKERS=$((3 * CTX_INGEST_WORKERS))
CTX_THREADS_PER_SESSION=8
replay_file=
replay_mode=false
worker_minutes=25
pass=
status=0
run_failed=0
reported_blocked='[]'
round_context_seconds_left=300
round_session_dirs=
cycle_checked_through=
passed_unreadable=
CTX_SESSION="$run_name"
CTX_INGEST_MODE=threads
nonce=0123456789abcdef0123456789abcdef
HOME="$TEST_ROOT/home"
TMPDIR="$TEST_ROOT/tmp"
export HOME TMPDIR
mkdir -p "$HOME" "$TMPDIR"
XDG_DATA_HOME="$TEST_ROOT/xdg/data"
XDG_STATE_HOME="$TEST_ROOT/xdg/state"
XDG_CACHE_HOME="$TEST_ROOT/xdg/cache"
mkdir -p "$XDG_DATA_HOME/omp" "$XDG_STATE_HOME/omp" "$XDG_CACHE_HOME/omp"
getent() {
    if [ "$#" -eq 2 ] && [ "$1" = passwd ] && [ "$2" = "$AGENT_USER" ]; then
        printf '%s:x:1000:1000::%s:/bin/sh\n' "$AGENT_USER" "$HOME"
    else
        command getent "$@"
    fi
}
as_agent_user() {
    if [ "${1-}" = env ] && [ "${2-}" = LC_ALL=C ]; then shift 2; fi
    case "${1-} ${2-}" in
    '/usr/bin/test -w') return 1 ;;
    '/usr/bin/test -r') [ -n "$(find "$3" -maxdepth 0 -perm -004 -print)" ] ;;
    '/usr/bin/test -x') [ -n "$(find "$3" -maxdepth 0 -perm -001 -print)" ] ;;
    # The scan's find, judged by the others' mode bits. A test that does not run as root runs as
    # one user that owns every file, root's included, and find's -readable and -user judge only
    # for the user that runs it, so the runner's own find cannot tell here what ctx-agent could
    # read. This copy covers the round's plumbing; the runner's own find and grep run in
    # threads::review_hardening::the_runners_own_scan_finds_a_verdict_line and the as-root tests.
    'find '*)
        find "$2" \( -type d -name '*.inputs' -prune \) -o \( -type d ! -perm -005 -prune \) -o \
            \( -type f -perm -004 -exec sh -c '
                grep -lE "record-review[[:space:]]*\{" "$@" | sed "s/^/verdict /"
            ' sh {} + \) ;;
    # `ls -A` lists a directory only when its mode lets others list and enter it; a file it names
    # whatever the file's mode, as long as the directory above it can be entered.
    'ls -A')
        if [ -d "$3" ]; then [ -n "$(find "$3" -maxdepth 0 -perm -005 -print)" ] || return 1; fi
        "$@" ;;
    *) "$@" ;;
    esac
}
chown() { :; }
timeout() { [ "$1" != --foreground ] || shift; shift; "$@"; }
check_passed_windows() { :; }
date() {
    if [ "$*" = +%s ]; then cat "$TEST_ROOT/clock" 2>/dev/null || echo 100; else command date "$@"; fi
}
ctx() {
    printf '%s\n' "$*" >> "$TEST_ROOT/calls"
    printf '%s %s\n' "${CTX_SESSION-}" "$*" >> "$TEST_ROOT/ctx-sessions"
    [ "${1-}" != --json ] || shift
    case "$*" in
    *pending*)
        if [ -f "$TEST_ROOT/pending-answers" ]; then
            q=$(cat "$TEST_ROOT/reads" 2>/dev/null || echo 0)
            echo $((q+1)) > "$TEST_ROOT/reads"
            jq -c --argjson n "$q" '.[$n] // {"data":{"windows":[],"threads":[]}}' "$TEST_ROOT/pending-answers"
        else cat "$TEST_ROOT/pending"; fi ;;
    'thread '*)
        [ ! -f "$TEST_ROOT/thread-lookup-fails" ] || return 1
        if [ -f "$TEST_ROOT/thread-answer" ]; then cat "$TEST_ROOT/thread-answer"; else
            pointer="$2"; [ "$pointer" != --json ] || pointer="$3"
            key=
            if [ -f "$TEST_ROOT/pending" ]; then
                key=$(jq -r --arg p "$pointer" '[.data.threads[]? | select(.thread_key==$p or any(.new_pointers[]?; .==$p)) | .thread_key] | first // empty' "$TEST_ROOT/pending")
            fi
            if [ -z "$key" ]; then
                case "$pointer" in
                echo:*/*) key="${pointer%/*}" ;;
                github:*#*/*) key="${pointer%/*}"; key="${key%/*}" ;;
                *) key="$pointer" ;;
                esac
            fi
            jq -nc --arg input "$pointer" --arg key "$key" '{data:{threads:[{input:$input,thread_key:$key}]}}'
        fi ;;
    'rules '*) if [ -f "$TEST_ROOT/rules" ]; then cat "$TEST_ROOT/rules"; else echo '{"data":{"cycle_log":null}}'; fi ;;
    *'marker show'*) cat "$TEST_ROOT/marker" ;;
    'marker advance '*) jq -n --arg w "$3" '{data:{marker:{window:$w}}}' > "$TEST_ROOT/marker" ;;
    'marker page '*) jq -n --arg w "$3" --arg p "$4" '{data:{marker:{window:$w,page:{ends_at:$p}}}}' > "$TEST_ROOT/marker" ;;
    'record show '*missing*) return 1 ;;
    'record show '*)
        if [ -f "$TEST_ROOT/missing-records" ] && jq -e --arg path "$3" 'index($path)!=null' "$TEST_ROOT/missing-records" >/dev/null; then
            jq -nc --arg path "$3" '{version:1,command:"record show",error:{message:($path+" names no record of this tree")}}'
            return 2
        fi
        if [ -f "$TEST_ROOT/transient-records" ] && jq -e --arg path "$3" 'index($path)!=null' "$TEST_ROOT/transient-records" >/dev/null; then
            printf '%s\n' '{"error":{"message":"server unavailable"}}'
            return 1
        fi
        if [ -f "$TEST_ROOT/record-cites" ]; then cat "$TEST_ROOT/record-cites"; else printf '%s\n' '{"data":{"cites":[]}}'; fi ;;
    'resolve '*)
        if [ -f "$TEST_ROOT/resolve-real" ]; then
            CTX_DATA_DIR="$TEST_ROOT/data-versions" CTX_STATE_DIR="$TEST_ROOT/state-versions" \
                "$TEST_CTX_BIN" --memory "$TEST_ROOT/tree-versions" --json resolve "$2"
            return $?
        fi
        [ -f "$TEST_ROOT/source-times" ] || return 1
        jq -e -c --arg p "$2" '.[$p] // error("unreadable")' "$TEST_ROOT/source-times" ;;
    *context*) printf '%s\n' '{"data":{"subjects":[],"items":[]}}' ;;
    sweep*)
        if [ -f "$TEST_ROOT/sweep-fails" ]; then
            if [ "$(cat "$TEST_ROOT/sweep-fails")" = true ]; then echo '{"data":{"findings":["planted"]}}'; else cat "$TEST_ROOT/sweep-fails"; fi
            return 1
        fi ;;
    *) printf '%s\n' '{"data":{}}' ;;
    esac
}
start_session() {
    session_dir="$1"
    mkdir -p "$session_dir"
    : > "$session_dir/.started"
    printf '%s\n' "$2" > "$session_dir.minutes"
    printf '%s\n' "start ${session_dir##*/}" >> "$TEST_ROOT/calls"
    printf '%s %s\n' "${session_dir##*/}" "${4-}" >> "$TEST_ROOT/stops"
    printf '%s\n' "$3" > "$TEST_ROOT/${session_dir##*/}-prompt"
    n=$(cat "$TEST_ROOT/starts" 2>/dev/null || echo 0)
    echo $((n + 1)) > "$TEST_ROOT/starts"
    answer=$(jq -c --argjson n "$n" '.[$n] // {}' "$TEST_ROOT/answers")
    case "${session_dir##*/}" in *v[0-9]*)
      answer=$(printf '%s\n' "$answer" | jq -c --slurpfile review "$session_dir.inputs/review.json" '
        .text //= (([$review[0].records[] | "review-verdict "+({record:.,verdict:"confirmed",reason:"current",evidence:["echo:C0EXAMPLE01/1"]}|tojson)] +
          ["review-result "+({reviewed:$review[0].records}|tojson)]) | join("\n"))')
      if [ -f "$TEST_ROOT/on-review-start" ]; then sh "$TEST_ROOT/on-review-start" "$session_dir" "$answer"; fi ;;
    esac
    case "${session_dir##*/}" in *x | *xr | *x[1-9]* | *g | *gr)
      answer=$(printf '%s\n' "$answer" "$round_notes" | jq -cs '
        .[0] as $answer | .[1] as $notes | $answer
        | .text //= ("cross-thread-result "+({applied:[$notes[]|select(.record|IN($answer.written[]?))|{thread,record,pointer}+(if has("for") then {for} else {} end)],declined:[]}|tojson)+"\ncross-thread step complete")') ;;
    esac
    if printf '%s' "$answer" | jq -e 'has("elapsed")' >/dev/null; then
        printf '%s' "$answer" | jq -r '.elapsed+100' > "$TEST_ROOT/clock"
    fi
    printf '%s' "$answer" | jq -c '. as $answer | .written[]? | . as $path |
        {type:"tool_execution_start",toolName:"ctx_record_put",toolCallId:$path,args:{records:[{path:$path}]}},
        {type:"tool_execution_end",toolName:"ctx_record_put",toolCallId:$path,isError:($answer.write_error//false),result:{details:{changes:($answer.write_changes//[{path:$path,changed:true}]|map(select(.path==$path)))}}}' > "$session_dir.events.json"
    case "${session_dir##*/}" in
    *v[0-9]*)
      printf '%s\n' "$answer" | jq -c '
        . as $answer | {type:"message_end",message:({role:"assistant",stopReason:($answer.stop//"stop"),
          content:[{type:"text",text:$answer.text}],usage:{cost:{total:0.4}}}
          + (if $answer.refused == true then {stopDetails:{category:"reasoning_extraction",explanation:"blocked",type:"refusal"}} else {} end)
          + (if $answer | has("errorStatus") then {errorStatus:$answer.errorStatus} else {} end))}' >> "$session_dir.events.json" ;;
    *)
      printf '%s\n' "$answer" | jq -c --slurpfile assignment "$session_dir.threads.json" '
        . as $answer
        | ($assignment[0].threads | map(select((.thread_key | IN($answer.done[]?)) or (($answer | has("done")) | not)))) as $selected
        | {done:[$selected[] | {thread:.thread_key,dispositions:(if (.new_pointers|length)>0 then [{reason:"nothing-new",pointers:.new_pointers}] else [] end)}],notes:($answer.notes//[])} as $result
        | {type:"message_end",message:({role:"assistant",stopReason:($answer.stop//"stop"),
          content:[{type:"text",text:($answer.text//("thread-result "+($result|tojson)))}],usage:{cost:{total:0.4}}}
          + (if $answer.refused == true then {stopDetails:{category:"reasoning_extraction",explanation:"blocked",type:"refusal"}} else {} end)
          + (if $answer | has("errorStatus") then {errorStatus:$answer.errorStatus} else {} end))}' >> "$session_dir.events.json" ;;
    esac
    printf '%s\n' "$answer" | jq -r '.exit // 0' > "$session_dir.status"
    if [ "$(printf '%s' "$answer" | jq -r '.terminated//false')" = true ]; then
        : > "$session_dir.terminated"
    fi
    date +%s > "$session_dir.ended"
    if [ -f "$TEST_ROOT/after-session" ]; then sh "$TEST_ROOT/after-session" "$session_dir" "$answer"; fi
    if [ "$(printf '%s' "$answer" | jq -r '.moves_marker // false')" = true ]; then
        printf '%s\n' '{"data":{"marker":{"window":"w9"}}}' > "$TEST_ROOT/marker"
    fi
}
wait_sessions() { :; }
pending=$(cat "$TEST_ROOT/pending" 2>/dev/null || echo '{"data":{"windows":[],"threads":[]}}')
load_thread_state
"#;
impl Harness {
    pub(super) fn new(label: &str) -> Result<Self> {
        let root = scratch(label)?;
        std::fs::create_dir_all(root.join("data/agent-sessions"))?;
        std::fs::create_dir_all(root.join("data/dispositions"))?;
        std::fs::write(root.join("answers"), "[]")?;
        std::fs::write(root.join("marker"), r#"{"data":{"marker":null}}"#)?;
        Ok(Self { root })
    }

    pub(super) fn put(&self, name: &str, value: &Value) -> Result<()> {
        std::fs::write(self.root.join(name), value.to_string())?;
        Ok(())
    }

    pub(super) fn get(&self, name: &str) -> Result<Value> {
        serde_json::from_str(&std::fs::read_to_string(self.root.join(name))?).map_err(Into::into)
    }

    pub(super) fn calls(&self) -> String {
        std::fs::read_to_string(self.root.join("calls")).unwrap_or_default()
    }

    pub(super) fn command(&self, body: &str) -> Result<Command> {
        let functions = FUNCTIONS
            .iter()
            .map(|name| script_function(name))
            .collect::<Result<Vec<_>>>()?
            .join("\n");
        let threads = runner("lib/threads.sh")?;
        let mut settings = Vec::new();
        for name in [
            "CROSS_RECORDS_PER_SESSION",
            "MIN_CROSS_MINUTES",
            "MAX_CROSS_CHUNKS",
            "WORKER_STOP_MINUTES",
            "REVIEW_STOP_MINUTES",
            "CROSS_STOP_MINUTES",
            "GATE_STOP_MINUTES",
        ] {
            let prefix = format!("{name}=");
            let mut assignments = threads.lines().filter(|line| line.starts_with(&prefix));
            let assignment = assignments
                .next()
                .with_context(|| format!("threads.sh has no top-level {name} assignment"))?;
            ensure!(
                assignments.next().is_none(),
                "threads.sh has more than one top-level {name} assignment"
            );
            settings.push(assignment);
        }
        let settings = settings.join("\n");
        // sh reads the script from a file in the harness's root, outside every directory a review's
        // scan reads: given as one `sh -c` argument it can pass the 128 KiB Linux allows a single
        // argument (MAX_ARG_STRLEN), and the command then fails with E2BIG before sh starts.
        let script = self.root.join(format!(
            "harness-{}.sh",
            HARNESS_SCRIPTS.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(
            &script,
            format!("{functions}\n{settings}\n{THREAD_PRELUDE}\n{body}\n"),
        )?;
        let mut command = Command::new("sh");
        command
            .arg("-eu")
            .arg(&script)
            .env("TEST_ROOT", &self.root)
            .env("RUNNER_LIB", runner_lib())
            .env("TEST_CTX_BIN", env!("CARGO_BIN_EXE_ctx"));
        Ok(command)
    }

    pub(super) fn run(&self, body: &str) -> Result<Output> {
        self.command(body)?
            .output()
            .context("running thread runner functions")
    }

    pub(super) fn json(&self, body: &str) -> Result<Value> {
        let out = self.run(body)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).context("thread function JSON")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = remove_scratch(&self.root);
    }
}

pub(super) fn refusal_lines(out: &Output) -> Vec<String> {
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.starts_with("run-cycle: the session was stopped by a model refusal"))
        .map(str::to_owned)
        .collect()
}

/// Makes each session whose directory name matches shell pattern `pattern` end as omp ends one
/// its time limit stopped while a tool ran: exit 0, with a last message that still asks for a
/// tool. It replaces the harness's after-session hook.
pub(super) fn stop_sessions_at_the_time_limit(h: &Harness, pattern: &str) -> Result<()> {
    std::fs::write(
        h.root.join("after-session"),
        format!(
            "case \"$1\" in {pattern}) ;; *) exit 0 ;; esac\n\
             printf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{{\"type\":\"toolCall\",\"name\":\"bash\"}}]}}}}' >> \"$1.events.json\"\n"
        ),
    )?;
    Ok(())
}

pub(super) fn answer(windows: &[(&str, Option<Value>)], threads: &[Value]) -> Value {
    json!({"data":{"windows":windows.iter().map(|(window,page)| {
        let pointers: Vec<_> = threads.iter().filter(|t| t.get("windows").and_then(Value::as_array)
            .is_some_and(|ws|ws.iter().any(|w|w==window)))
            .flat_map(|t|t.get("new_pointers").and_then(Value::as_array).into_iter().flatten().cloned()).collect();
        let mut w=json!({"window":window,"listed_pointers":pointers});
        if let (Some(page), Some(object)) = (page, w.as_object_mut()) { object.insert("page".to_owned(), page.clone()); }
        w
    }).collect::<Vec<_>>(),"threads":threads}})
}

/// Pending threads A and B in window w1 and C in w2, one new message each.
pub(super) fn stage_round(h: &Harness) -> Result<()> {
    h.put(
        "pending",
        &answer(
            &[("w1", None), ("w2", None)],
            &[
                thread("A", 1, &["w1"]),
                thread("B", 1, &["w1"]),
                thread("C", 1, &["w2"]),
            ],
        ),
    )
}
