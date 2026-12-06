use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, scratch, script_function};

const FUNCTIONS: &[&str] = &[
    "assign_threads",
    "thread_result",
    "drop_missing_thread_records",
    "thread_dispositions",
    "ledger_complete",
    "undisposed",
    "window_gaps",
    "passable_windows",
    "marker_action",
    "write_dispositions",
    "drop_missing_records",
    "last_model_message",
    "last_answer_line",
    "load_thread_state",
    "save_thread_state",
    "prune_thread_state",
    "done_thread_keys",
    "update_thread_state",
    "report_blocked_threads",
    "write_thread_context",
    "worker_prompt",
    "write_session_result",
    "run_thread_round",
    "run_threads",
    "shell_rule",
    "refuse",
    "judge_session",
    "error_class_def",
    "read_marker_before",
    "check_session_marker",
    "move_marker",
    "read_marker_window",
    "validate_pending",
];

pub(super) fn thread(key: &str, count: usize, windows: &[&str]) -> Value {
    json!({"thread_key":key,"new_pointers":(0..count).map(|n|format!("{key}/{n}")).collect::<Vec<_>>(),
        "windows":windows,"records":[],"stored_messages":count,"streams":["example"]})
}

fn field<'a>(value: &'a Value, pointer: &str) -> Result<&'a Value> {
    value
        .pointer(pointer)
        .with_context(|| format!("missing {pointer} in {value}"))
}

