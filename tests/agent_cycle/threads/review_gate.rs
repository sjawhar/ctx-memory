//! What a review's `changed` verdict sends to the cite gate, and what it writes.

use anyhow::{ensure, Result};
use serde_json::json;

use super::review::{review_assignment, review_verdict};
use crate::thread_fixtures::{field, Harness};

#[test]
fn the_cite_gate_runs_for_review_items_when_no_cross_session_ran() -> Result<()> {
    let h = Harness::new("review-gate-no-cross")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put(
        "answers",
        &json!([{},{"text":review_verdict("changed","settled")}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(calls.contains("start trial-test.r1g"), "{calls}");
    assert!(!calls.contains("start trial-test.r1x"), "{calls}");
    Ok(())
}

fn changed_verdict_gate(written: bool, cited: bool, gate: bool) -> Result<()> {
    let h = Harness::new("review-gate-evidence")?;
    review_assignment(&h, &["decisions/x.md"])?;
    let citations = if cited {
        json!(["echo:C0EXAMPLE01/1"])
    } else {
        json!([])
    };
    h.put("record-cites", &json!({"data":{"cites":citations}}))?;
    let writes = if written {
        json!(["decisions/x.md"])
    } else {
        json!([])
    };
    h.put(
        "answers",
        &json!([{},{"text":review_verdict("changed","settled"),"written":writes}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "written={written}, cited={cited}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert_eq!(
        calls.contains("start trial-test.r1g"),
        gate,
        "written={written}, cited={cited}: {calls}"
    );
    Ok(())
}

#[test]
fn a_changed_verdict_without_its_put_goes_to_the_cite_gate() -> Result<()> {
    changed_verdict_gate(false, true, true)
}

#[test]
fn a_changed_verdict_whose_evidence_is_not_cited_goes_to_the_cite_gate() -> Result<()> {
    changed_verdict_gate(true, false, true)
}

#[test]
fn a_changed_verdict_with_its_put_and_citation_starts_no_gate() -> Result<()> {
    changed_verdict_gate(true, true, false)
}

#[test]
fn a_confirmed_verdict_writes_nothing_and_starts_no_gate() -> Result<()> {
    let h = Harness::new("review-confirmed")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put(
        "answers",
        &json!([{},{"text":review_verdict("confirmed","current")}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1v1"), "{calls}");
    assert!(!calls.contains("start trial-test.r1g"), "{calls}");
    assert!(!calls.contains("record put"), "{calls}");
    assert_eq!(
        field(&h.get("data/agent-sessions/thread-state.json")?, "/reviews")?,
        &json!([])
    );
    Ok(())
}

#[test]
fn a_review_put_outside_the_list_is_logged() -> Result<()> {
    let h = Harness::new("review-outside-put")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put("answers", &json!([{},{"text":review_verdict("confirmed","current"),"written":["decisions/other.md"]}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("review trial-test.r1v1 wrote decisions/other.md, which it was not given"));
    let round = h.get("data/agent-sessions/trial-test.r1.review-round.json")?;
    assert_eq!(field(&round, "/outside_puts")?, &json!(1));
    Ok(())
}

#[test]
fn a_review_gate_refusal_changes_no_thread_state() -> Result<()> {
    let h = Harness::new("review-gate-refusal")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put("answers", &json!([{},{"text":review_verdict("changed","settled")},{"text":"cross-thread-result {\"applied\":[],\"declined\":[]}\ncross-thread step complete"}]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state = h.get("data/agent-sessions/thread-state.json")?;
    assert!(state.pointer("/handled/A").is_some(), "{state}");
    assert_eq!(field(&state, "/notes")?, &json!([]));
    assert_eq!(field(&state, "/reviews")?, &json!([]));
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate refused decisions/x.md echo:C0EXAMPLE01/1"));
    Ok(())
}

#[test]
fn a_cross_step_that_does_not_finish_logs_the_skipped_review_items() -> Result<()> {
    let h = Harness::new("review-cross-failed")?;
    review_assignment(&h, &["decisions/x.md"])?;
    h.put("answers", &json!([
        {"notes":[{"thread":"A","record":"decisions/other.md","pointer":"echo:C0EXAMPLE01/1","change":"update"}]},
        {"text":review_verdict("changed","settled")},
        {"stop":"error"},{"stop":"error"}
    ]))?;
    let out = h.run("run_thread_round 1")?;
    assert!(!out.status.success());
    let calls = h.calls();
    assert!(calls.contains("start trial-test.r1x"), "{calls}");
    assert!(!calls.contains("start trial-test.r1g"), "{calls}");
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate skipped for 1 review item(s): the cross-thread step did not finish"));
    Ok(())
}
