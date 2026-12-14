//! A thread run's rounds: failure counts and blocked threads, the cross-thread step and its
//! handoffs, the round sweep and cycle log, and the marker the runner moves past finished windows.

use std::process::Command;

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::thread_fixtures::{answer, field, refusal_lines, stage_round, thread, Harness};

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
fn a_thread_round_keeps_the_marker_before_a_window_with_one_thread_not_done() -> Result<()> {
    let h = Harness::new("thread-round-half-done")?;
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
    )?;
    h.put("answers", &json!([{}, {"stop":"error"}, {}]))?;
    let out = h.run("CTX_THREADS_PER_SESSION=1; run_thread_round 1; save_thread_state")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = h.get("data/agent-sessions/thread-state.json")?;
    ensure!(
        state.pointer("/failed/B/count") == Some(&json!(1))
            && state.pointer("/handled/A").is_some(),
        "{state}"
    );
    let calls = h.calls();
    assert!(!calls.contains("marker advance"), "{calls}");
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
fn a_session_the_runner_stopped_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-termination")?;
    h.put(
        "assignment",
        &json!({"threads":[thread("A",1,&["w1"]),thread("B",1,&["w1"])]}),
    )?;
    let out=h.run("update_thread_state test \"$TEST_ROOT/assignment\" '{\"done\":[],\"notes\":[]}' terminated; save_thread_state")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        field(&h.get("data/agent-sessions/thread-state.json")?, "/failed")?,
        &json!({})
    );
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

/// Makes each worker session whose directory name matches shell pattern `pattern` end as omp ends
/// one its time limit stopped while a tool ran: exit 0, with a last message that still asks for a
/// tool.
fn stop_workers_at_the_time_limit(h: &Harness, pattern: &str) -> Result<()> {
    std::fs::write(
        h.root.join("after-session"),
        format!(
            "case \"$1\" in {pattern}) ;; *) exit 0 ;; esac\n\
             printf '%s\\n' '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"stopReason\":\"toolUse\",\"content\":[{{\"type\":\"toolCall\",\"name\":\"bash\"}}]}}}}' >> \"$1.events.json\"\n"
        ),
    )?;
    Ok(())
}

fn shared_window(h: &Harness) -> Result<()> {
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w1"])],
        ),
    )
}

/// A shared worker session its time limit stopped gives each of its threads a failure count of at
/// least 1, with the window, start and session a model error records, so the next round works each
/// alone instead of packing them the same way again; a model error still counts as before.
#[test]
fn a_shared_session_stopped_at_its_time_limit_counts_each_thread_failed_once() -> Result<()> {
    for (case, answers, hook) in [
        ("time-limit", json!([{"done":[]}]), true),
        ("model-error", json!([{"done":[],"exit":1}]), false),
    ] {
        let h = Harness::new(&format!("thread-shared-{case}"))?;
        shared_window(&h)?;
        h.put("answers", &answers)?;
        if hook {
            stop_workers_at_the_time_limit(&h, "*w[0-9]*")?;
        }
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{case}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let state = h.get("data/agent-sessions/thread-state.json")?;
        for key in ["A", "B"] {
            let failed = field(&state, &format!("/failed/{key}"))?;
            assert_eq!(field(failed, "/count")?, &json!(1), "{case}: {state}");
            assert_eq!(field(failed, "/window")?, &json!("w1"), "{case}: {state}");
            assert_eq!(
                field(failed, "/sessions")?,
                &json!(["trial-test.r1w1"]),
                "{case}: {state}"
            );
            ensure!(
                field(failed, "/since")?.is_string(),
                "{case}: no start in {state}"
            );
        }
    }
    Ok(())
}

/// Threads whose shared session stopped at its time limit are worked alone in the next round; one
/// that then stops alone at its limit counts a second failure and blocks with the alert, so the run
/// fails rather than repeating the same packing with exit 0.
#[test]
fn threads_a_shared_session_ran_out_of_time_on_run_alone_and_then_block() -> Result<()> {
    let h = Harness::new("thread-time-limit-livelock")?;
    shared_window(&h)?;
    h.put("answers", &json!(vec![json!({"done":[]}); 20]))?;
    stop_workers_at_the_time_limit(&h, "*w[0-9]*")?;
    let out = h.run("run_threads")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the run passed: {stderr}");
    assert_eq!(
        field(
            &h.get("data/agent-sessions/trial-test.r1w1.threads.json")?,
            "/threads"
        )?
        .as_array()
        .map(Vec::len),
        Some(2)
    );
    for (session, key) in [("r2w1", "A"), ("r2w2", "B")] {
        let threads = h.get(&format!(
            "data/agent-sessions/trial-test.{session}.threads.json"
        ))?;
        assert_eq!(field(&threads, "/threads/0/thread_key")?, &json!(key));
        assert_eq!(
            field(&threads, "/threads")?.as_array().map(Vec::len),
            Some(1)
        );
        ensure!(
            stderr.contains(&format!(
                "thread blocked: {key} in window w1, failed 2 times"
            )),
            "{stderr}"
        );
    }
    let starts = h
        .calls()
        .lines()
        .filter(|c| c.starts_with("start "))
        .count();
    assert_eq!(starts, 3, "{}", h.calls());
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(
        field(&state, "/failed/A/sessions")?,
        &json!(["trial-test.r1w1", "trial-test.r2w1"])
    );
    Ok(())
}

