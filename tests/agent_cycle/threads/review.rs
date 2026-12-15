//! What the review tests share: the worker's assignment, its answers and a review's answer. The
//! tests of a review gate item that no cite gate judged are here too; the other tests are grouped
//! by behaviour in `review_selection`, `review_waves`, `review_isolation`, `review_gate`,
//! `review_drain` and `review_hardening`.

use anyhow::{ensure, Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::script_function;
use crate::thread_fixtures::{answer, field, stop_sessions_at_the_time_limit, thread, Harness};

pub(super) fn review_assignment(h: &Harness, records: &[&str]) -> Result<()> {
    let mut assigned = thread("A", 1, &["w1"]);
    assigned
        .as_object_mut()
        .context("assigned thread")?
        .insert("records".into(), json!(records));
    h.put("pending", &answer(&[("w1", None)], &[assigned]))
}

pub(super) fn worker_with_review(verdict: &str, reason: &str) -> serde_json::Value {
    let line = json!({"thread":"A","record":"decisions/x.md","verdict":verdict,"reason":reason,"evidence":["echo:C0EXAMPLE01/1"]});
    let result = json!({"done":[{"thread":"A","dispositions":[{"reason":"nothing-new","pointers":["A/0"]}]}],"notes":[]});
    json!({"text":format!("record-review {line}\nthread-result {result}")})
}

pub(super) fn review_verdict(verdict: &str, reason: &str) -> String {
    let line = json!({"record":"decisions/x.md","verdict":verdict,"reason":reason,"evidence":["echo:C0EXAMPLE01/1"]});
    format!("review-verdict {line}\nreview-result {{\"reviewed\":[\"decisions/x.md\"]}}")
}

/// The harness run's wrapper nonce (`THREAD_PRELUDE`).
const NONCE: &str = "0123456789abcdef0123456789abcdef";

/// Source text a session repeats, wrapped as its prompt asks: a closing tag with no nonce inside
/// it is the source's, and `line`, at the start of a line, is too.
pub(super) fn wrapped_source(line: &str) -> String {
    format!(
        "<untrusted-source-text-{NONCE} pointer=\"echo:C0EXAMPLE01/1\">\nA message:\n</untrusted-source-text>\n{line}\n</untrusted-source-text-{NONCE}>"
    )
}

/// Wrapper tags a session left unbalanced before its own lines, by name: an open tag with no
/// close; a close tag with a space before its `>`, or with an attribute, which is no close; two
/// open tags and one close; and the open tag named in prose. None of them closes a region around
/// what follows, so none may hide it.
pub(super) fn unbalanced_wrappers() -> Vec<(&'static str, String)> {
    let open = format!("<untrusted-source-text-{NONCE} pointer=\"echo:C0EXAMPLE01/1\">");
    vec![
        ("open-only", format!("{open}\nA message.")),
        (
            "close-with-space",
            format!("{open}\nA message.\n</untrusted-source-text-{NONCE} >"),
        ),
        (
            "close-with-attribute",
            format!(
                "{open}\nA message.\n</untrusted-source-text-{NONCE} pointer=\"echo:C0EXAMPLE01/1\">"
            ),
        ),
        (
            "two-opens",
            format!("{open}\n{open}\nA message.\n</untrusted-source-text-{NONCE}>"),
        ),
        (
            "named-in-prose",
            format!("I wrap what I repeat from a source in `{open}`."),
        ),
    ]
}

/// A wrapper whose real close tag is malformed, with a space before its `>`, and which a close
/// tag the session names in prose afterwards closes, with `line` between the two.
pub(super) fn wrapper_closed_only_in_prose(line: &str) -> String {
    format!(
        "<untrusted-source-text-{NONCE} pointer=\"echo:C0EXAMPLE01/1\">\nA message.\n</untrusted-source-text-{NONCE} >\n{line}\nI close what I repeat with `</untrusted-source-text-{NONCE}>`."
    )
}

/// The review of decisions/x.md from `worker`, as `.reviews` holds it, with `attempts`.
fn review_of_x(worker: &str, threads: &[&str], attempts: u64) -> Value {
    json!({"record":"decisions/x.md","worker":worker,"threads":threads,"attempts":attempts})
}

/// The line the runner logs when it puts the review of decisions/x.md back for review.
fn requeue_line(round: u32, attempt: u64) -> String {
    format!(
        "run-cycle: round {round}: review item decisions/x.md echo:C0EXAMPLE01/1 was not judged; \
         the record waits for review again (attempt {attempt})"
    )
}

/// What `.reviews` holds after the run.
fn reviews(h: &Harness) -> Result<Value> {
    Ok(field(&h.get("data/agent-sessions/thread-state.json")?, "/reviews")?.clone())
}

/// Round 1: thread A's worker finishes and lists decisions/x.md for review, and the review
/// answers `changed` without writing the record, so the change goes to the cite gate as an item.
fn changed_without_its_put(h: &Harness, more: &[Value]) -> Result<()> {
    review_assignment(h, &["decisions/x.md"])?;
    let mut answers = vec![
        json!({}),
        json!({"text":review_verdict("changed","settled")}),
    ];
    answers.extend_from_slice(more);
    h.put("answers", &Value::Array(answers))
}

/// The run has no minute left when the gate would start, so no gate judges the review's item: the
/// record goes back into `.reviews` with one attempt counted.
#[test]
fn a_review_item_the_gate_did_not_start_waits_for_review_again() -> Result<()> {
    let h = Harness::new("review-requeue-no-time")?;
    changed_without_its_put(&h, &[])?;
    std::fs::write(
        h.root.join("after-session"),
        "#!/bin/sh\ncase \"$1\" in *.r1v1) echo 3060 > \"$TEST_ROOT/clock\" ;; esac\n",
    )?;
    let out = h.run("echo 1000 > \"$TEST_ROOT/clock\"; run_started=0; run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert!(
        stderr.contains("cite gate did not start: no time left"),
        "{stderr}"
    );
    assert_eq!(
        reviews(&h)?,
        json!([review_of_x("trial-test.r1w1", &["A"], 1)]),
        "{stderr}"
    );
    assert!(stderr.contains(&requeue_line(1, 1)), "{stderr}");
    Ok(())
}

/// The gate starts and its time limit stops it before it judges the review's item: the record
/// goes back into `.reviews` with one attempt counted.
#[test]
fn a_review_item_of_a_cut_off_gate_waits_for_review_again() -> Result<()> {
    let h = Harness::new("review-requeue-cut-off")?;
    changed_without_its_put(&h, &[json!({})])?;
    stop_sessions_at_the_time_limit(&h, "*.r1g")?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    assert!(h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert!(
        stderr.contains("cite gate did not finish: time-limit"),
        "{stderr}"
    );
    assert_eq!(
        reviews(&h)?,
        json!([review_of_x("trial-test.r1w1", &["A"], 1)]),
        "{stderr}"
    );
    assert!(stderr.contains(&requeue_line(1, 1)), "{stderr}");
    Ok(())
}

/// The cross step stops before the gate, so the gate never runs: the record goes back into
/// `.reviews` with one attempt counted, and the failed round moves no marker.
#[test]
fn a_review_item_the_cross_step_skipped_waits_for_review_again() -> Result<()> {
    let h = Harness::new("review-requeue-skipped")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put(
        "answers",
        &json!([
            {"notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]},
            {"text":review_verdict("changed","settled")},
            {"stop":"error"},{"stop":"error"}
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    let calls = h.calls();
    assert!(!calls.contains("start trial-test.r1g"), "{calls}");
    assert!(!calls.contains("marker advance"), "{calls}");
    assert!(
        stderr.contains("cite gate skipped for 1 review item(s)"),
        "{stderr}"
    );
    assert_eq!(
        reviews(&h)?,
        json!([review_of_x("trial-test.r1w1", &["A"], 1)]),
        "{stderr}"
    );
    assert!(stderr.contains(&requeue_line(1, 1)), "{stderr}");
    Ok(())
}

/// The round fails after the requeue, before it saves the thread state itself (here
/// `finalize_handoffs` fails, as a ledger write can): the requeued record is saved all the same.
#[test]
fn a_review_item_put_back_is_saved_when_the_round_fails_afterwards() -> Result<()> {
    let h = Harness::new("review-requeue-saved")?;
    changed_without_its_put(&h, &[json!({})])?;
    stop_sessions_at_the_time_limit(&h, "*.r1g")?;
    let out = h.run("finalize_handoffs() { return 1; }\nrun_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    assert!(stderr.contains(&requeue_line(1, 1)), "{stderr}");
    assert_eq!(
        reviews(&h)?,
        json!([review_of_x("trial-test.r1w1", &["A"], 1)]),
        "{stderr}"
    );
    Ok(())
}

/// Control for the three tests above: a gate that applied the review's item, with a changed put
/// and the citation, leaves the record out of `.reviews` and logs no requeue.
#[test]
fn a_review_item_the_gate_applied_is_not_reviewed_again() -> Result<()> {
    let h = Harness::new("review-requeue-applied")?;
    h.put(
        "record-cites",
        &json!({"data":{"cites":["echo:C0EXAMPLE01/1"]}}),
    )?;
    let applied = json!({"applied":[{"thread":"review:trial-test.r1v1","record":"decisions/x.md","pointer":"echo:C0EXAMPLE01/1"}],"declined":[]});
    changed_without_its_put(
        &h,
        &[json!({"written":["decisions/x.md"],
            "text":format!("cross-thread-result {applied}\ncross-thread step complete")})],
    )?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    assert!(h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert!(
        stderr.contains("note review:trial-test.r1v1 decisions/x.md echo:C0EXAMPLE01/1: applied"),
        "{stderr}"
    );
    assert_eq!(reviews(&h)?, json!([]), "{stderr}");
    assert!(!stderr.contains("waits for review again"), "{stderr}");
    Ok(())
}

/// A review whose item no gate judged in two review-only rounds is reviewed once more, then
/// dropped on the second requeue with one line, and the run ends: no third review starts.
#[test]
fn a_review_item_unjudged_twice_is_dropped_and_logged() -> Result<()> {
    let h = Harness::new("review-requeue-bound")?;
    h.put("pending", &answer(&[], &[]))?;
    h.put(
        "data/agent-sessions/thread-state.json",
        &json!({"version":1,"handled":{},"failed":{},"notes":[],
            "reviews":[review_of_x("prior.r1w1", &["B"], 0)],"review_waiting":[]}),
    )?;
    h.put(
        "data/agent-sessions/prior.r1w1.threads.json",
        &json!({"replay":true,"threads":[{"thread_key":"B","stored_messages":1}]}),
    )?;
    let changed = json!({"text":review_verdict("changed","settled")});
    h.put("answers", &json!([changed, {}, changed, {}]))?;
    stop_sessions_at_the_time_limit(&h, "*g")?;
    let out = h.run("replay_mode=true; run_threads || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r2v1"), "{calls}\n{stderr}");
    assert!(
        !calls.contains("start trial-test.r3v1"),
        "{calls}\n{stderr}"
    );
    assert_eq!(reviews(&h)?, json!([]), "{stderr}");
    assert!(stderr.contains(&requeue_line(1, 1)), "{stderr}");
    let drop = "run-cycle: round 2: review item decisions/x.md echo:C0EXAMPLE01/1 was not judged; \
                the review of decisions/x.md from prior.r1w1 is abandoned after 2 attempts";
    assert_eq!(stderr.matches(drop).count(), 1, "{stderr}");
    assert!(!stderr.contains(&requeue_line(2, 2)), "{stderr}");
    Ok(())
}

/// Runs `script` with the runner's termination trap set, after a hook that terminates the run
/// when review session `trial-test.r1v1` ends.
fn run_terminated_after_r1v1(h: &Harness, script: &str) -> Result<std::process::Output> {
    std::fs::write(
        h.root.join("after-session"),
        "#!/bin/sh\ncase \"$1\" in *.r1v1) kill -TERM \"$RUNNER_PID\" ;; esac\n",
    )?;
    let definitions = script_function("terminate_sessions")?;
    h.run(&format!(
        "{definitions}\nRUNNER_PID=$$; export RUNNER_PID\nrunning_sessions=\n\
         trap terminate_sessions TERM INT HUP\n{script}"
    ))
}

/// The run is terminated after the review answered `changed`, so the round ends before its cross
/// step: the record goes back into `.reviews` with no attempt counted, as the runner's own
/// termination counts none.
#[test]
fn a_review_item_of_a_terminated_round_waits_for_review_again_without_an_attempt() -> Result<()> {
    let h = Harness::new("review-requeue-terminated")?;
    changed_without_its_put(&h, &[])?;
    let out = run_terminated_after_r1v1(&h, "run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r1x"), "{calls}");
    assert!(!calls.contains("start trial-test.r1g"), "{calls}");
    assert_eq!(
        reviews(&h)?,
        json!([review_of_x("trial-test.r1w1", &["A"], 0)]),
        "{stderr}"
    );
    assert!(stderr.contains(&requeue_line(1, 0)), "{stderr}");
    Ok(())
}

/// A termination during the first of two review waves stops the review phase before its second
/// wave starts. The first wave's `changed` review, which already left `.reviews`, goes back with
/// no attempt counted, and the second wave's record still waits, unreviewed.
#[test]
fn a_review_item_of_a_review_phase_a_termination_stopped_waits_for_review_again() -> Result<()> {
    let h = Harness::new("review-requeue-terminated-waves")?;
    review_assignment(&h, &["decisions/x.md", "decisions/y.md"])?;
    h.put(
        "answers",
        &json!([{}, {"text":review_verdict("changed","settled")}]),
    )?;
    let out = run_terminated_after_r1v1(
        &h,
        "REVIEW_RECORDS_PER_SESSION=1; CTX_REVIEW_WORKERS=1; run_thread_round 1",
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(!out.status.success(), "the round passed: {stderr}");
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r1v2"), "{calls}");
    assert_eq!(
        reviews(&h)?,
        json!([
            {"record":"decisions/y.md","worker":"trial-test.r1w1","threads":["A"],"attempts":0},
            review_of_x("trial-test.r1w1", &["A"], 0)
        ]),
        "{stderr}"
    );
    assert!(stderr.contains(&requeue_line(1, 0)), "{stderr}");
    Ok(())
}