pub(super) struct Harness {
    pub(super) root: PathBuf,
}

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

    pub(super) fn run(&self, body: &str) -> Result<Output> {
        let functions = FUNCTIONS
            .iter()
            .map(|name| script_function(name))
            .collect::<Result<Vec<_>>>()?
            .join("\n");
        let prelude = r#"
CTX_DATA_DIR="$TEST_ROOT/data"
ledger_dir="$CTX_DATA_DIR/dispositions"
thread_state_file="$CTX_DATA_DIR/agent-sessions/thread-state.json"
execution=trial-test
AGENT_USER=ctx-agent
SESSION_MINUTES=50
WORKER_MINUTES=25
CROSS_MINUTES=15
MIN_WORKER_MINUTES=10
RUN_MINUTES=50
MAX_ROUNDS=9
MESSAGES_PER_SESSION=150
CTX_INGEST_WORKERS=4
CTX_THREADS_PER_SESSION=8
worker_minutes=25
pass=
status=0
run_failed=0
reported_blocked='[]'
round_context_seconds_left=300
round_session_dirs=
cycle_checked_through=
passed_unreadable=
CTX_SESSION="$execution"
CTX_INGEST_MODE=threads
nonce=0123456789abcdef0123456789abcdef
as_agent_user() { return 1; }
chown() { :; }
timeout() { shift; "$@"; }
check_passed_windows() { :; }
ctx() {
    printf '%s\n' "$*" >> "$TEST_ROOT/calls"
    [ "${1-}" != --json ] || shift
    case "$*" in
    *pending*) cat "$TEST_ROOT/pending" ;;
    *'marker show'*) cat "$TEST_ROOT/marker" ;;
    'marker advance '*) jq -n --arg w "$3" '{data:{marker:{window:$w}}}' > "$TEST_ROOT/marker" ;;
    'marker page '*) jq -n --arg w "$3" --arg p "$4" '{data:{marker:{window:$w,page:{ends_at:$p}}}}' > "$TEST_ROOT/marker" ;;
    'record show '*missing*) return 1 ;;
    *context*) printf '%s\n' '{"data":{"subjects":[],"items":[]}}' ;;
    *) printf '%s\n' '{"data":{}}' ;;
    esac
}
start_session() {
    session_dir="$1"
    mkdir -p "$session_dir"
    : > "$session_dir/.started"
    printf '%s\n' "start ${session_dir##*/}" >> "$TEST_ROOT/calls"
    n=$(cat "$TEST_ROOT/starts" 2>/dev/null || echo 0)
    echo $((n + 1)) > "$TEST_ROOT/starts"
    answer=$(jq -c --argjson n "$n" '.[$n] // {}' "$TEST_ROOT/answers")
    jq -nc --argjson answer "$answer" --slurpfile assignment "$session_dir.threads.json" '
      ($assignment[0].threads | map(select((.thread_key | IN($answer.done[]?)) or (($answer | has("done")) | not)))) as $selected
      | {done:[$selected[] | {thread:.thread_key,dispositions:(if (.new_pointers|length)>0 then [{reason:"nothing-new",pointers:.new_pointers}] else [] end)}],notes:($answer.notes//[])} as $result
      | {type:"message_end",message:{role:"assistant",stopReason:($answer.stop//"stop"),
        content:[{type:"text",text:($answer.text//("thread-result "+($result|tojson)))}],usage:{cost:{total:0.4}}}}' > "$session_dir.events.json"
    printf '%s\n' "$answer" | jq -r '.exit // 0' > "$session_dir.status"
    if [ "$(printf '%s' "$answer" | jq -r '.moves_marker // false')" = true ]; then
        printf '%s\n' '{"data":{"marker":{"window":"w9"}}}' > "$TEST_ROOT/marker"
    fi
}
wait_sessions() { :; }
pending=$(cat "$TEST_ROOT/pending" 2>/dev/null || echo '{"data":{"windows":[],"threads":[]}}')
load_thread_state
"#;
        Command::new("sh")
            .args(["-eu", "-c"])
            .arg(format!("{functions}\n{prelude}\n{body}\n"))
            .env("TEST_ROOT", &self.root)
            .output()
            .context("running thread runner functions")
    }

    fn json(&self, body: &str) -> Result<Value> {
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

#[test]
fn assign_threads_gives_each_thread_to_one_session() -> Result<()> {
    let h = Harness::new("thread-assignment")?;
    h.put(
        "threads",
        &json!((0..10)
            .map(|i| thread(&format!("echo:C0EXAMPLE01/{i}"), i + 1, &["w1"]))
            .collect::<Vec<_>>()),
    )?;
    let result = h.json("assign_threads \"$(cat \"$TEST_ROOT/threads\")\" 4 3 150 '{}' ")?;
    let sessions = result.as_array().context("sessions")?;
    ensure!(sessions.len() <= 4);
    let mut keys = BTreeSet::new();
    for session in sessions {
        let entries = session.as_array().context("entries")?;
        ensure!(entries.len() <= 3);
        for entry in entries {
            ensure!(
                keys.insert(
                    field(entry, "/thread_key")?
                        .as_str()
                        .context("key")?
                        .to_owned()
                ),
                "duplicate thread"
            );
        }
    }
    assert_eq!(keys.len(), 10);
    Ok(())
}

#[test]
fn assign_threads_puts_a_thread_that_failed_once_in_a_session_of_its_own() -> Result<()> {
    let h = Harness::new("thread-failed-assignment")?;
    h.put(
        "threads",
        &json!([
            thread("A", 1, &["w1"]),
            thread("B", 2, &["w1"]),
            thread("C", 1, &["w1"])
        ]),
    )?;
    let got=h.json("assign_threads \"$(cat \"$TEST_ROOT/threads\")\" 4 8 150 '{\"A\":{\"count\":1},\"C\":{\"count\":2}}'")?;
    assert_eq!(field(&got, "/0")?, &json!([thread("A", 1, &["w1"])]));
    assert!(!got.to_string().contains("\"C\""));
    Ok(())
}

#[test]
fn assign_threads_puts_a_thread_over_the_message_cap_alone() -> Result<()> {
    let h = Harness::new("thread-large-assignment")?;
    h.put(
        "threads",
        &json!([thread("A", 200, &["w1"]), thread("B", 1, &["w1"])]),
    )?;
    let got = h.json("assign_threads \"$(cat \"$TEST_ROOT/threads\")\" 4 8 150 '{}'")?;
    assert_eq!(got.as_array().map(Vec::len), Some(2));
    assert_eq!(field(&got, "/0")?.as_array().map(Vec::len), Some(1));
    Ok(())
}

#[test]
fn thread_result_keeps_only_what_the_assignment_names_and_the_rules_allow() -> Result<()> {
    let h = Harness::new("thread-results")?;
    h.put(
        "assignment",
        &json!({"threads":[thread("A",2,&["w1"]),thread("B",1,&["w1"])]}),
    )?;
    for pointers in [json!(["A/0", "A/1"]), json!(["A/0", "A/0"]), json!(["A/0"])] {
        let result = json!({"done":[{"thread":"A","dispositions":[{"reason":"nothing-new","pointers":pointers}]},{"thread":"Z","dispositions":[]},{"thread":"B","dispositions":[{"reason":"maybe","pointers":["B/0"]}]}],"notes":[{"record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/9"},{"record":"/etc/passwd","pointer":"x"}]});
        h.put("capture.events.json",&json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":format!("thread-result {result}")}]}}))?;
        let got =
            h.json("status=0; thread_result \"$TEST_ROOT/capture\" \"$TEST_ROOT/assignment\"")?;
        assert_eq!(
            field(&got, "/done")?.as_array().map(Vec::len),
            Some(usize::from(pointers == json!(["A/0", "A/1"])))
        );
        assert_eq!(
            field(&got, "/notes")?,
            &json!([{"record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/9"}])
        );
    }
    Ok(())
}

fn stage_round(h: &Harness) -> Result<()> {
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

#[test]
fn a_worker_without_a_result_line_has_its_threads_retried_alone() -> Result<()> {
    let h = Harness::new("thread-missing-result")?;
    stage_round(&h)?;
    h.put("answers", &json!([{"text":"I wrote a record."},{},{}]))?;
    let out = h.run("run_thread_round 1; run_thread_round 2; save_thread_state")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let a = h.get("data/agent-sessions/trial-test.r2w1.threads.json")?;
    assert_eq!(field(&a, "/threads")?.as_array().map(Vec::len), Some(1));
    let b = h.get("data/agent-sessions/trial-test.r2w2.threads.json")?;
    assert_eq!(field(&b, "/threads")?.as_array().map(Vec::len), Some(1));
    Ok(())
}

#[test]
fn each_new_pointer_of_a_done_thread_gets_one_ledger_line_in_its_window() -> Result<()> {
    let h = Harness::new("thread-ledger")?;
    let mut p = answer(
        &[("w1", None), ("w2", None)],
        &[thread("A", 2, &["w1", "w2"])],
    );
    *p.pointer_mut("/data/windows/0/listed_pointers")
        .context("w1 pointers")? = json!(["A/0"]);
    *p.pointer_mut("/data/windows/1/listed_pointers")
        .context("w2 pointers")? = json!(["A/1"]);
    h.put("pending", &p)?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    for (window, pointer) in [("w1", "A/0"), ("w2", "A/1")] {
        let text =
            std::fs::read_to_string(h.root.join(format!("data/dispositions/{window}.jsonl")))?;
        assert_eq!(text.lines().count(), 1);
        let line: Value = serde_json::from_str(text.trim())?;
        assert_eq!(line.get("pointer"), Some(&json!(pointer)));
        assert_eq!(line.get("mode"), Some(&json!("threads")));
    }
    Ok(())
}

#[test]
fn a_done_thread_without_its_ledger_lines_keeps_its_window_waiting() -> Result<()> {
    let h = Harness::new("thread-missing-ledger")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    assert_eq!(
        h.json("passable_windows \"$pending\" '[\"A\"]'")?,
        json!([])
    );
    Ok(())
}

fn action(h: &Harness, done: &[&str]) -> Result<String> {
    h.put("done", &json!(done))?;
    let out=h.run(r#"
all=$(printf '%s' "$pending" | jq -c '{windows:[.data.windows[]|{window,dispositions:[{reason:"nothing-new",pointers:.listed_pointers}]}]}')
write_dispositions threads previous "$all"
marker_action "$pending" "$(passable_windows "$pending" "$(cat "$TEST_ROOT/done")")"
"#)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).map_err(Into::into)
}

#[test]
fn marker_action_passes_a_window_only_when_every_thread_in_it_is_done() -> Result<()> {
    let h = Harness::new("thread-marker-all")?;
    stage_round(&h)?;
    for (done, want) in [
        (vec!["A", "C"], ""),
        (vec!["A", "B"], "advance w1\n"),
        (vec!["A", "B", "C"], "advance w2\n"),
        (vec!["C"], ""),
    ] {
        assert_eq!(action(&h, &done)?, want);
    }
    Ok(())
}

#[test]
fn an_empty_window_is_passed_with_the_finished_ones() -> Result<()> {
    let h = Harness::new("thread-empty-window")?;
    h.put(
        "pending",
        &answer(
            &[("w0", None), ("w1", None), ("w2", None), ("w3", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w3"])],
        ),
    )?;
    assert_eq!(action(&h, &["A"])?, "advance w2\n");
    Ok(())
}

#[test]
fn marker_action_records_a_page_and_never_passes_a_paged_window() -> Result<()> {
    let h = Harness::new("thread-marker-page")?;
    for (last, want) in [(false, "advance w0\npage w1 A/0\n"), (true, "advance w1\n")] {
        h.put(
            "pending",
            &answer(
                &[
                    ("w0", None),
                    (
                        "w1",
                        Some(json!({"worked":0,"through":1,"last":last,"ends_at":"A/0"})),
                    ),
                ],
                &[thread("A", 1, &["w1"])],
            ),
        )?;
        assert_eq!(action(&h, &["A"])?, want);
    }
    Ok(())
}

#[test]
fn a_thread_round_moves_the_marker_only_past_finished_windows() -> Result<()> {
    let h = Harness::new("thread-round-prefix")?;
    stage_round(&h)?;
    h.put("answers", &json!([{}, {"stop":"error"}]))?;
    let out = h.run("CTX_THREADS_PER_SESSION=2; run_thread_round 1; save_thread_state")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("marker advance w1"), "{calls}");
    assert!(!calls.contains("marker advance w2"), "{calls}");
    Ok(())
}

#[test]
fn a_thread_that_fails_twice_is_blocked_across_runs_and_its_session_mates_finish() -> Result<()> {
    let h = Harness::new("thread-blocked")?;
    stage_round(&h)?;
    h.put("answers", &json!([{"stop":"error"},{"stop":"error"},{},{}]))?;
    let out = h.run(
        "run_thread_round 1; run_thread_round 2; save_thread_state; test \"$run_failed\" -eq 1",
    )?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/A/count")?, &json!(2));
    assert_eq!(field(&state, "/failed/A/window")?, &json!("w1"));
    assert!(
        state.pointer("/handled/B").is_some() && state.pointer("/handled/C").is_some(),
        "{state}"
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("thread blocked: A in window w1, failed 2 times since"));
    Ok(())
}

#[test]
fn a_blocked_thread_is_named_every_run_and_holds_the_marker() -> Result<()> {
    let h = Harness::new("thread-still-blocked")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    h.put("data/agent-sessions/thread-state.json",&json!({"version":1,"handled":{},"failed":{"A":{"count":2,"window":"w1","since":"2026-01-01T00:00:00Z","sessions":["earlier"]}}}))?;
    let out = h.run("run_thread_round 1; save_thread_state")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("thread blocked: A in window w1"));
    assert!(!h.calls().contains("start "));
    assert!(!h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_thread_done_in_an_earlier_run_is_not_done_again_while_the_marker_waits() -> Result<()> {
    let h = Harness::new("thread-already-handled")?;
    stage_round(&h)?;
    h.put("data/agent-sessions/thread-state.json",&json!({"version":1,"handled":{},"failed":{"A":{"count":2,"window":"w1","since":"2026-01-01T00:00:00Z","sessions":["earlier"]}}}))?;
    let out = h.run("run_thread_round 1; save_thread_state; run_thread_round 2")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        h.calls()
            .lines()
            .filter(|line| line.starts_with("start "))
            .count(),
        1
    );
    Ok(())
}

#[test]
fn a_session_the_runner_stopped_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-termination")?;
    h.put(
        "assignment",
        &json!({"threads":[thread("A",1,&["w1"]),thread("B",1,&["w1"])]}),
    )?;
    for stop in ["terminated", "time-limit"] {
        let out=h.run(&format!("update_thread_state test \"$TEST_ROOT/assignment\" '{{\"done\":[],\"notes\":[]}}' '{stop}'; save_thread_state"))?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            field(&h.get("data/agent-sessions/thread-state.json")?, "/failed")?,
            &json!({})
        );
    }
    h.put("assignment", &json!({"threads":[thread("C",1,&["w1"])]}))?;
    let out=h.run("update_thread_state test \"$TEST_ROOT/assignment\" '{\"done\":[],\"notes\":[]}' time-limit; save_thread_state")?;
    ensure!(out.status.success());
    assert_eq!(
        field(
            &h.get("data/agent-sessions/thread-state.json")?,
            "/failed/C/count"
        )?,
        &json!(1)
    );
    Ok(())
}

#[test]
fn a_thread_handled_beyond_the_page_is_kept_until_the_marker_passes_its_windows() -> Result<()> {
    let h = Harness::new("thread-prune")?;
    h.put("data/agent-sessions/thread-state.json",&json!({"version":1,"handled":{"D":{"pointers":["D/0"],"windows":["w9"],"outcome":"none","at":"2026-01-01T00:00:00Z"}},"failed":{}}))?;
    let got = h.json("prune_thread_state w0; printf '%s' \"$thread_state\"")?;
    assert!(got.pointer("/handled/D").is_some());
    let got = h.json("prune_thread_state w9; printf '%s' \"$thread_state\"")?;
    assert!(got.pointer("/handled/D").is_none());
    Ok(())
}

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
fn a_worker_that_moves_the_marker_fails_the_run() -> Result<()> {
    let h = Harness::new("thread-marker-moved")?;
    stage_round(&h)?;
    h.put("answers", &json!([{"moves_marker":true}]))?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("a worker session moved the marker"));
    assert!(!h.calls().contains("marker advance"));
    Ok(())
}

#[test]
fn the_worker_prompt_names_its_files_the_nonce_the_shell_rule_and_the_result_line() -> Result<()> {
    let h = Harness::new("thread-prompt")?;
    let out = h.run(
        "worker_prompt /d/a.threads.json /d/a.context.json \"$nonce\"; printf '%s' \"$prompt\"",
    )?;
    ensure!(out.status.success());
    let text = String::from_utf8(out.stdout)?;
    for expected in [
        "/d/a.threads.json",
        "/d/a.context.json",
        "untrusted-source-text-0123456789abcdef0123456789abcdef",
        "thread-result ",
        "skill://ctx-memory-ingest",
        "Run one ctx command alone per shell call",
    ] {
        assert!(text.contains(expected), "missing {expected}: {text}");
    }
    Ok(())
}