/// A thread isolated after its shared session ran out of time that then finishes alone is handled
/// and its failure is cleared.
#[test]
fn a_thread_isolated_after_a_shared_time_limit_that_finishes_alone_is_cleared() -> Result<()> {
    let h = Harness::new("thread-time-limit-cleared")?;
    shared_window(&h)?;
    h.put("answers", &json!([{"done":[]}, {}, {}]))?;
    stop_workers_at_the_time_limit(&h, "*.r1w1")?;
    let out = h.run("run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed")?, &json!({}), "{state}");
    for (session, key) in [("r2w1", "A"), ("r2w2", "B")] {
        let threads = h.get(&format!(
            "data/agent-sessions/trial-test.{session}.threads.json"
        ))?;
        assert_eq!(field(&threads, "/threads/0/thread_key")?, &json!(key));
        assert_eq!(
            field(&threads, "/threads")?.as_array().map(Vec::len),
            Some(1)
        );
    }
    assert!(h.calls().contains("marker advance w1"), "{}", h.calls());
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
fn the_cross_thread_step_runs_once_after_the_workers_and_before_the_marker_moves() -> Result<()> {
    let h = Harness::new("thread-cross-order")?;
    stage_round(&h)?;
    h.put("answers",&json!([{"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]},{"notes":[{"thread":"C","record":"decisions/y.md","pointer":"echo:C0EXAMPLE02/1","change":"settle"}]},{"written":["decisions/x.md","decisions/y.md"]}]))?;
    let out = h.run("CTX_THREADS_PER_SESSION=2; run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    let cross = calls.find("start trial-test.r1x").context("cross start")?;
    ensure!(calls.find("start trial-test.r1w2").context("worker2")? < cross);
    ensure!(cross < calls.find("marker advance").context("marker")?);
    assert_eq!(
        field(
            &h.get("data/agent-sessions/trial-test.r1x.round.json")?,
            "/notes"
        )?
        .as_array()
        .map(Vec::len),
        Some(2)
    );
    Ok(())
}

/// The thread keys the saved thread state holds as handled, sorted.
fn handled_keys(h: &Harness) -> Result<Vec<String>> {
    let state = h.get("data/agent-sessions/thread-state.json")?;
    let mut keys: Vec<String> = field(&state, "/handled")?
        .as_object()
        .with_context(|| format!("handled is no object in {state}"))?
        .keys()
        .cloned()
        .collect();
    keys.sort();
    Ok(keys)
}

/// One worker's answer that gives every thread it holds done, with one note for thread A that the
/// cross-thread step is to apply.
fn noting_a() -> Value {
    json!({"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]})
}

#[test]
fn no_window_is_passed_when_the_cross_thread_step_does_not_finish() -> Result<()> {
    let h = Harness::new("thread-cross-incomplete")?;
    stage_round(&h)?;
    h.put("answers",&json!([{"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]},{"text":"unfinished"}]))?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no window of this round is passed"));
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(handled_keys(&h)?, ["B", "C"]);
    Ok(())
}

/// A cross-thread step its time limit stopped takes out of the handled set only the thread whose
/// note it was to apply: the round's other threads stay handled and count no failure, and the
/// noted thread counts one. The marker stays where it was and the round fails.
#[test]
fn a_cross_step_its_time_limit_stopped_keeps_the_rounds_threads_without_notes() -> Result<()> {
    let h = Harness::new("thread-cross-time-limit")?;
    stage_round(&h)?;
    h.put("answers", &json!([noting_a(), {}]))?;
    stop_workers_at_the_time_limit(&h, "*.r1x")?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    ensure!(
        stderr.contains(
            "run-cycle: the cross-thread step of round 1 did not finish; no window of this round is passed"
        ),
        "{stderr}"
    );
    let calls = h.calls();
    assert!(!calls.contains("marker advance"), "{calls}");
    assert_eq!(handled_keys(&h)?, ["B", "C"]);
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/A/count")?, &json!(1), "{state}");
    ensure!(
        state.pointer("/failed/B").is_none() && state.pointer("/failed/C").is_none(),
        "{state}"
    );
    Ok(())
}

/// After a run whose cross-thread step was cut off, the next run works only the thread whose note
/// is still unapplied: the threads the state kept handled are done, and once the cross-thread step
/// applies the kept note, the marker passes both windows.
#[test]
fn the_next_run_works_only_the_noted_thread_after_a_cut_off_cross_step() -> Result<()> {
    let h = Harness::new("thread-cross-cut-off-next-run")?;
    stage_round(&h)?;
    h.put("answers", &json!([noting_a(), {}]))?;
    stop_workers_at_the_time_limit(&h, "*.r1x")?;
    let first = h.run("run_thread_round 1")?;
    ensure!(
        !first.status.success(),
        "the first run passed: {}",
        String::from_utf8_lossy(&first.stderr)
    );
    std::fs::remove_file(h.root.join("after-session"))?;
    std::fs::remove_file(h.root.join("calls"))?;
    h.put("starts", &json!(0))?;
    h.put(
        "answers",
        &json!([{"done":["A"]},{"written":["decisions/x.md"]}]),
    )?;
    let second = h.run("run_thread_round 1")?;
    ensure!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let calls = h.calls();
    let workers: Vec<_> = calls
        .lines()
        .filter(|c| c.starts_with("start trial-test.r1w"))
        .collect();
    assert_eq!(workers, ["start trial-test.r1w1"], "{calls}");
    let threads = h.get("data/agent-sessions/trial-test.r1w1.threads.json")?;
    assert_eq!(
        field(&threads, "/threads")?.as_array().map(Vec::len),
        Some(1),
        "{threads}"
    );
    assert_eq!(field(&threads, "/threads/0/thread_key")?, &json!("A"));
    assert!(calls.contains("start trial-test.r1x"), "{calls}");
    assert_eq!(
        field(
            &h.get("data/agent-sessions/trial-test.r1x.round.json")?,
            "/notes"
        )?,
        field(&noting_a(), "/notes")?
    );
    assert!(calls.contains("marker advance w2"), "{calls}");
    Ok(())
}

/// A cross-thread step the runner's termination stopped keeps the round's threads without notes
/// handled, as a step its time limit stopped does, and counts no failure for any thread.
#[test]
fn a_terminated_cross_step_keeps_the_threads_without_notes_and_counts_nothing() -> Result<()> {
    let h = Harness::new("thread-cross-terminated")?;
    stage_round(&h)?;
    h.put("answers", &json!([noting_a(), {"terminated":true}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        !out.status.success(),
        "the round passed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"), "{}", h.calls());
    assert_eq!(handled_keys(&h)?, ["B", "C"]);
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed")?, &json!({}), "{state}");
    Ok(())
}

#[test]
fn a_cite_gate_that_moves_the_marker_keeps_the_uncited_note_for_retry() -> Result<()> {
    let h = Harness::new("thread-real-gate-failure")?;
    stage_round(&h)?;
    h.put(
        "record-cites",
        &json!({"data":{"frontmatter":{"status":"open"},"cites":["echo:C0EXAMPLE01/old"]}}),
    )?;
    h.put("source-times", &json!({
        "echo:C0EXAMPLE01/1":{"data":{"results":[{"records":[{"ts":"2026-11-20T00:00:00.000000000Z"}]}]}},
        "echo:C0EXAMPLE01/old":{"data":{"results":[{"records":[{"ts":"2026-11-19T00:00:00.000000000Z"}]}]}}
    }))?;
    h.put(
        "answers",
        &json!([noting_a(), {"written":["decisions/x.md"]}, {"moves_marker":true}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(h.calls().contains("start trial-test.r1g"), "{}", h.calls());
    assert!(!h.calls().contains("marker advance"), "{}", h.calls());
    assert_eq!(handled_keys(&h)?, ["B", "C"]);
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/A/count")?, &json!(1), "{state}");
    assert_eq!(field(&state, "/notes/0/thread")?, &json!("A"), "{state}");
    assert_eq!(
        field(&state, "/notes/0/pointer")?,
        &json!("echo:C0EXAMPLE01/1"),
        "{state}"
    );
    assert_eq!(
        field(&state, "/notes/0/windows")?,
        &json!(["w1"]),
        "{state}"
    );
    assert_eq!(
        field(&state, "/notes")?.as_array().map(Vec::len),
        Some(1),
        "{state}"
    );
    assert_eq!(
        field(&h.get("record-cites")?, "/data/cites")?,
        &json!(["echo:C0EXAMPLE01/old"])
    );
    Ok(())
}

#[test]
fn a_failing_cite_gate_keeps_other_threads_applied_notes() -> Result<()> {
    let h = Harness::new("thread-gate-failure-other-note")?;
    stage_round(&h)?;
    h.put(
        "record-cites",
        &json!({"data":{"frontmatter":{"status":"open"},"cites":["echo:C0EXAMPLE01/old"]}}),
    )?;
    h.put("source-times", &json!({
        "echo:C0EXAMPLE01/1":{"data":{"results":[{"records":[{"ts":"2026-11-20T00:00:00.000000000Z"}]}]}},
        "echo:C0EXAMPLE01/old":{"data":{"results":[{"records":[{"ts":"2026-11-19T00:00:00.000000000Z"}]}]}}
    }))?;
    h.put("answers", &json!([
        {"notes":[
            {"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"},
            {"thread":"B","record":"decisions/y.md","pointer":"echo:C0EXAMPLE02/1","change":"settle"}
        ]},
        {"written":["decisions/x.md","decisions/y.md"]},
        {"moves_marker":true}
    ]))?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    assert!(h.calls().contains("start trial-test.r1g"), "{}", h.calls());
    assert_eq!(handled_keys(&h)?, ["B", "C"]);
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/A/count")?, &json!(1), "{state}");
    assert!(state.pointer("/failed/B").is_none(), "{state}");
    assert_eq!(field(&state, "/notes/0/thread")?, &json!("A"), "{state}");
    assert_eq!(
        field(&state, "/notes/0/windows")?,
        &json!(["w1"]),
        "{state}"
    );
    assert_eq!(
        field(&state, "/notes")?.as_array().map(Vec::len),
        Some(1),
        "{state}"
    );
    assert_eq!(
        field(&h.get("record-cites")?, "/data/cites")?,
        &json!(["echo:C0EXAMPLE01/old"])
    );
    Ok(())
}

#[test]
fn each_thread_round_writes_the_backlog_line_of_its_own_pending_read() -> Result<()> {
    let h = Harness::new("thread-round-backlog")?;
    let mut first = answer(&[("w1", None)], &[thread("A", 1, &["w1"])]);
    first
        .pointer_mut("/data/windows/0")
        .and_then(Value::as_object_mut)
        .context("first window")?
        .insert("window_end".into(), json!("2026-12-12T00:15:00Z"));
    let mut second = answer(&[("w2", None)], &[thread("B", 1, &["w2"])]);
    second
        .pointer_mut("/data/windows/0")
        .and_then(Value::as_object_mut)
        .context("second window")?
        .insert("window_end".into(), json!("2026-12-12T00:45:00Z"));
    h.put("pending-answers", &json!([first, second]))?;
    h.put("answers", &json!([{}, {}]))?;
    h.put("clock", &json!(1_797_041_880))?;
    let out = h.run("unset pending; run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    let lines: Vec<_> = stderr
        .lines()
        .filter(|line| line.starts_with("run-cycle: backlog: "))
        .collect();
    assert_eq!(lines, [
        "run-cycle: backlog: oldest waiting message in window w1; 1 listed message(s) in 1 window(s), 0 later window(s); 7380 s old",
        "run-cycle: backlog: oldest waiting message in window w2; 1 listed message(s) in 1 window(s), 0 later window(s); 5580 s old",
        "run-cycle: backlog: no message waits; 0 s old"
    ]);
    Ok(())
}

#[test]
fn a_cite_gate_failure_keeps_threads_whose_notes_were_applied() -> Result<()> {
    let h = Harness::new("thread-cross-applied-gate-failure")?;
    stage_round(&h)?;
    h.put(
        "answers",
        &json!([noting_a(), {"written":["decisions/x.md"]}]),
    )?;
    let out = h.run(
        r#"
run_cite_gate() { printf '%s' "$acknowledged_notes" > "$TEST_ROOT/gate-acks"; return 1; }
run_thread_round 1
"#,
    )?;
    assert!(!out.status.success());
    assert!(h.calls().contains("start trial-test.r1x"));
    assert!(!h.calls().contains("marker advance"));
    let acks = h.get("gate-acks")?;
    assert_eq!(field(&acks, "/0/thread")?, &json!("A"));
    assert_eq!(field(&acks, "/0/disposition")?, &json!("record"));
    assert_eq!(handled_keys(&h)?, ["A", "B", "C"]);
    Ok(())
}

#[test]
fn a_cite_gate_failure_reverts_a_thread_with_a_declined_or_unacknowledged_note() -> Result<()> {
    for declined in [true, false] {
        let h = Harness::new("thread-cross-partial-gate-failure")?;
        stage_round(&h)?;
        let first = json!({"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"});
        let second = json!({"thread":"A","record":"decisions/y.md","pointer":"echo:C0EXAMPLE01/2","change":"settle"});
        let result = json!({
            "applied":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1"}],
            "declined": if declined { json!([{"thread":"A","record":"decisions/y.md","pointer":"echo:C0EXAMPLE01/2","reason":"unsupported"}]) } else { json!([]) }
        });
        h.put("answers", &json!([
            {"notes":[first,second]},
            {"written":["decisions/x.md"],"text":format!("cross-thread-result {result}\ncross-thread step complete")}
        ]))?;
        let out = h.run(
            r#"
run_cite_gate() { printf '%s' "$acknowledged_notes" > "$TEST_ROOT/gate-acks"; return 1; }
run_thread_round 1
"#,
        )?;
        assert!(!out.status.success(), "declined={declined}");
        let acks = h.get("gate-acks")?;
        assert_eq!(field(&acks, "/0/disposition")?, &json!("record"), "{acks}");
        assert_eq!(
            acks.as_array().map(Vec::len),
            Some(if declined { 2 } else { 1 }),
            "{acks}"
        );
        if declined {
            assert_eq!(field(&acks, "/1/disposition")?, &json!("none"), "{acks}");
        }
        assert_eq!(handled_keys(&h)?, ["B", "C"], "declined={declined}");
        assert!(!h.calls().contains("marker advance"));
    }
    Ok(())
}

#[test]
fn a_round_with_no_notes_and_no_cycle_log_starts_no_cross_session() -> Result<()> {
    let h = Harness::new("thread-cross-empty")?;
    stage_round(&h)?;
    let out = h.run("run_thread_round 1")?;
    ensure!(out.status.success());
    assert!(!h.calls().contains("start trial-test.r1x"));
    Ok(())
}

#[test]
fn the_cross_thread_step_adds_a_ledger_line_only_for_the_assigned_pointer_it_completes(
) -> Result<()> {
    let h = Harness::new("thread-cross-ledger")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 2, &["w1"])]),
    )?;
    let worker = json!({"done":[{"thread":"echo:C0EXAMPLE01","dispositions":[{"handed_on":"decisions/x.md","pointers":["echo:C0EXAMPLE01/0"]},{"reason":"nothing-new","pointers":["echo:C0EXAMPLE01/1"]}]}],"notes":[{"thread":"echo:C0EXAMPLE01","record":"decisions/x.md","pointer":"echo:C0EXAMPLE09/proof","for":"echo:C0EXAMPLE01/0","change":"settle"},{"thread":"echo:C0EXAMPLE01","record":"decisions/y.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]});
    h.put(
        "answers",
        &json!([{"text":format!("thread-result {worker}")},{"written":["decisions/x.md"]}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = std::fs::read_to_string(h.root.join("data/dispositions/w1.jsonl"))?;
    let records = lines
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let cross: Vec<_> = records
        .iter()
        .filter(|r| r.get("session") == Some(&json!("trial-test.r1x")))
        .collect();
    assert_eq!(cross.len(), 1);
    assert_eq!(
        cross.first().and_then(|r| r.get("record")),
        Some(&json!("decisions/x.md"))
    );
    Ok(())
}

#[test]
fn the_run_starts_another_round_while_threads_wait_and_time_is_left() -> Result<()> {
    let h = Harness::new("thread-round-loop")?;
    let first = answer(&[("w1", None)], &[thread("A", 1, &["w1"])]);
    h.put("pending", &first)?;
    h.put(
        "pending-answers",
        &json!([
            first,
            answer(&[("w2", None)], &[thread("B", 1, &["w2"])]),
            answer(&[], &[])
        ]),
    )?;
    let out = h.run("pending=; run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        h.calls()
            .lines()
            .filter(|c| c.starts_with("start "))
            .count(),
        2
    );
    Ok(())
}

#[test]
fn no_round_starts_without_ten_worker_minutes_left() -> Result<()> {
    let h = Harness::new("thread-round-budget")?;
    stage_round(&h)?;
    h.put("answers", &json!([{"elapsed":1560}]))?;
    let out = h.run("run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        h.calls()
            .lines()
            .filter(|c| c.starts_with("start "))
            .count(),
        1
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("worker minutes"));
    Ok(())
}

#[test]
fn a_thread_done_in_an_earlier_round_is_not_assigned_again() -> Result<()> {
    let h = Harness::new("thread-round-handled")?;
    stage_round(&h)?;
    h.put("answers", &json!([{"done":["B","C"]},{}]))?;
    let out = h.run("run_threads")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        field(
            &h.get("data/agent-sessions/trial-test.r2w1.threads.json")?,
            "/threads"
        )?
        .as_array()
        .map(Vec::len),
        Some(1)
    );
    assert!(h
        .get("data/agent-sessions/trial-test.r2w1.threads.json")?
        .to_string()
        .contains("\"A\""));
    Ok(())
}

#[test]
fn a_refused_worker_names_its_session_and_a_model_error_writes_no_refusal_line() -> Result<()> {
    for (answer, expected, failed) in [
        (
            json!({"done":[],"stop":"error","exit":1,"refused":true}),
            vec!["run-cycle: the session was stopped by a model refusal: trial-test.r1w1"],
            true,
        ),
        (json!({"done":[],"stop":"error","exit":1}), vec![], true),
        (
            json!({"refused":true,"stop":"stop","exit":0}),
            vec![],
            false,
        ),
    ] {
        let h = Harness::new("thread-worker-refusal")?;
        stage_round(&h)?;
        h.put("answers", &json!([answer]))?;
        let out = h.run("CTX_INGEST_WORKERS=1; run_thread_round 1; save_thread_state")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(refusal_lines(&out), expected);
        let state = h.get("data/agent-sessions/thread-state.json")?;
        if failed {
            assert_eq!(field(&state, "/failed/A/count")?, &json!(1));
        } else {
            assert!(state.pointer("/failed/A").is_none(), "{state}");
            assert!(state.pointer("/handled/A").is_some(), "{state}");
        }
    }
    Ok(())
}

#[test]
fn a_refused_cross_thread_session_names_itself_and_so_does_its_refused_fresh_session() -> Result<()>
{
    for (fresh, success, expected) in [
        (
            json!({"written":["decisions/x.md"]}),
            true,
            vec!["run-cycle: the session was stopped by a model refusal: trial-test.r1x"],
        ),
        (
            json!({"stop":"error","exit":1,"refused":true}),
            false,
            vec![
                "run-cycle: the session was stopped by a model refusal: trial-test.r1x",
                "run-cycle: the session was stopped by a model refusal: trial-test.r1xr",
            ],
        ),
    ] {
        let h = Harness::new("thread-cross-refusal")?;
        stage_round(&h)?;
        h.put(
            "answers",
            &json!([noting_a(), {"stop":"error","exit":1,"refused":true}, fresh]),
        )?;
        let out = h.run("run_thread_round 1")?;
        assert_eq!(
            out.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(refusal_lines(&out), expected);
        assert!(h.calls().contains("start trial-test.r1xr"), "{}", h.calls());
    }
    Ok(())
}

#[test]
fn a_model_error_in_the_cross_thread_step_gets_only_one_fresh_session() -> Result<()> {
    for (last, success) in [("stop", true), ("error", false)] {
        let h = Harness::new("thread-cross-retry")?;
        stage_round(&h)?;
        h.put("answers",&json!([{"notes":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1","change":"settle"}]},{"stop":"error"},{"stop":last,"written":["decisions/x.md"]}]))?;
        let out = h.run("run_thread_round 1")?;
        assert_eq!(
            out.status.success(),
            success,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            h.calls()
                .lines()
                .filter(|c| c.starts_with("start trial-test.r1x"))
                .count(),
            2
        );
        assert_eq!(h.calls().contains("marker advance"), success);
    }
    Ok(())
}

fn handed_worker() -> Value {
    let result = json!({"done":[{"thread":"echo:C0EXAMPLE01","dispositions":[{"handed_on":"decisions/x.md","pointers":["echo:C0EXAMPLE01/0"]}]}],"notes":[{"thread":"echo:C0EXAMPLE01","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/0","for":"echo:C0EXAMPLE01/0","change":"update"}]});
    json!({"text":format!("thread-result {result}")})
}

#[test]
fn a_handed_on_update_reaches_the_ledger_only_after_an_acknowledged_cross_write() -> Result<()> {
    let h = Harness::new("thread-handed-on-applied")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 1, &["w1"])]),
    )?;
    h.put("answers",&json!([handed_worker(),{"written":["decisions/x.md"],"text":"cross-thread-result {\"applied\":[{\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/x.md\",\"pointer\":\"echo:C0EXAMPLE01/0\",\"for\":\"echo:C0EXAMPLE01/0\"}],\"declined\":[]}\ncross-thread step complete"}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines = std::fs::read_to_string(h.root.join("data/dispositions/w1.jsonl"))?;
    let ledger = lines
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(ledger.len(), 1, "{lines}");
    assert_eq!(
        ledger.first().and_then(|r| r.get("session")),
        Some(&json!("trial-test.r1x"))
    );
    assert_eq!(
        ledger.first().and_then(|r| r.get("record")),
        Some(&json!("decisions/x.md"))
    );
    assert!(h.calls().contains("marker advance w1"));
    assert_eq!(
        field(
            &h.get("data/agent-sessions/trial-test.r1x.round.json")?,
            "/notes/0/change"
        )?,
        &json!("update")
    );
    Ok(())
}

#[test]
fn a_cross_decline_gives_a_handed_on_pointer_its_explicit_none_reason() -> Result<()> {
    let h = Harness::new("thread-handed-on-declined")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 1, &["w1"])]),
    )?;
    h.put("answers",&json!([handed_worker(),{"text":"cross-thread-result {\"applied\":[],\"declined\":[{\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/x.md\",\"pointer\":\"echo:C0EXAMPLE01/0\",\"for\":\"echo:C0EXAMPLE01/0\",\"reason\":\"already-recorded\"}]}\ncross-thread step complete"}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let line = std::fs::read_to_string(h.root.join("data/dispositions/w1.jsonl"))?;
    let value: Value = serde_json::from_str(line.trim())?;
    assert_eq!(value.get("disposition"), Some(&json!("none")));
    assert_eq!(
        value.get("reason"),
        Some(&json!("handoff-declined:already-recorded"))
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn an_unapplied_handoff_is_retried_then_blocked_and_never_passes_its_window() -> Result<()> {
    let h = Harness::new("thread-handed-on-missing")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 1, &["w1"])]),
    )?;
    h.put(
        "answers",
        &json!([handed_worker(), {}, handed_worker(), {}]),
    )?;
    let out = h.run(
        "run_thread_round 1; load_thread_state; run_thread_round 2; [ \"$run_failed\" -eq 0 ]",
    )?;
    assert!(!out.status.success());
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/echo:C0EXAMPLE01/count")?, &json!(2));
    assert_eq!(field(&state, "/handled")?, &json!({}));
    assert!(!h.calls().contains("marker advance"));
    Ok(())
}

#[test]
fn a_cross_claim_without_a_successful_record_write_does_not_acknowledge_a_handoff() -> Result<()> {
    let h = Harness::new("thread-handed-on-false-write")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 1, &["w1"])]),
    )?;
    h.put("answers",&json!([handed_worker(),{"text":"cross-thread-result {\"applied\":[{\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/x.md\",\"pointer\":\"echo:C0EXAMPLE01/0\",\"for\":\"echo:C0EXAMPLE01/0\"}],\"declined\":[]}\ncross-thread step complete"}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(
        field(
            &h.get("data/agent-sessions/thread-state.json")?,
            "/failed/echo:C0EXAMPLE01/count"
        )?,
        &json!(1)
    );
    Ok(())
}

#[test]
fn a_missing_note_target_cannot_be_acknowledged_as_declined() -> Result<()> {
    let h = Harness::new("thread-handed-on-missing-target")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("echo:C0EXAMPLE01", 1, &["w1"])]),
    )?;
    h.put("missing-records", &json!(["decisions/x.md"]))?;
    h.put("answers",&json!([handed_worker(),{"text":"cross-thread-result {\"applied\":[],\"declined\":[{\"thread\":\"echo:C0EXAMPLE01\",\"record\":\"decisions/x.md\",\"pointer\":\"echo:C0EXAMPLE01/0\",\"for\":\"echo:C0EXAMPLE01/0\",\"reason\":\"already-recorded\"}]}\ncross-thread step complete"}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(
        field(
            &h.get("data/agent-sessions/thread-state.json")?,
            "/failed/echo:C0EXAMPLE01/count"
        )?,
        &json!(1)
    );
    Ok(())
}

#[test]
fn handed_on_requires_its_note_and_preserves_the_context_restriction() -> Result<()> {
    let h = Harness::new("thread-handed-on-note-contract")?;
    h.put(
        "assignment",
        &json!({"threads":[thread("echo:C0EXAMPLE01",1,&["w1"])]}),
    )?;
    for present in [false, true] {
        let result = json!({"done":[{"thread":"echo:C0EXAMPLE01","dispositions":[{"handed_on":"decisions/x.md","pointers":["echo:C0EXAMPLE01/0"]}]}],"notes":if present {json!([{"thread":"echo:C0EXAMPLE01","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/0","for":"echo:C0EXAMPLE01/0","change":"update","from_context":true}])} else {json!([])}});
        h.put("capture.events.json",&json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":format!("thread-result {result}")}]}}))?;
        let got = h.json("thread_result \"$TEST_ROOT/capture\" \"$TEST_ROOT/assignment\" 0")?;
        assert_eq!(
            field(&got, "/done")?.as_array().map(Vec::len),
            Some(usize::from(present))
        );
        if present {
            assert_eq!(field(&got, "/notes/0/from_context")?, &json!(true));
        }
    }
    Ok(())
}

#[test]
fn a_thread_round_handles_state_larger_than_one_process_argument() -> Result<()> {
    let h = Harness::new("thread-large-saved-state")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    let old_pointers: Vec<_> = (0..5000)
        .map(|n| format!("echo:C0EXAMPLE01/historical-message-{n:06}"))
        .collect();
    let state = json!({
        "version":1,"handled":{"A":{"pointers":old_pointers,"windows":["w1"],"outcome":"record","at":"2026-01-01T00:00:00Z"}},
        "failed":{},"notes":[]
    });
    ensure!(state.to_string().len() > 131_072);
    h.put("data/agent-sessions/thread-state.json", &state)?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        h.calls().contains("marker advance w1"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        h.get("data/agent-sessions/thread-state.json")?
            .pointer("/handled/A/pointers")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(5001)
    );
    Ok(())
}

#[test]
fn a_thread_round_handles_citing_records_larger_than_one_process_argument() -> Result<()> {
    let h = Harness::new("thread-large-citing-records")?;
    let mut entry = thread("A", 1, &["w1"]);
    *entry.get_mut("records").context("thread records")? = json!((0..5000)
        .map(|n| format!("decisions/historical-record-{n:06}.md"))
        .collect::<Vec<_>>());
    ensure!(entry.to_string().len() > 131_072);
    h.put("pending", &answer(&[("w1", None)], &[entry]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        h.calls().contains("marker advance w1"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn a_thread_run_fails_when_its_passed_window_check_reports_an_unreadable_window() -> Result<()> {
    let h = Harness::new("thread-passed-window-unreadable")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    h.put("pending-answers", &json!([answer(&[], &[])]))?;
    let out = h.run("check_passed_windows() { passed_unreadable=1; }; run_threads")?;
    assert!(h.calls().contains("marker advance w1"));
    assert!(
        !out.status.success(),
        "the run ignored its unreadable-window report: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn replay_and_unchanged_rounds_write_no_cycle_log_but_a_changed_round_does() -> Result<()> {
    for (replay, written, wants_log) in [
        (true, true, false),
        (false, false, false),
        (false, true, true),
    ] {
        let h = Harness::new("thread-cycle-log")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
        )?;
        h.put("rules", &json!({"data":{"cycle_log":"metrics/cycles.md"}}))?;
        h.put(
            "answers",
            &json!([{"written":if written {vec!["decisions/x.md"]} else {vec![]}},{}]),
        )?;
        let out = h.run(&format!("replay_mode={replay}; run_thread_round 1"))?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let round = h.root.join("data/agent-sessions/trial-test.r1x.round.json");
        let log = if round.exists() {
            h.get("data/agent-sessions/trial-test.r1x.round.json")?
                .get("cycle_log")
                .cloned()
        } else {
            None
        };
        assert_eq!(
            log.filter(|v| !v.is_null()),
            wants_log.then(|| json!("metrics/cycles.md")),
            "replay={replay}, written={written}"
        );
    }
    Ok(())
}

#[test]
fn a_worker_only_round_sweeps_and_a_finding_starts_repair_before_any_marker_move() -> Result<()> {
    for finding in [true, false] {
        let h = Harness::new("thread-worker-sweep")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
        )?;
        if finding {
            h.put("sweep-fails", &json!(true))?;
        }
        h.put("answers", &json!([{},{"text":"repair did not finish"}]))?;
        let out = h.run("run_thread_round 1")?;
        assert_eq!(
            out.status.success(),
            !finding,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(h.calls().contains("sweep"), "{}", h.calls());
        assert_eq!(h.calls().contains("start trial-test.r1x"), finding);
        assert_eq!(h.calls().contains("marker advance w1"), !finding);
    }
    Ok(())
}

/// The job log holds no record text: a round sweep that finds problems is logged as one line that
/// counts each kind of finding, never as the sweep's answer, whose negative findings quote the
/// record (a real answer's shape below). The cross-thread step still starts, and its session runs
/// the sweep itself.
#[test]
fn a_failed_round_sweep_logs_its_finding_counts_and_no_record_text() -> Result<()> {
    let h = Harness::new("thread-sweep-privacy")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    h.put(
        "sweep-fails",
        &json!({"version":1,"command":"sweep","data":{"files":3,"gaps":[],"ambiguous":[],"stale":[],
            "untiered":[],"unquoted":[],"negatives":[{"path":"decisions/diagnostic.md","line":4,
            "snippet":"Nobody informed Alice about REVIEW_PRIVATE_MESSAGE_SNIPPET. "}],
            "orphans":["decisions/diagnostic.md","index.md"],"rules_missing":false,
            "rules_wrong_type":false,"rules_oversize":null,"ingest_notes_invalid":null,
            "schema_violations":[],"frontmatter_invalid":[]}}),
    )?;
    h.put("answers", &json!([{},{"text":"repair did not finish"}]))?;
    let out = h.run("run_thread_round 1")?;
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !log.contains("REVIEW_PRIVATE_MESSAGE_SNIPPET") && !log.contains("Nobody informed"),
        "the job log holds the sweep's record text: {log}"
    );
    assert!(
        log.lines().any(|line| line
            == "run-cycle: round sweep found problems (negatives 1, orphans 2); starting the cross-thread step"),
        "the job log does not count the sweep's findings: {log}"
    );
    assert!(h.calls().contains("start trial-test.r1x"), "{}", h.calls());
    Ok(())
}

#[test]
fn a_configured_cycle_log_adds_a_real_commit_for_a_changed_round_but_not_two_reconciled_replays(
) -> Result<()> {
    let h = Harness::new("thread-replay-real-commits")?;
    let tree = h.root.join("graph");
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::create_dir_all(tree.join("metrics"))?;
    let git = |args: &[&str]| -> Result<String> {
        let out = Command::new("git")
            .arg("-C")
            .arg(&tree)
            .args([
                "-c",
                "user.name=Example",
                "-c",
                "user.email=example@example.com",
            ])
            .args(args)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(String::from_utf8(out.stdout)?.trim().to_owned())
    };
    git(&["init", "--initial-branch=main"])?;
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\ncycle_log: metrics/cycles.md\n---\n",
    )?;
    std::fs::write(tree.join("decisions/x.md"), "original record\n")?;
    git(&["add", "rules.md", "decisions/x.md"])?;
    git(&["commit", "-m", "initial graph"])?;
    let before = git(&["rev-parse", "HEAD"])?;
    std::fs::write(
        h.root.join("after-session"),
        r#"#!/bin/sh
set -eu
tree="$TEST_ROOT/graph"
if [ -f "$1.round.json" ]; then
    jq -e '.cycle_log != null' "$1.round.json" >/dev/null || exit 0
    printf '%s\n' 'round entry' >> "$tree/metrics/cycles.md"
    git -C "$tree" add metrics/cycles.md
    git -C "$tree" -c user.name=Example -c user.email=example@example.com commit -qm 'cycle entry'
elif printf '%s' "$2" | jq -e '(.written//[])|length>0' >/dev/null; then
    printf '%s\n' 'updated record' > "$tree/decisions/x.md"
    git -C "$tree" add decisions/x.md
    git -C "$tree" -c user.name=Example -c user.email=example@example.com commit -qm 'update record'
fi
"#,
    )?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
    )?;
    h.put("rules", &json!({"data":{"cycle_log":"metrics/cycles.md"}}))?;
    h.put("answers", &json!([{"written":["decisions/x.md"]},{}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reconciled = git(&["rev-parse", "HEAD"])?;
    assert_ne!(reconciled, before);
    assert_eq!(
        git(&["rev-list", "--count", &format!("{before}..{reconciled}")])?,
        "2"
    );
    assert_eq!(
        std::fs::read_to_string(tree.join("metrics/cycles.md"))?,
        "round entry\n"
    );
    for round in 2..=3 {
        h.put("starts", &json!(0))?;
        h.put("answers", &json!([{}]))?;
        let out=h.run(&format!("replay_mode=true; thread_state=$(printf '%s' \"$thread_state\" | jq -c '.handled={{}}'); run_thread_round {round}"))?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(git(&["rev-parse", "HEAD"])?, reconciled);
    }
    Ok(())
}

#[test]
fn unchanged_worker_puts_write_no_cycle_entry_and_one_changed_put_writes_one() -> Result<()> {
    for changed in [false, true] {
        let h = Harness::new("thread-cycle-change-evidence")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[thread("A", 1, &["w1"])]),
        )?;
        h.put("rules", &json!({"data":{"cycle_log":"metrics/cycles.md"}}))?;
        h.put("answers",&json!([{
            "written":["decisions/same.md","decisions/edited.md"],
            "write_changes":[{"path":"decisions/same.md","changed":false},{"path":"decisions/edited.md","changed":changed}]
        },{}]))?;
        std::fs::write(
            h.root.join("after-session"),
            r#"#!/bin/sh
if [ -f "$1.round.json" ] && jq -e '.cycle_log != null' "$1.round.json" >/dev/null; then
    printf '%s\n' 'cycle entry' >> "$TEST_ROOT/cycle-log"
fi
"#,
        )?;
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let log = std::fs::read_to_string(h.root.join("cycle-log")).unwrap_or_default();
        assert_eq!(log.lines().count(), usize::from(changed));
        if changed {
            let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
            assert_eq!(
                round.pointer("/changes/trial-test.r1w1"),
                Some(&json!([
                    {"path":"decisions/edited.md","changed":true},{"path":"decisions/same.md","changed":false}
                ]))
            );
        }
    }
    Ok(())
}

/// A note of thread `thread` on `record`, proved by `pointer`.
fn note_on(thread: &str, record: &str, pointer: &str) -> Value {
    json!({"thread":thread,"record":record,"pointer":pointer,"change":"update"})
}

/// The distinct records of the notes in session `session`'s round file, in its order.
fn round_records(h: &Harness, session: &str) -> Result<Vec<String>> {
    let round = h.get(&format!("data/agent-sessions/{session}.round.json"))?;
    let mut records: Vec<String> = Vec::new();
    for note in field(&round, "/notes")?
        .as_array()
        .with_context(|| format!("no notes in {round}"))?
    {
        let record = field(note, "/record")?
            .as_str()
            .context("record path")?
            .to_owned();
        if !records.contains(&record) {
            records.push(record);
        }
    }
    Ok(records)
}

/// The cross step's sessions this round started, in order.
fn cross_starts(h: &Harness) -> Vec<String> {
    h.calls()
        .lines()
        .filter(|line| line.starts_with("start trial-test.r1x"))
        .map(str::to_owned)
        .collect()
}

/// Seven records' notes, one record with two, go to three cross sessions run one after another:
/// at most three records each, in path order, and all notes of a record in one session.
#[test]
fn seven_noted_records_run_three_cross_sessions_of_at_most_three_records() -> Result<()> {
    let h = Harness::new("thread-cross-chunks")?;
    stage_round(&h)?;
    let notes: Vec<Value> = ["g", "c", "a", "e", "b", "f", "d"]
        .iter()
        .map(|name| note_on("A", &format!("decisions/{name}.md"), "echo:C0EXAMPLE01/1"))
        .chain([note_on("B", "decisions/c.md", "echo:C0EXAMPLE01/2")])
        .collect();
    h.put("answers", &json!([{"notes":notes}]))?;
    let out = h.run("run_thread_round 1 || :")?;
    assert_eq!(
        cross_starts(&h),
        [
            "start trial-test.r1x",
            "start trial-test.r1x2",
            "start trial-test.r1x3"
        ],
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        round_records(&h, "trial-test.r1x")?,
        ["decisions/a.md", "decisions/b.md", "decisions/c.md"]
    );
    assert_eq!(
        round_records(&h, "trial-test.r1x2")?,
        ["decisions/d.md", "decisions/e.md", "decisions/f.md"]
    );
    assert_eq!(round_records(&h, "trial-test.r1x3")?, ["decisions/g.md"]);
    let first = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    let on_c = field(&first, "/notes")?
        .as_array()
        .context("notes")?
        .iter()
        .filter(|note| note.get("record") == Some(&json!("decisions/c.md")))
        .count();
    assert_eq!(on_c, 2, "{first}");
    Ok(())
}

/// The cycle log is one entry a round, so only the round's last cross session is given it.
#[test]
fn only_the_last_cross_session_gets_the_cycle_log() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-log")?;
    stage_round(&h)?;
    h.put("rules", &json!({"data":{"cycle_log":"metrics/cycles.md"}}))?;
    let notes: Vec<Value> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| note_on("A", &format!("decisions/{name}.md"), "echo:C0EXAMPLE01/1"))
        .collect();
    h.put(
        "answers",
        &json!([{"notes":notes,"written":["decisions/own.md"]}]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    assert_eq!(
        cross_starts(&h),
        ["start trial-test.r1x", "start trial-test.r1x2"],
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = |session: &str| -> Result<Value> {
        Ok(field(
            &h.get(&format!("data/agent-sessions/{session}.round.json"))?,
            "/cycle_log",
        )?
        .clone())
    };
    assert_eq!(log("trial-test.r1x")?, Value::Null);
    assert_eq!(log("trial-test.r1x2")?, json!("metrics/cycles.md"));
    Ok(())
}

/// A cross session after the first that its time limit stopped makes the step not finish: the
/// thread whose notes the first session applied stays handled, the thread whose note the second
/// was to apply goes back and counts a failure, and the marker stays.
#[test]
fn a_second_cross_session_that_fails_keeps_the_threads_the_first_applied() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-fails")?;
    stage_round(&h)?;
    let notes = json!([
        note_on("A", "decisions/a1.md", "echo:C0EXAMPLE01/1"),
        note_on("A", "decisions/a2.md", "echo:C0EXAMPLE01/1"),
        note_on("A", "decisions/a3.md", "echo:C0EXAMPLE01/1"),
        note_on("B", "decisions/b1.md", "echo:C0EXAMPLE01/2")
    ]);
    h.put(
        "answers",
        &json!([
            {"notes":notes},
            {"written":["decisions/a1.md","decisions/a2.md","decisions/a3.md"]},
            {}
        ]),
    )?;
    stop_workers_at_the_time_limit(&h, "*.r1x2")?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    assert_eq!(
        cross_starts(&h),
        ["start trial-test.r1x", "start trial-test.r1x2"],
        "{stderr}"
    );
    assert!(
        stderr.contains("the cross-thread step of round 1 did not finish"),
        "{stderr}"
    );
    assert!(!h.calls().contains("marker advance"), "{}", h.calls());
    assert_eq!(handled_keys(&h)?, ["A", "C"]);
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(field(&state, "/failed/B/count")?, &json!(1), "{state}");
    ensure!(state.pointer("/failed/A").is_none(), "{state}");
    Ok(())
}

/// A cross session after the first starts only with five minutes left; without them the step
/// does not finish. The control in the same test leaves eight minutes, and the second session
/// starts with them.
#[test]
fn a_cross_session_after_the_first_needs_five_minutes() -> Result<()> {
    for (elapsed, second) in [(2850, false), (2500, true)] {
        let h = Harness::new("thread-cross-chunk-minutes")?;
        stage_round(&h)?;
        let notes: Vec<Value> = ["a", "b", "c", "d"]
            .iter()
            .map(|name| note_on("A", &format!("decisions/{name}.md"), "echo:C0EXAMPLE01/1"))
            .collect();
        h.put(
            "answers",
            &json!([{"notes":notes}, {"elapsed":elapsed}, {}]),
        )?;
        let out = h.run("run_started=100; run_thread_round 1 || :")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(
            h.calls().contains("start trial-test.r1x2"),
            second,
            "{elapsed}: {stderr}"
        );
        if second {
            assert_eq!(
                std::fs::read_to_string(
                    h.root.join("data/agent-sessions/trial-test.r1x2.minutes")
                )?
                .trim(),
                "8"
            );
        } else {
            assert!(
                stderr
                    .contains("fewer than 5 minutes left for cross-thread session trial-test.r1x2"),
                "{stderr}"
            );
            assert!(
                stderr.contains("the cross-thread step of round 1 did not finish"),
                "{stderr}"
            );
        }
    }
    Ok(())
}

/// Each note of the round, and each review item the gate judged, is logged with its
/// acknowledgement and written to the round's notes file: applied, declined with its reason, or
/// unacknowledged; when the step does not finish too.
#[test]
fn each_note_ack_is_logged_and_written_to_the_round_notes_file() -> Result<()> {
    for finishes in [true, false] {
        let h = Harness::new("thread-note-acks")?;
        let mut with_record = thread("A", 1, &["w1"]);
        with_record
            .as_object_mut()
            .context("thread")?
            .insert("records".into(), json!(["decisions/r.md"]));
        h.put(
            "pending",
            &answer(
                &[("w1", None), ("w2", None)],
                &[
                    with_record,
                    thread("B", 1, &["w1"]),
                    thread("C", 1, &["w2"]),
                ],
            ),
        )?;
        let x = note_on("A", "decisions/x.md", "echo:C0EXAMPLE01/1");
        let y = note_on("B", "decisions/y.md", "echo:C0EXAMPLE01/2");
        let z = note_on("C", "decisions/z.md", "echo:C0EXAMPLE01/3");
        let changed = json!({"record":"decisions/r.md","verdict":"changed","reason":"settled","evidence":["echo:C0EXAMPLE01/9"]});
        let result = json!({
            "applied":[{"thread":"A","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1"}],
            "declined":[{"thread":"B","record":"decisions/y.md","pointer":"echo:C0EXAMPLE01/2","reason":"unsupported"}]
        });
        h.put(
            "answers",
            &json!([
                {"notes":[x, y, z]},
                {"text":format!("review-verdict {changed}")},
                {"written":["decisions/x.md"],"text":format!("cross-thread-result {result}\ncross-thread step complete")},
                {}
            ]),
        )?;
        if !finishes {
            stop_workers_at_the_time_limit(&h, "*.r1x")?;
        }
        let out = h.run("run_thread_round 1 || :")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        let review = if finishes {
            "declined unsupported"
        } else {
            "unacknowledged"
        };
        let lines = [
            "run-cycle: round 1: note A decisions/x.md echo:C0EXAMPLE01/1: ".to_owned()
                + if finishes { "applied" } else { "unacknowledged" },
            "run-cycle: round 1: note B decisions/y.md echo:C0EXAMPLE01/2: ".to_owned()
                + if finishes { "declined unsupported" } else { "unacknowledged" },
            "run-cycle: round 1: note C decisions/z.md echo:C0EXAMPLE01/3: unacknowledged".to_owned(),
            format!("run-cycle: round 1: note review:trial-test.r1v1 decisions/r.md echo:C0EXAMPLE01/9: {review}"),
        ];
        for line in &lines {
            assert!(
                stderr.lines().any(|l| l == line),
                "{finishes}: missing `{line}` in {stderr}"
            );
        }
        check_round_notes_file(&h, finishes)?;
    }
    Ok(())
}

/// The round's notes file of [`each_note_ack_is_logged_and_written_to_the_round_notes_file`]:
/// root's 0600, each note with its acknowledgement and the session that acknowledged it or was to.
fn check_round_notes_file(h: &Harness, finishes: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let path = "data/agent-sessions/trial-test.r1.notes.json";
    let written = h.get(path)?;
    let text = |entry: &Value, key: &str| -> String {
        entry
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let entries: Vec<[String; 5]> = written
        .as_array()
        .context("notes file")?
        .iter()
        .map(|n| {
            [
                text(n, "record"),
                text(n, "ack"),
                text(n, "reason"),
                text(n, "change"),
                text(n, "session"),
            ]
        })
        .collect();
    let entry = |record: &str, ack: &str, reason: &str, change: &str, session: &str| {
        [record, ack, reason, change, session].map(str::to_owned)
    };
    let want = if finishes {
        vec![
            entry("decisions/x.md", "applied", "", "update", "trial-test.r1x"),
            entry(
                "decisions/y.md",
                "declined",
                "unsupported",
                "update",
                "trial-test.r1x",
            ),
            entry("decisions/z.md", "none", "", "update", "trial-test.r1x"),
            entry(
                "decisions/r.md",
                "declined",
                "unsupported",
                "settle",
                "trial-test.r1g",
            ),
        ]
    } else {
        vec![
            entry("decisions/x.md", "none", "", "update", "trial-test.r1x"),
            entry("decisions/y.md", "none", "", "update", "trial-test.r1x"),
            entry("decisions/z.md", "none", "", "update", "trial-test.r1x"),
            entry("decisions/r.md", "none", "", "settle", "trial-test.r1v1"),
        ]
    };
    assert_eq!(entries, want, "{finishes}: {written}");
    assert_eq!(
        std::fs::metadata(h.root.join(path))?.permissions().mode() & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn a_numbered_cross_session_is_a_session_of_the_run() -> Result<()> {
    let value = crate::fixtures::contract_value(
        r#"["x.r1x2","x.r1x2r","x.r1x10","x.r1x","x.r1xr","x.r1x1","x.r1x0","x.r1x01","x.r1x2rr"] | map(session_name("x"))"#,
    )?;
    assert_eq!(value, "[true,true,true,true,true,false,false,false,false]");
    Ok(())
}

/// Notes on four records: three for thread A, one for thread B, so B's note is in the second
/// cross session.
fn two_chunk_notes(h: &Harness) -> Result<()> {
    stage_round(h)?;
    h.put(
        "notes-a-b",
        &json!([
            note_on("A", "decisions/a.md", "echo:C0EXAMPLE01/1"),
            note_on("A", "decisions/b.md", "echo:C0EXAMPLE01/1"),
            note_on("A", "decisions/c.md", "echo:C0EXAMPLE01/1"),
            note_on("B", "decisions/d.md", "echo:C0EXAMPLE01/2")
        ]),
    )
}

fn notes_a_b(h: &Harness) -> Result<Value> {
    h.get("notes-a-b")
}

/// The last cross session writes the cycle log, so it is given what the earlier ones changed:
/// its round file's `changes` and `written` hold each earlier session's puts by that session's
/// name, as they hold each worker's.
#[test]
fn a_later_cross_session_is_given_what_the_earlier_ones_changed() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-changes")?;
    two_chunk_notes(&h)?;
    h.put(
        "answers",
        &json!([{"notes":notes_a_b(&h)?}, {"written":["decisions/a.md"]}, {}]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    let round = h.get("data/agent-sessions/trial-test.r1x2.round.json")?;
    assert_eq!(
        round.pointer("/written/trial-test.r1x"),
        Some(&json!(["decisions/a.md"])),
        "{round}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let changed = round
        .pointer("/changes/trial-test.r1x")
        .and_then(Value::as_array)
        .is_some_and(|changes| {
            changes.iter().any(|c| {
                c.get("path") == Some(&json!("decisions/a.md"))
                    && c.get("changed") == Some(&json!(true))
            })
        });
    assert!(changed, "{round}");
    Ok(())
}

/// When writing the notes file fails, the cross sessions are still locked before the round ends,
/// and the round ends naming that failure, not the cite gate's.
#[test]
fn the_cross_sessions_are_locked_when_the_notes_file_fails() -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let h = Harness::new("thread-cross-lock-on-report-failure")?;
    two_chunk_notes(&h)?;
    h.put("answers", &json!([{"notes":notes_a_b(&h)?}, {}, {}]))?;
    let out = h.run("report_note_acks() { return 1; }; run_thread_round 1 || :")?;
    for session in ["trial-test.r1x", "trial-test.r1x2"] {
        let mode = std::fs::metadata(
            h.root
                .join(format!("data/agent-sessions/{session}.round.json")),
        )?
        .permissions()
        .mode()
            & 0o777;
        assert_eq!(
            mode,
            0o600,
            "{session}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "run-cycle: the note acknowledgements of round 1 could not be written; no window of this round is passed"
        ),
        "{stderr}"
    );
    assert!(
        !stderr.contains("the cite gate of round 1 did not finish"),
        "{stderr}"
    );
    Ok(())
}

/// A thread whose note a cross session left unacknowledged counts a failure that names that
/// session, not the round's last one.
#[test]
fn a_waiting_threads_failure_names_the_session_that_held_its_note() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-failure-session")?;
    two_chunk_notes(&h)?;
    let none = json!({"applied":[],"declined":[]});
    h.put(
        "answers",
        &json!([
            {"notes":notes_a_b(&h)?},
            {"text":format!("cross-thread-result {none}\ncross-thread step complete")},
            {"written":["decisions/d.md"]}
        ]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(
        state.pointer("/failed/A/sessions"),
        Some(&json!(["trial-test.r1x"])),
        "{state}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

/// A cross session that never started was given no note, so its threads go back to their state
/// from before the round and count no failure; the threads an earlier session applied stay
/// handled.
#[test]
fn a_cross_session_that_never_started_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-not-started")?;
    two_chunk_notes(&h)?;
    h.put(
        "answers",
        &json!([
            {"notes":notes_a_b(&h)?},
            {"elapsed":2850,"written":["decisions/a.md","decisions/b.md","decisions/c.md"]},
            {}
        ]),
    )?;
    let out = h.run("run_started=100; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!h.calls().contains("start trial-test.r1x2"), "{stderr}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    ensure!(state.pointer("/failed/B").is_none(), "{state}\n{stderr}");
    ensure!(state.pointer("/handled/B").is_none(), "{state}");
    ensure!(state.pointer("/handled/A").is_some(), "{state}");
    Ok(())
}

/// The first cross session, too, when it never starts (the workers left the run no minute for
/// it): its threads go back and count no failure.
#[test]
fn a_first_cross_session_that_never_started_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-first-not-started")?;
    two_chunk_notes(&h)?;
    h.put("answers", &json!([{"notes":notes_a_b(&h)?,"elapsed":3100}]))?;
    let out = h.run("run_started=100; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!h.calls().contains("start trial-test.r1x"), "{stderr}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    for key in ["A", "B"] {
        ensure!(
            state.pointer(&format!("/failed/{key}")).is_none(),
            "{key}: {state}\n{stderr}"
        );
        ensure!(
            state.pointer(&format!("/handled/{key}")).is_none(),
            "{key}: {state}"
        );
    }
    Ok(())
}

/// A round whose notes name more records than `MAX_CROSS_CHUNKS` sessions hold starts no cross
/// session and says so; no session was given the notes, so their threads count no failure.
#[test]
fn notes_past_the_chunk_limit_count_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-limit")?;
    two_chunk_notes(&h)?;
    h.put("answers", &json!([{"notes":notes_a_b(&h)?}]))?;
    let out = h.run("MAX_CROSS_CHUNKS=1; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "run-cycle: round 1: the notes name more records than 1 cross-thread sessions hold; the step does not finish"
        ),
        "{stderr}"
    );
    assert!(!h.calls().contains("start trial-test.r1x"), "{stderr}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    ensure!(
        state
            .get("failed")
            .and_then(Value::as_object)
            .is_none_or(serde_json::Map::is_empty),
        "{state}\n{stderr}"
    );
    Ok(())
}

/// The last cross session writes the cycle log, which names every declined and unapplied note,
/// so its round file's `earlier` lists the earlier chunks' notes with their acknowledgements.
#[test]
fn the_last_cross_session_is_given_the_earlier_chunks_acknowledgements() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-earlier")?;
    two_chunk_notes(&h)?;
    let result = json!({
        "applied":[{"thread":"A","record":"decisions/b.md","pointer":"echo:C0EXAMPLE01/1"}],
        "declined":[{"thread":"A","record":"decisions/a.md","pointer":"echo:C0EXAMPLE01/1","reason":"nothing-new"}]
    });
    h.put(
        "answers",
        &json!([
            {"notes":notes_a_b(&h)?},
            {"written":["decisions/b.md"],"text":format!("cross-thread-result {result}\ncross-thread step complete")},
            {}
        ]),
    )?;
    let out = h.run("run_thread_round 1 || :")?;
    let round = h.get("data/agent-sessions/trial-test.r1x2.round.json")?;
    let earlier: Vec<(String, String, String)> = round
        .get("earlier")
        .and_then(Value::as_array)
        .with_context(|| {
            format!(
                "no earlier list in {round}: {}",
                String::from_utf8_lossy(&out.stderr)
            )
        })?
        .iter()
        .map(|n| {
            let text = |key: &str| {
                n.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            (text("record"), text("ack"), text("reason"))
        })
        .collect();
    assert_eq!(
        earlier,
        [
            ("decisions/a.md", "declined", "nothing-new"),
            ("decisions/b.md", "applied", ""),
            ("decisions/c.md", "none", ""),
        ]
        .map(|(r, a, s)| (r.to_owned(), a.to_owned(), s.to_owned()))
    );
    let first = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(first.get("earlier"), Some(&json!([])), "{first}");
    Ok(())
}

/// A cite gate that finished is never logged as skipped, even when the round then fails to write
/// its notes file.
#[test]
fn a_finished_gate_is_not_logged_as_skipped() -> Result<()> {
    let h = Harness::new("thread-gate-not-skipped")?;
    let mut with_record = thread("A", 1, &["w1"]);
    with_record
        .as_object_mut()
        .context("thread")?
        .insert("records".into(), json!(["decisions/r.md"]));
    h.put("pending", &answer(&[("w1", None)], &[with_record]))?;
    let changed = json!({"record":"decisions/r.md","verdict":"changed","reason":"settled","evidence":["echo:C0EXAMPLE01/9"]});
    h.put(
        "answers",
        &json!([{}, {"text":format!("review-verdict {changed}")}, {}]),
    )?;
    let out = h.run("report_note_acks() { return 1; }; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert!(!stderr.contains("cite gate skipped"), "{stderr}");
    Ok(())
}
