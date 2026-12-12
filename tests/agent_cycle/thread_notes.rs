use super::thread_fixtures::{answer, refusal_lines, thread, Harness};
use crate::fixtures::runner_lib;
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};

const KEY: &str = "echo:C0EXAMPLE01";
const NEW: &str = "echo:C0EXAMPLE01/0";
const PROOF: &str = "echo:C0EXAMPLE09/proof";
fn note(record: &str, for_pointer: bool) -> Value {
    let mut value = json!({"thread":KEY,"record":record,"pointer":PROOF,"change":"update"});
    if let Some(object) = value.as_object_mut().filter(|_| for_pointer) {
        object.insert("for".to_owned(), json!(NEW));
    }
    value
}
fn worker(disposition: Value, notes: &[Value]) -> Value {
    let dispositions = Value::Array(vec![disposition]);
    let result = json!({"done":[{"thread":KEY,"dispositions":dispositions}],"notes":notes});
    json!({"text":format!("thread-result {result}")})
}
fn cross(applied: Vec<Value>, declined: Vec<Value>, written: &[&str]) -> Value {
    let result = json!({"applied":Value::Array(applied),"declined":Value::Array(declined)});
    json!({"written":written,"text":format!("cross-thread-result {result}\ncross-thread step complete")})
}
fn ack(record: &str, reason: Option<&str>) -> Value {
    let mut value = json!({"thread":KEY,"record":record,"pointer":PROOF,"for":NEW});
    if let (Some(reason), Some(object)) = (reason, value.as_object_mut()) {
        object.insert("reason".to_owned(), json!(reason));
    }
    value
}
fn fixture(label: &str) -> Result<Harness> {
    let h = Harness::new(label)?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[thread(KEY, 1, &["w1"])]),
    )?;
    Ok(h)
}
fn json_output(h: &Harness, body: &str) -> Result<Value> {
    let output = h.run(body)?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(serde_json::from_slice(&output.stdout)?)
}
fn state_count(h: &Harness) -> Result<Option<u64>> {
    Ok(h.get("data/agent-sessions/thread-state.json")?
        .pointer("/failed/echo:C0EXAMPLE01/count")
        .and_then(Value::as_u64))
}
fn delivered(windows: &[&str], version: &str) -> Result<Value> {
    let mut entry = thread(KEY, 1, windows);
    let occurrences = windows
        .iter()
        .map(|window| json!({"pointer":NEW,"window":window,"version":version}))
        .collect();
    entry
        .as_object_mut()
        .context("thread entry")?
        .insert("delivered".to_owned(), Value::Array(occurrences));
    Ok(entry)
}
fn proved(record: &str, pointer: &str) -> Value {
    json!({"thread":KEY,"record":record,"pointer":pointer,"for":NEW,"change":"update"})
}
fn saved_notes(h: &Harness) -> Result<Vec<Value>> {
    h.get("data/agent-sessions/thread-state.json")?
        .get("notes")
        .and_then(Value::as_array)
        .cloned()
        .context("saved notes")
}
fn acks(notes: &[Value]) -> Vec<(Option<&str>, bool)> {
    notes
        .iter()
        .map(|n| {
            (
                n.get("record").and_then(Value::as_str),
                n.get("ack").is_some(),
            )
        })
        .collect()
}
fn sent_to_cross(h: &Harness, session: &str) -> Result<Vec<String>> {
    Ok(h.get(&format!("data/agent-sessions/{session}.round.json"))?
        .get("notes")
        .and_then(Value::as_array)
        .context("round notes")?
        .iter()
        .filter_map(|n| n.get("record").and_then(Value::as_str).map(str::to_owned))
        .collect())
}
fn ledger(h: &Harness, window: &str) -> Result<Value> {
    json_output(h, &format!("jq -sc . \"$ledger_dir/{window}.jsonl\""))
}

fn review_worker(verdict: &str, reason: &str, evidence: &[&str]) -> Value {
    let review = json!({"thread":KEY,"record":"decisions/x.md","verdict":verdict,"reason":reason,"evidence":evidence});
    let result = json!({"done":[{"thread":KEY,"dispositions":[{"reason":"nothing-new","pointers":[NEW]}]}],"notes":[]});
    json!({"text":format!("record-review {review}\nthread-result {result}")})
}

fn run_review(h: &Harness, worker: Value) -> Result<std::process::Output> {
    let decline =
        json!({"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"reason":"already-recorded"});
    h.put(
        "answers",
        &Value::Array(vec![worker, cross(vec![], vec![decline], &[])]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

#[test]
fn a_worker_unsettled_verdict_on_an_unlisted_record_becomes_a_review_note() -> Result<()> {
    let h = fixture("review-unlisted")?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(
        round.get("notes"),
        Some(&json!([{"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"change":"review"}]))
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 1 unchanged verdict(s) sent for cross-review"));
    Ok(())
}

#[test]
fn a_successful_lookup_for_a_thread_outside_the_session_sends_the_note() -> Result<()> {
    let h = fixture("review-unassigned-evidence-thread")?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    assert!(!String::from_utf8_lossy(&out.stderr).contains("could not determine the thread"));
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(
        round.get("notes"),
        Some(&json!([{"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"change":"review"}]))
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn the_thread_stand_in_resolves_a_parent_and_its_reply() -> Result<()> {
    let h = fixture("review-default-thread-lookup")?;
    h.put(
        "pending",
        &answer(
            &[("w1", None)],
            &[thread(KEY, 1, &["w1"]), thread("A", 1, &["w1"])],
        ),
    )?;
    for (pointer, expected) in [
        (KEY, KEY),
        (NEW, KEY),
        (PROOF, "echo:C0EXAMPLE09"),
        ("A/0", "A"),
        (
            "github:example-org/example-repo#7",
            "github:example-org/example-repo#7",
        ),
        (
            "github:example-org/example-repo#7/comment/42",
            "github:example-org/example-repo#7",
        ),
    ] {
        let out = h.run(&format!("ctx thread --json '{pointer}'"))?;
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let response: Value = serde_json::from_slice(&out.stdout)?;
        assert_eq!(
            response.pointer("/data/threads/0/thread_key"),
            Some(&json!(expected))
        );
    }
    let bare = Harness::new("review-thread-without-pending")?;
    let out = bare.run("ctx thread --json echo:C0EXAMPLE09/proof")?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let response: Value = serde_json::from_slice(&out.stdout)?;
    assert_eq!(
        response.pointer("/data/threads/0/thread_key"),
        Some(&json!("echo:C0EXAMPLE09"))
    );
    Ok(())
}

#[test]
fn a_verdict_on_a_listed_record_sends_no_review_note() -> Result<()> {
    let h = fixture("review-listed")?;
    let mut t = thread(KEY, 1, &["w1"]);
    t.as_object_mut()
        .context("thread object")?
        .insert("records".to_owned(), json!(["decisions/x.md"]));
    h.put("pending", &answer(&[("w1", None)], &[t]))?;
    h.put(
        "thread-answer",
        &json!({"data":{"threads":[{"input":NEW,"thread_key":KEY}]}}),
    )?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[NEW]))?;
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
    assert!(!h
        .root
        .join("data/agent-sessions/trial-test.r1x.round.json")
        .exists());
    Ok(())
}

#[test]
fn a_noted_or_current_verdict_sends_no_review_note() -> Result<()> {
    for (verdict, reason) in [("noted", "other-thread"), ("unchanged", "current")] {
        let h = fixture("review-other-verdict")?;
        let out = run_review(&h, review_worker(verdict, reason, &[PROOF]))?;
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
        assert!(!h
            .root
            .join("data/agent-sessions/trial-test.r1x.round.json")
            .exists());
    }
    Ok(())
}

#[test]
fn a_line_without_evidence_sends_no_review_note() -> Result<()> {
    let h = fixture("review-no-evidence")?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[]))?;
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
    assert!(!h
        .root
        .join("data/agent-sessions/trial-test.r1x.round.json")
        .exists());
    Ok(())
}

#[test]
fn a_malformed_evidence_field_does_not_hide_a_later_valid_review() -> Result<()> {
    let h = fixture("review-malformed-evidence")?;
    let mut worker = review_worker("unchanged", "unsettled", &[PROOF]);
    let malformed = json!({"thread":KEY,"record":"decisions/y.md","verdict":"unchanged","reason":"unsettled","evidence":"bad"});
    let text = worker
        .get("text")
        .and_then(Value::as_str)
        .context("worker text")?
        .to_owned();
    worker.as_object_mut().context("worker object")?.insert(
        "text".to_owned(),
        json!(format!("record-review {malformed}\n{text}")),
    );
    run_review(&h, worker)?;
    assert_eq!(
        h.get("data/agent-sessions/trial-test.r1x.round.json")?
            .get("notes"),
        Some(&json!([{"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"change":"review"}]))
    );
    Ok(())
}

#[test]
fn a_review_note_acknowledged_unchanged_writes_nothing() -> Result<()> {
    for reason in ["already-recorded", "unsupported"] {
        let h = fixture("review-declined")?;
        let decline =
            json!({"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"reason":reason});
        h.put(
            "answers",
            &json!([
                review_worker("unchanged", "unsettled", &[PROOF]),
                cross(vec![], vec![decline], &[])
            ]),
        )?;
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(saved_notes(&h)?, Vec::<Value>::new());
        let capture = std::fs::read_to_string(
            h.root
                .join("data/agent-sessions/trial-test.r1x.events.json"),
        )?;
        assert!(capture.contains(reason));
        assert!(!capture.contains("ctx_record_put"));
        assert!(h.calls().contains("marker advance w1"));
        assert_eq!(
            h.get("data/agent-sessions/trial-test.r1x.round.json")?
                .pointer("/written/trial-test.r1w1"),
            Some(&json!([]))
        );
    }
    Ok(())
}

#[test]
fn a_second_run_with_current_verdicts_sends_no_review_note() -> Result<()> {
    let h = fixture("review-second-run")?;
    run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    let out = run_review(&h, review_worker("unchanged", "current", &[PROOF]))?;
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
    Ok(())
}

#[test]
fn an_unsettled_line_whose_pointer_the_record_already_cites_sends_no_note() -> Result<()> {
    for added_by_worker in [false, true] {
        let h = fixture("review-cited")?;
        if added_by_worker {
            std::fs::write(h.root.join("after-session"), format!("#!/bin/sh\nprintf '%s\\n' '{{\"data\":{{\"cites\":[\"{PROOF}\"]}}}}' > \"$TEST_ROOT/record-cites\"\n"))?;
        } else {
            h.put("record-cites", &json!({"data":{"cites":[PROOF]}}))?;
        }
        let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
        assert!(String::from_utf8_lossy(&out.stderr)
            .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
        assert!(!h
            .root
            .join("data/agent-sessions/trial-test.r1x.round.json")
            .exists());
    }
    Ok(())
}

#[test]
fn every_note_holds_its_window_even_when_the_worker_already_recorded_its_own_item() -> Result<()> {
    let h = fixture("notes-own-record-hold")?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"record":"decisions/own.md","pointers":[NEW]}),
                &[note("decisions/x.md", true), note("decisions/y.md", true)]
            ),
            cross(
                vec![ack("decisions/x.md", None)],
                vec![],
                &["decisions/x.md"]
            )
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(state_count(&h)?, Some(1));
    Ok(())
}

#[test]
fn a_handed_on_pointer_waits_for_every_note_and_keeps_partial_acks_across_runs() -> Result<()> {
    let h = fixture("notes-persist-and-aggregate")?;
    let result = worker(
        json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
        &[note("decisions/x.md", true), note("decisions/y.md", true)],
    );
    h.put(
        "answers",
        &json!([
            result,
            cross(
                vec![ack("decisions/x.md", None)],
                vec![],
                &["decisions/x.md"]
            ),
            {},
            cross(
                vec![],
                vec![ack("decisions/y.md", Some("unsupported"))],
                &[]
            )
        ]),
    )?;
    let first = h.run("run_thread_round 1")?;
    ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    let gap = json_output(
        &h,
        r#"printf %s "$(undisposed w1 '["echo:C0EXAMPLE01/0"]')""#,
    )?;
    assert_eq!(gap, json!(1));
    let saved = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(
        saved.get("notes").and_then(Value::as_array).map(Vec::len),
        Some(2)
    );
    let second = h.run("run_thread_round 2")?;
    ensure!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(h.calls().contains("marker advance w1"));
    assert_eq!(state_count(&h)?, None);
    let ledger = json_output(&h, "jq -sc . \"$ledger_dir/w1.jsonl\"")?;
    assert_eq!(ledger.as_array().map(Vec::len), Some(1));
    assert_eq!(ledger.pointer("/0/pointer"), Some(&json!(NEW)));
    assert_eq!(ledger.pointer("/0/record"), Some(&json!("decisions/x.md")));
    Ok(())
}

/// Notes belong to the delivered version of their `for` pointer. When the message at a
/// handed-on pointer is edited and the new version's worker emits the same notes again, the
/// cross-thread step must get every one of them again, whether a note's proving pointer is the
/// edited message itself or another message, or the marker passes the new version's windows on
/// the old version's acknowledgement.
#[test]
fn a_note_emitted_again_after_a_same_pointer_edit_reaches_the_cross_step_again() -> Result<()> {
    for proof in [NEW, PROOF] {
        let h = Harness::new("notes-same-pointer-edit")?;
        let handed = worker(
            json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
            &[
                proved("decisions/x.md", proof),
                proved("decisions/y.md", proof),
            ],
        );
        h.put(
            "pending",
            &answer(&[("w1", None)], &[delivered(&["w1"], "v1")?]),
        )?;
        h.put("answers", &json!([handed, {"written":["decisions/x.md"]}]))?;
        let first = h.run("run_thread_round 1")?;
        ensure!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        assert!(!h.calls().contains("marker advance"));
        let notes = saved_notes(&h)?;
        assert_eq!(
            acks(&notes),
            [
                (Some("decisions/x.md"), true),
                (Some("decisions/y.md"), false)
            ],
            "{proof}"
        );
        for n in &notes {
            assert_eq!(
                n.get("delivered"),
                Some(&json!([{"pointer":NEW,"window":"w1","version":"v1"}])),
                "{proof}: {n}"
            );
        }

        h.put(
            "pending",
            &answer(
                &[("w1", None), ("w2", None)],
                &[delivered(&["w1", "w2"], "v2")?],
            ),
        )?;
        h.put("starts", &json!(0))?;
        h.put(
            "answers",
            &json!([handed, {"written":["decisions/x.md","decisions/y.md"]}]),
        )?;
        let second = h.run("run_thread_round 2")?;
        ensure!(
            second.status.success(),
            "{}",
            String::from_utf8_lossy(&second.stderr)
        );
        let sent = sent_to_cross(&h, "trial-test.r2x")?;
        assert!(
            sent.iter().any(|r| r == "decisions/x.md"),
            "{proof}: the new version's note for decisions/x.md never reached the cross step: {sent:?}; {}",
            h.calls()
        );
        assert_eq!(sent, ["decisions/x.md", "decisions/y.md"], "{proof}");
        assert!(
            h.calls().contains("marker advance w2"),
            "{proof}: {}",
            h.calls()
        );
    }
    Ok(())
}

/// When a later version of a handed-on pointer no longer gives a note the old version gave,
/// that note is dropped, named on stderr, and never acknowledged into the ledger: the marker
/// waits for the new version's own note, and the ledger line comes from that note's
/// acknowledgement.
#[test]
fn a_note_the_new_version_does_not_emit_again_is_dropped_and_never_reaches_the_ledger() -> Result<()>
{
    for y_acknowledged in [true, false] {
        let h = Harness::new("notes-new-version-drops")?;
        h.put(
            "pending",
            &answer(&[("w1", None)], &[delivered(&["w1"], "v1")?]),
        )?;
        h.put(
            "answers",
            &json!([
                worker(
                    json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                    &[note("decisions/x.md", true), note("decisions/y.md", true)]
                ),
                cross(
                    vec![ack("decisions/x.md", None)],
                    vec![],
                    &["decisions/x.md"]
                )
            ]),
        )?;
        let first = h.run("run_thread_round 1")?;
        ensure!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        ensure!(
            acks(&saved_notes(&h)?)
                == [
                    (Some("decisions/x.md"), true),
                    (Some("decisions/y.md"), false)
                ]
        );

        h.put(
            "pending",
            &answer(
                &[("w1", None), ("w2", None)],
                &[delivered(&["w1", "w2"], "v2")?],
            ),
        )?;
        h.put("starts", &json!(0))?;
        let y_cross = if y_acknowledged {
            cross(
                vec![ack("decisions/y.md", None)],
                vec![],
                &["decisions/y.md"],
            )
        } else {
            cross(vec![], vec![], &[])
        };
        h.put(
            "answers",
            &json!([
                worker(
                    json!({"handed_on":"decisions/y.md","pointers":[NEW]}),
                    &[note("decisions/y.md", true)]
                ),
                y_cross
            ]),
        )?;
        let second = h.run("run_thread_round 2")?;
        let stderr = String::from_utf8_lossy(&second.stderr);
        ensure!(second.status.success(), "{stderr}");
        let notes = saved_notes(&h)?;
        let calls = h.calls();
        if y_acknowledged {
            assert!(calls.contains("marker advance w2"), "{calls}");
            for window in ["w1", "w2"] {
                let lines = ledger(&h, window)?;
                assert_eq!(lines.as_array().map(Vec::len), Some(1), "{window}: {lines}");
                assert_eq!(lines.pointer("/0/pointer"), Some(&json!(NEW)));
                assert_eq!(
                    lines.pointer("/0/record"),
                    Some(&json!("decisions/y.md")),
                    "{window}: {lines}"
                );
            }
            assert!(notes.is_empty(), "{notes:?}");
        } else {
            assert!(!calls.contains("marker advance"), "{calls}");
            assert!(!h.root.join("data/dispositions/w1.jsonl").exists());
            assert!(!h.root.join("data/dispositions/w2.jsonl").exists());
            assert_eq!(acks(&notes), [(Some("decisions/y.md"), false)], "{notes:?}");
        }
        assert!(
            stderr.contains(&format!(
                "run-cycle: thread {KEY}: dropped the note for decisions/x.md (pointer {PROOF}, for {NEW}), emitted for an earlier version of {NEW}"
            )),
            "{y_acknowledged}: {stderr}"
        );
    }
    Ok(())
}

/// Notes are keyed by the version of their `for` pointer, so a worker that runs again for the
/// same version and emits an acknowledged note again keeps that acknowledgement: only the
/// unacknowledged note goes to the cross-thread step.
#[test]
fn a_note_emitted_again_for_the_same_version_keeps_its_acknowledgement() -> Result<()> {
    let h = Harness::new("notes-same-version-again")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[delivered(&["w1"], "v1")?]),
    )?;
    let handed = worker(
        json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
        &[note("decisions/x.md", true), note("decisions/y.md", true)],
    );
    h.put(
        "answers",
        &json!([
            handed,
            {"written":["decisions/x.md"]},
            handed,
            {"written":["decisions/y.md"]}
        ]),
    )?;
    for round in 1..=2 {
        let out = h.run(&format!("run_thread_round {round}"))?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert_eq!(sent_to_cross(&h, "trial-test.r2x")?, ["decisions/y.md"]);
    assert!(h.calls().contains("marker advance w1"), "{}", h.calls());
    let lines = ledger(&h, "w1")?;
    assert_eq!(lines.as_array().map(Vec::len), Some(1), "{lines}");
    assert_eq!(lines.pointer("/0/record"), Some(&json!("decisions/x.md")));
    Ok(())
}

#[test]
fn every_declined_handoff_uses_the_aggregate_decline_reason() -> Result<()> {
    let h = fixture("notes-all-declined")?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                &[note("decisions/x.md", true), note("decisions/y.md", true)]
            ),
            cross(
                vec![],
                vec![
                    ack("decisions/x.md", Some("unsupported")),
                    ack("decisions/y.md", Some("conflict"))
                ],
                &[]
            )
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.calls().contains("marker advance w1"));
    let ledger = json_output(&h, "jq -sc . \"$ledger_dir/w1.jsonl\"")?;
    assert_eq!(ledger.as_array().map(Vec::len), Some(1));
    assert_eq!(ledger.pointer("/0/disposition"), Some(&json!("none")));
    assert_eq!(
        ledger.pointer("/0/reason"),
        Some(&json!("handoff-declined:conflict,unsupported"))
    );
    Ok(())
}

#[test]
fn an_own_record_disposition_takes_precedence_over_acknowledged_notes() -> Result<()> {
    let h = fixture("notes-own-record-precedence")?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"record":"decisions/own.md","pointers":[NEW]}),
                &[note("decisions/x.md", true)]
            ),
            cross(
                vec![ack("decisions/x.md", None)],
                vec![],
                &["decisions/x.md"]
            )
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.calls().contains("marker advance w1"));
    let ledger = json_output(&h, "jq -sc . \"$ledger_dir/w1.jsonl\"")?;
    assert_eq!(ledger.as_array().map(Vec::len), Some(1));
    assert_eq!(
        ledger.pointer("/0/record"),
        Some(&json!("decisions/own.md"))
    );
    Ok(())
}

#[test]
fn an_origin_note_without_for_has_no_ledger_line_but_holds_its_windows() -> Result<()> {
    let h = fixture("notes-no-for-hold")?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"record":"decisions/own.md","pointers":[NEW]}),
                &[note("decisions/x.md", false)]
            ),
            cross(vec![], vec![], &[])
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(state_count(&h)?, Some(1));
    Ok(())
}

#[test]
fn a_note_with_an_origin_outside_the_assignment_is_refused() -> Result<()> {
    let h = fixture("notes-bad-origin")?;
    h.put("assignment", &json!({"threads":[thread(KEY,1,&["w1"])]}))?;
    let result = json!({"done":[],"notes":[{"thread":"echo:other","record":"decisions/x.md","pointer":PROOF,"change":"update"}]});
    h.put("capture.events.json",&json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":format!("thread-result {result}")}]}}))?;
    let got = json_output(
        &h,
        "thread_result \"$TEST_ROOT/capture\" \"$TEST_ROOT/assignment\" 0",
    )?;
    assert_eq!(got.get("notes"), Some(&json!([])));
    Ok(())
}

#[test]
fn a_note_cannot_complete_a_pointer_outside_its_origin_thread() -> Result<()> {
    let h = fixture("notes-bad-for")?;
    h.put("assignment", &json!({"threads":[thread(KEY,1,&["w1"])]}))?;
    let result = json!({"done":[],"notes":[{"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"for":"echo:other/0","change":"update"}]});
    h.put("capture.events.json",&json!({"type":"message_end","message":{"role":"assistant","stopReason":"stop","content":[{"type":"text","text":format!("thread-result {result}")}]}}))?;
    let got = json_output(
        &h,
        "thread_result \"$TEST_ROOT/capture\" \"$TEST_ROOT/assignment\" 0",
    )?;
    assert_eq!(got.get("notes"), Some(&json!([])));
    Ok(())
}

#[test]
fn an_unacknowledged_note_holds_the_next_run_even_when_no_worker_repeats_it() -> Result<()> {
    let h = fixture("notes-next-run-hold")?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"record":"decisions/own.md","pointers":[NEW]}),
                &[note("decisions/x.md", false)]
            ),
            cross(vec![], vec![], &[])
        ]),
    )?;
    let first = h.run("run_thread_round 1")?;
    ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let second = h.run("run_thread_round 2")?;
    ensure!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(state_count(&h)?, Some(2));
    let notes = h.get("data/agent-sessions/thread-state.json")?;
    assert_eq!(notes.pointer("/notes/0/windows"), Some(&json!(["w1"])));
    Ok(())
}

#[test]
fn cross_declines_accept_exactly_the_five_supported_reasons() -> Result<()> {
    for reason in [
        "nothing-new",
        "not-a-record",
        "already-recorded",
        "unsupported",
        "conflict",
        "maybe",
    ] {
        let h = fixture("notes-decline-vocabulary")?;
        h.put(
            "answers",
            &json!([
                worker(
                    json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                    &[note("decisions/x.md", true)]
                ),
                cross(vec![], vec![ack("decisions/x.md", Some(reason))], &[])
            ]),
        )?;
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            h.calls().contains("marker advance w1"),
            reason != "maybe",
            "{reason}"
        );
        assert_eq!(
            state_count(&h)?,
            (reason == "maybe").then_some(1),
            "{reason}"
        );
    }
    Ok(())
}

/// The decline reasons are defined once, in `runner/lib/contract.jq`: a reason added there and
/// nowhere else is accepted by the cross-thread acknowledgement and written and counted complete
/// in the disposition ledger, so the marker passes the window. The contract as shipped refuses it.
#[test]
fn a_decline_reason_added_only_to_the_contract_is_accepted_by_the_acknowledgement_and_the_ledger(
) -> Result<()> {
    let contract = std::fs::read_to_string(runner_lib().join("contract.jq"))?;
    let listed = "\"unsupported\", \"conflict\"]";
    ensure!(
        contract.contains(listed),
        "contract.jq no longer lists the decline reasons as this test expects: {contract}"
    );
    for added in [false, true] {
        let h = fixture("notes-decline-contract")?;
        let lib = h.root.join("lib");
        std::fs::create_dir(&lib)?;
        for entry in std::fs::read_dir(runner_lib())? {
            let entry = entry?;
            std::fs::copy(entry.path(), lib.join(entry.file_name()))?;
        }
        if added {
            std::fs::write(
                lib.join("contract.jq"),
                contract.replace(listed, "\"unsupported\", \"conflict\", \"superseded\"]"),
            )?;
        }
        h.put(
            "answers",
            &json!([
                worker(
                    json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                    &[note("decisions/x.md", true)]
                ),
                cross(vec![], vec![ack("decisions/x.md", Some("superseded"))], &[])
            ]),
        )?;
        let out = h.run("runner_lib=\"$TEST_ROOT/lib\"; run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(h.calls().contains("marker advance w1"), added, "{added}");
        assert_eq!(state_count(&h)?, (!added).then_some(1), "{added}");
        if added {
            assert_eq!(
                ledger(&h, "w1")?.pointer("/0/reason"),
                Some(&json!("handoff-declined:superseded"))
            );
        }
    }
    Ok(())
}

#[test]
fn retrying_a_thread_with_an_unacknowledged_note_keeps_one_ledger_line_per_pointer() -> Result<()> {
    let h = fixture("notes-retry-ledger-once")?;
    let result = worker(
        json!({"record":"decisions/own.md","pointers":[NEW]}),
        &[note("decisions/x.md", false)],
    );
    let applied = json!({"thread":KEY,"record":"decisions/x.md","pointer":PROOF});
    h.put(
        "answers",
        &json!([
            result,
            cross(vec![], vec![], &[]),
            result,
            cross(vec![applied], vec![], &["decisions/x.md"])
        ]),
    )?;
    let out = h.run("run_thread_round 1; run_thread_round 2")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let ledger = json_output(&h, "jq -sc . \"$ledger_dir/w1.jsonl\"")?;
    assert_eq!(ledger.as_array().map(Vec::len), Some(1), "{ledger}");
    assert_eq!(
        ledger.pointer("/0/record"),
        Some(&json!("decisions/own.md"))
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_malformed_note_cannot_be_discarded_while_its_origin_window_passes() -> Result<()> {
    for notes in [
        json!([{"thread":KEY,"record":"/bad/target","pointer":PROOF,"change":"update"}]),
        json!([{"thread":KEY,"record":"decisions/x.md","pointer":"not a pointer","change":"update"}]),
        json!([{"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"for":"echo:other/0","change":"update"}]),
        json!({"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"change":"update"}),
    ] {
        let h = fixture("notes-malformed-hold")?;
        let result = json!({
            "done":[{"thread":KEY,"dispositions":[{"record":"decisions/own.md","pointers":[NEW]}]}],
            "notes":notes
        });
        h.put(
            "answers",
            &json!([{"text":format!("thread-result {result}")}]),
        )?;
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!h.calls().contains("marker advance"), "{notes}");
        assert_eq!(state_count(&h)?, Some(1), "{notes}");
    }
    Ok(())
}

#[test]
fn a_round_handles_worker_notes_larger_than_one_process_argument() -> Result<()> {
    let h = fixture("notes-large-result")?;
    let notes: Vec<_> = (0..400)
        .map(|n| {
            json!({
                "thread":KEY,"record":"decisions/x.md",
                "pointer":format!("echo:proof/{}/{n}", "x".repeat(500)),"change":"update"
            })
        })
        .collect();
    let applied: Vec<_> = notes
        .iter()
        .map(|note| json!({"thread":KEY,"record":"decisions/x.md","pointer":note.get("pointer")}))
        .collect();
    let result = worker(
        json!({"record":"decisions/own.md","pointers":[NEW]}),
        &notes,
    );
    ensure!(result.to_string().len() > 131_072);
    h.put(
        "answers",
        &json!([result, cross(applied, vec![], &["decisions/x.md"])]),
    )?;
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
        h.get("data/agent-sessions/thread-state.json")?.get("notes"),
        Some(&json!([]))
    );
    Ok(())
}

#[test]
fn failed_cross_sessions_count_against_origins_and_termination_does_not() -> Result<()> {
    for failure in [
        json!({"text":"required write exhausted"}),
        json!({"stop":"error"}),
        json!({"terminated":true,"exit":143}),
    ] {
        let h = fixture("notes-cross-failure-count")?;
        let w = worker(
            json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
            &[note("decisions/x.md", true)],
        );
        h.put("answers", &json!([w, failure, failure]))?;
        let first = h.run("run_thread_round 1 || :")?;
        ensure!(first.status.success());
        h.put("starts", &json!(0))?;
        let out = h.run("run_thread_round 2 || :")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let state = h.get("data/agent-sessions/thread-state.json")?;
        if failure.get("terminated").is_some() {
            assert_eq!(state_count(&h)?, None, "{state}");
        } else {
            assert_eq!(state_count(&h)?, Some(2), "{state}");
            assert_eq!(
                state.pointer("/failed/echo:C0EXAMPLE01/window"),
                Some(&json!("w1"))
            );
            assert!(state
                .pointer("/failed/echo:C0EXAMPLE01/sessions")
                .and_then(Value::as_array)
                .is_some_and(|v| v.len() == 2));
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("run-cycle: thread blocked:"),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        assert!(!h.calls().contains("marker advance"));
    }
    Ok(())
}

/// A successful worker does not erase the count a failed cross-thread step set for its thread's
/// unacknowledged notes. Only a round the runner's own termination stops skips the recount at the
/// round's end, so a terminated cross-thread step after a successful worker leaves the count the
/// worker kept.
#[test]
fn a_successful_worker_keeps_a_cross_failure_count_through_a_terminated_cross_step() -> Result<()> {
    let h = fixture("notes-cross-count-kept")?;
    let w = worker(
        json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
        &[note("decisions/x.md", true)],
    );
    h.put("answers", &json!([w, {"text":"required write exhausted"}]))?;
    let first = h.run("run_thread_round 1 || :")?;
    ensure!(first.status.success());
    ensure!(state_count(&h)? == Some(1), "{:?}", state_count(&h)?);
    h.put("starts", &json!(0))?;
    h.put("answers", &json!([w, {"terminated":true,"exit":143}]))?;
    let second = h.run("run_thread_round 2 || :")?;
    ensure!(second.status.success());
    assert_eq!(
        state_count(&h)?,
        Some(1),
        "{}",
        h.get("data/agent-sessions/thread-state.json")?
    );
    Ok(())
}

#[test]
fn a_failed_record_tool_result_does_not_acknowledge_a_note_but_success_does() -> Result<()> {
    for failed in [true, false] {
        let h = fixture("notes-failed-tool-end")?;
        let mut x = cross(
            vec![ack("decisions/x.md", None)],
            vec![],
            &["decisions/x.md"],
        );
        x.as_object_mut()
            .context("cross answer")?
            .insert("write_error".into(), json!(failed));
        h.put(
            "answers",
            &json!([
                worker(
                    json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                    &[note("decisions/x.md", true)]
                ),
                x
            ]),
        )?;
        let out = h.run("run_thread_round 1")?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(h.calls().contains("marker advance w1"), !failed);
        assert_eq!(h.root.join("data/dispositions/w1.jsonl").exists(), !failed);
        assert_eq!(state_count(&h)?, failed.then_some(1));
    }
    Ok(())
}

/// `undisposed` opens `<window>.jsonl` only for a window id of the contract's shape
/// (`window_id`), so a window named `../outside` cannot be covered by a file beside the ledger
/// directory that holds a complete line for it. Control: a window id of the shape, whose file
/// holds such a line, is covered.
#[test]
fn a_window_id_of_another_shape_reads_no_ledger_file() -> Result<()> {
    let h = Harness::new("window-id-ledger")?;
    for (window, path) in [
        ("../outside", "data/outside.jsonl"),
        ("w1", "data/dispositions/w1.jsonl"),
    ] {
        let line = json!({"pointer":"p","window":window,"at":"2026-12-01T00:00:00Z",
            "disposition":"none","reason":"nothing-new","mode":"windows","session":"s"});
        std::fs::write(h.root.join(path), format!("{line}\n"))?;
    }
    let outside = h.json(r#"printf %s "$(undisposed ../outside '["p"]')""#)?;
    let inside = h.json(r#"printf %s "$(undisposed w1 '["p"]')""#)?;
    ensure!(
        outside == json!(1) && inside == json!(0),
        "a window id of another shape read a ledger file, or one of the shape did not: \
         outside {outside}, inside {inside}"
    );
    Ok(())
}

/// `window_result` keeps a window only when its id has the contract's shape, so
/// `write_dispositions` never appends to `<ledger>/../outside.jsonl`. Control: the same result
/// for a window of the shape is kept.
#[test]
fn window_result_keeps_only_window_ids_of_the_shape() -> Result<()> {
    let h = Harness::new("window-id-result")?;
    let window_result = crate::fixtures::script_function("window_result")?;
    for (window, kept) in [("../outside", false), ("w1", true)] {
        let pending =
            json!({"data":{"windows":[{"window":window,"listed_pointers":["p"]}],"threads":[]}});
        let result = json!({"windows":[{"window":window,"dispositions":[{"reason":"nothing-new","pointers":["p"]}]}]});
        let event = json!({"type":"message_end","message":{"role":"assistant","content":[{"type":"text","text":format!("done\n\nwindow-result {result}")}]}});
        std::fs::write(h.root.join("s.events.json"), format!("{event}\n"))?;
        h.put("window-pending", &pending)?;
        let out = h.json(&format!(
            "{window_result}\nwindow_result \"$TEST_ROOT/s\" \"$(cat \"$TEST_ROOT/window-pending\")\""
        ))?;
        let has = out
            .pointer("/windows/0/window")
            .is_some_and(|w| w == &json!(window));
        ensure!(
            has == kept,
            "window {window}: kept {has}, not {kept}: {out}"
        );
    }
    Ok(())
}

#[test]
fn a_transient_record_show_failure_sends_and_logs_the_review() -> Result<()> {
    let h = fixture("review-transient")?;
    std::fs::write(h.root.join("after-session"), "#!/bin/sh\ncase \"$1\" in *r1w1) printf '%s\\n' '[\"decisions/x.md\"]' > \"$TEST_ROOT/transient-records\" ;; *r1x) rm -f \"$TEST_ROOT/transient-records\" ;; esac\n")?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("could not read citations for decisions/x.md; sending review note"),
        "{stderr}"
    );
    assert!(
        stderr.contains("round 1: 1 unchanged verdict(s) sent for cross-review"),
        "{stderr}"
    );
    assert_eq!(
        sent_to_cross(&h, "trial-test.r1x")?,
        vec!["decisions/x.md".to_owned()]
    );
    assert_eq!(saved_notes(&h)?, Vec::<Value>::new());
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_missing_record_sends_no_review_and_lets_the_window_pass() -> Result<()> {
    let h = fixture("review-record-not-found")?;
    h.put("missing-records", &json!(["decisions/x.md"]))?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("run-cycle: round 1: decisions/x.md names no record; no review note"),
        "{stderr}"
    );
    assert!(
        stderr.contains("round 1: 0 unchanged verdict(s) sent for cross-review"),
        "{stderr}"
    );
    assert!(!h
        .root
        .join("data/agent-sessions/trial-test.r1x.round.json")
        .exists());
    assert_eq!(saved_notes(&h)?, Vec::<Value>::new());
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_review_note_survives_a_new_delivery() -> Result<()> {
    let h = fixture("review-new-delivery")?;
    h.put(
        "pending",
        &answer(&[("w1", None)], &[delivered(&["w1"], "v1")?]),
    )?;
    h.put(
        "answers",
        &Value::Array(vec![
            review_worker("unchanged", "unsettled", &[PROOF]),
            cross(vec![], vec![], &[]),
        ]),
    )?;
    let first = h.run("run_thread_round 1")?;
    ensure!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(saved_notes(&h)?.len(), 1);
    h.put(
        "pending",
        &answer(&[("w1", None)], &[delivered(&["w1"], "v2")?]),
    )?;
    let out = h.run("load_thread_state; read_thread_pending; drop_stale_notes \"$pending\"; printf '%s' \"$thread_state\"")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let state: Value = serde_json::from_slice(&out.stdout)?;
    assert!(!String::from_utf8_lossy(&out.stderr).contains("dropped the note"));
    assert_eq!(state.pointer("/notes/0/change"), Some(&json!("review")));
    Ok(())
}

#[test]
fn a_session_holding_the_records_own_thread_and_the_evidence_thread_sends_the_note() -> Result<()> {
    let h = fixture("review-two-thread-session")?;
    let other = "echo:C0EXAMPLE09";
    let mut own = thread(KEY, 1, &["w1"]);
    own.as_object_mut()
        .context("thread object")?
        .insert("records".to_owned(), json!(["decisions/x.md"]));
    h.put(
        "pending",
        &answer(&[("w1", None)], &[own, thread(other, 1, &["w1"])]),
    )?;
    h.put(
        "thread-answer",
        &json!({"data":{"threads":[{"input":PROOF,"thread_key":other}]}}),
    )?;
    let review = json!({"thread":other,"record":"decisions/x.md","verdict":"unchanged","reason":"unsettled","evidence":[PROOF]});
    let result = json!({"done":[{"thread":KEY,"dispositions":[{"reason":"nothing-new","pointers":[NEW]}]},{"thread":other,"dispositions":[{"reason":"nothing-new","pointers":["echo:C0EXAMPLE09/0"]}]}],"notes":[]});
    let decline = json!({"thread":other,"record":"decisions/x.md","pointer":PROOF,"reason":"already-recorded"});
    h.put("answers", &json!([{"text":format!("record-review {review}\nthread-result {result}")},cross(vec![],vec![decline],&[])]))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 1 unchanged verdict(s) sent for cross-review"));
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(
        round.get("notes"),
        Some(
            &json!([{"thread":other,"record":"decisions/x.md","pointer":PROOF,"change":"review"}])
        )
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn an_own_thread_reply_as_evidence_sends_no_note() -> Result<()> {
    let h = fixture("review-evidence-own-thread")?;
    let other = "echo:C0EXAMPLE09";
    let reply = "echo:C0EXAMPLE01/reply";
    let mut own = thread(KEY, 1, &["w1"]);
    own.as_object_mut()
        .context("thread object")?
        .insert("records".to_owned(), json!(["decisions/x.md"]));
    h.put(
        "pending",
        &answer(&[("w1", None)], &[own, thread(other, 1, &["w1"])]),
    )?;
    h.put(
        "thread-answer",
        &json!({"data":{"threads":[{"input":reply,"thread_key":KEY}]}}),
    )?;
    let review = json!({"thread":other,"record":"decisions/x.md","verdict":"unchanged","reason":"unsettled","evidence":[reply]});
    let result = json!({"done":[{"thread":KEY,"dispositions":[{"reason":"nothing-new","pointers":[NEW]}]},{"thread":other,"dispositions":[{"reason":"nothing-new","pointers":["echo:C0EXAMPLE09/0"]}]}],"notes":[]});
    h.put(
        "answers",
        &json!([{"text":format!("record-review {review}\nthread-result {result}")}]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("round 1: 0 unchanged verdict(s) sent for cross-review"));
    assert!(!h
        .root
        .join("data/agent-sessions/trial-test.r1x.round.json")
        .exists());
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_failed_evidence_thread_lookup_sends_and_logs_the_note() -> Result<()> {
    let h = fixture("review-thread-lookup-fails")?;
    h.put("thread-lookup-fails", &json!(true))?;
    let out = run_review(&h, review_worker("unchanged", "unsettled", &[PROOF]))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "could not determine the thread of echo:C0EXAMPLE09/proof; sending review note"
        ),
        "{stderr}"
    );
    assert_eq!(
        sent_to_cross(&h, "trial-test.r1x")?,
        vec!["decisions/x.md".to_owned()]
    );
    Ok(())
}

fn gate_fixture(status: &str, cited: &[&str], times: &Value) -> Result<Harness> {
    let h = fixture("cite-gate")?;
    h.put(
        "record-cites",
        &json!({"data":{"frontmatter":{"status":status},"cites":cited}}),
    )?;
    h.put("source-times", times)?;
    std::fs::write(
        h.root.join("after-session"),
        r#"#!/bin/sh
if printf '%s' "$2" | jq -e '.cite // false' >/dev/null; then
    jq --arg p 'echo:C0EXAMPLE09/proof' '.data.cites += [$p]' "$TEST_ROOT/record-cites" > "$TEST_ROOT/new-cites"
    mv "$TEST_ROOT/new-cites" "$TEST_ROOT/record-cites"
fi
"#,
    )?;
    Ok(h)
}

fn resolved(pointer: &str, time: &str) -> Value {
    json!({"data":{"results":[{"input":pointer,"pointer":pointer,"text":"Example source","error":null,
        "records":[{"pointer":pointer,"ts":time}]}]}})
}

fn gate_times() -> Value {
    json!({
        (PROOF): resolved(PROOF, "2026-11-20T00:00:00.000000000Z"),
        "echo:C0EXAMPLE09/old": resolved("echo:C0EXAMPLE09/old", "2026-11-19T00:00:00.000000000Z")
    })
}

fn gate_answers(first: Value, second: Value) -> Value {
    Value::Array(vec![
        worker(
            json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
            &[note("decisions/x.md", true)],
        ),
        first,
        second,
    ])
}

fn gate_run(h: &Harness, first: Value, second: Value) -> Result<std::process::Output> {
    h.put("answers", &gate_answers(first, second))?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

fn refused() -> Value {
    cross(
        vec![],
        vec![ack("decisions/x.md", Some("unsupported"))],
        &[],
    )
}

fn gate_applies() -> Value {
    json!({"written":["decisions/x.md"],"cite":true,
        "text":format!("cross-thread-result {}\ncross-thread step complete",
            json!({"applied":[ack("decisions/x.md", None)],"declined":[]}))})
}

fn assert_gate_control() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    gate_run(&h, refused(), gate_applies())?;
    assert!(
        h.calls().contains("start trial-test.r1g"),
        "positive control did not start the gate"
    );
    Ok(())
}

#[test]
fn the_cite_gate_reruns_a_declined_positive_note() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                &[note("decisions/x.md", true), note("decisions/y.md", true)]
            ),
            cross(
                vec![],
                vec![
                    ack("decisions/x.md", Some("unsupported")),
                    ack("decisions/y.md", Some("already-recorded"))
                ],
                &[]
            ),
            gate_applies()
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(h.calls().contains("start trial-test.r1g"));
    assert_eq!(sent_to_cross(&h, "trial-test.r1g")?, vec!["decisions/x.md"]);
    assert_eq!(
        ledger(&h, "w1")?.pointer("/0/record"),
        Some(&json!("decisions/x.md"))
    );
    Ok(())
}

#[test]
fn an_applied_note_that_changed_nothing_fails_the_cite_check() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let mut first = cross(
        vec![ack("decisions/x.md", None)],
        vec![],
        &["decisions/x.md"],
    );
    first.as_object_mut().context("cross answer")?.insert(
        "write_changes".into(),
        json!([{"path":"decisions/x.md","changed":false}]),
    );
    gate_run(&h, first, gate_applies())?;
    assert!(h.calls().contains("start trial-test.r1g"));
    Ok(())
}

#[test]
fn a_missing_cross_acknowledgement_remains_unacknowledged() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    gate_run(&h, cross(vec![], vec![], &[]), refused())?;
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert!(!h.calls().contains("marker advance"));
    assert_eq!(state_count(&h)?, Some(1));
    Ok(())
}

#[test]
fn an_applied_changed_put_without_a_citation_starts_the_gate() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let first = cross(
        vec![ack("decisions/x.md", None)],
        vec![],
        &["decisions/x.md"],
    );
    gate_run(&h, first, gate_applies())?;
    assert!(h.calls().contains("start trial-test.r1g"));
    assert_eq!(
        ledger(&h, "w1")?.pointer("/0/record"),
        Some(&json!("decisions/x.md"))
    );
    Ok(())
}

#[test]
fn review_notes_and_other_declines_start_no_gate_session() -> Result<()> {
    for reason in ["already-recorded", "conflict"] {
        let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
        gate_run(
            &h,
            cross(vec![], vec![ack("decisions/x.md", Some(reason))], &[]),
            gate_applies(),
        )?;
        assert!(!h.calls().contains("start trial-test.r1g"), "{reason}");
    }
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    h.put(
        "thread-answer",
        &json!({"data":{"threads":[{"thread_key":"echo:C0EXAMPLE09"}]}}),
    )?;
    let decline =
        json!({"thread":KEY,"record":"decisions/x.md","pointer":PROOF,"reason":"unsupported"});
    h.put(
        "answers",
        &json!([
            review_worker("unchanged", "unsettled", &[PROOF]),
            cross(vec![], vec![decline], &[])
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(round.pointer("/notes/0/change"), Some(&json!("review")));
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert_gate_control()?;
    Ok(())
}

#[test]
fn an_older_pointer_is_outside_the_gate() -> Result<()> {
    let mut times = gate_times();
    times.as_object_mut().context("source times")?.insert(
        "echo:C0EXAMPLE09/old".into(),
        resolved("echo:C0EXAMPLE09/old", "2026-11-21T00:00:00.000000000Z"),
    );
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &times)?;
    gate_run(&h, refused(), gate_applies())?;
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert_gate_control()?;
    Ok(())
}

#[test]
fn an_unreadable_cited_source_is_logged_and_omitted_from_the_time_comparison() -> Result<()> {
    let h = gate_fixture(
        "open",
        &["echo:C0EXAMPLE09/old", "echo:C0EXAMPLE09/missing"],
        &gate_times(),
    )?;
    let out = gate_run(&h, refused(), gate_applies())?;
    assert!(h.calls().contains("start trial-test.r1g"));
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate: decisions/x.md: 1 cited source(s) unreadable"));
    Ok(())
}

#[test]
fn a_multiversion_cited_source_uses_its_newest_stored_version_time() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let tree = h.root.join("tree-versions");
    std::fs::create_dir_all(&tree)?;
    std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"example\"\n[[sources]]\nid = \"echo\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE09\"]\n")?;
    for (id, timestamp, messages) in [
        (
            "20261119T010000Z-0000",
            "2026-11-19T01:00:00Z",
            vec![("old", "2026-11-19T00:00:00Z", "Old version")],
        ),
        (
            "20261121T010000Z-0000",
            "2026-11-21T01:00:00Z",
            vec![
                ("old", "2026-11-21T00:00:00Z", "New version"),
                ("proof", "2026-11-20T00:00:00Z", "Later evidence"),
            ],
        ),
    ] {
        let window = h.root.join("data-versions/windows").join(id);
        std::fs::create_dir_all(&window)?;
        std::fs::write(window.join("manifest.json"), json!({"version":1,"window":id,
            "generated_at":timestamp,"window_end":timestamp,"sources":{},"warnings":[],"exit_status":"ok"}).to_string())?;
        std::fs::write(window.join("rendered.md"), "# Example\n")?;
        let records = messages
            .into_iter()
            .map(|(id, ts, text)| {
                json!({"source":"echo","record":{"pointer":format!("echo:C0EXAMPLE09/{id}"),
                "stream":"C0EXAMPLE09","ts":ts,"text":text}})
                .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(window.join("records.jsonl"), format!("{records}\n"))?;
    }
    std::fs::write(h.root.join("resolve-real"), "")?;
    let resolved = h.json("ctx --json resolve echo:C0EXAMPLE09/old")?;
    assert_eq!(
        resolved.pointer("/data/results/0/records/0/ts"),
        Some(&json!("2026-11-21T00:00:00.000000000Z"))
    );
    let resolved = h.json("ctx --json resolve echo:C0EXAMPLE09/proof")?;
    assert_eq!(
        resolved.pointer("/data/results/0/records/0/ts"),
        Some(&json!("2026-11-20T00:00:00.000000000Z"))
    );
    gate_run(&h, refused(), gate_applies())?;
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert_gate_control()?;
    Ok(())
}

#[test]
fn an_unresolvable_note_pointer_is_outside_the_gate() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &json!({}))?;
    gate_run(&h, refused(), gate_applies())?;
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert_gate_control()?;
    Ok(())
}

#[test]
fn a_non_open_status_is_outside_the_gate() -> Result<()> {
    for status in ["open", "deferred", "proposed", "closed"] {
        let h = gate_fixture(status, &["echo:C0EXAMPLE09/old"], &gate_times())?;
        gate_run(&h, refused(), gate_applies())?;
        assert_eq!(
            h.calls().contains("start trial-test.r1g"),
            status != "closed",
            "{status}"
        );
    }
    Ok(())
}

#[test]
fn a_refused_cite_gate_session_names_itself() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let out = gate_run(
        &h,
        refused(),
        json!({"stop":"error","exit":1,"refused":true}),
    )?;
    assert_eq!(
        refusal_lines(&out),
        ["run-cycle: the session was stopped by a model refusal: trial-test.r1g"]
    );
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate refused decisions/x.md echo:C0EXAMPLE09/proof"));
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_second_refusal_keeps_the_decline_logs_it_and_moves_the_marker() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let out = gate_run(&h, refused(), refused())?;
    assert_eq!(refusal_lines(&out), [] as [String; 0]);
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate refused decisions/x.md echo:C0EXAMPLE09/proof"));
    assert_eq!(
        ledger(&h, "w1")?.pointer("/0/reason"),
        Some(&json!("handoff-declined:unsupported"))
    );
    assert!(h.calls().contains("marker advance w1"));
    Ok(())
}

#[test]
fn a_cite_gate_with_no_time_refuses_each_note_and_passes_the_window() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    std::fs::write(
        h.root.join("after-session"),
        "#!/bin/sh\ncase \"$1\" in *r1x) echo 3060 > \"$TEST_ROOT/clock\" ;; esac\n",
    )?;
    h.put(
        "answers",
        &json!([
            worker(
                json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                &[note("decisions/x.md", true), note("decisions/y.md", true)]
            ),
            cross(
                vec![],
                vec![
                    ack("decisions/x.md", Some("unsupported")),
                    ack("decisions/y.md", Some("unsupported"))
                ],
                &[]
            )
        ]),
    )?;
    let out = h.run("echo 1500 > \"$TEST_ROOT/clock\"; run_started=0; run_thread_round 1")?;
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!h.calls().contains("start trial-test.r1g"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for path in ["decisions/x.md", "decisions/y.md"] {
        assert!(
            stderr.contains(&format!("cite gate refused {path} {PROOF}")),
            "{stderr}"
        );
    }
    assert!(h.calls().contains("marker advance w1"));
    assert_eq!(
        ledger(&h, "w1")?.pointer("/0/reason"),
        Some(&json!("handoff-declined:unsupported"))
    );
    assert_eq!(saved_notes(&h)?, [] as [Value; 0]);
    Ok(())
}

#[test]
fn a_second_run_after_the_citation_starts_no_gate_session() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    gate_run(&h, refused(), gate_applies())?;
    assert!(h.calls().contains("start trial-test.r1g"));
    h.put(
        "answers",
        &json!([
            {},
            {},
            {},
            worker(
                json!({"handed_on":"decisions/x.md","pointers":[NEW]}),
                &[note("decisions/x.md", true)]
            ),
            refused()
        ]),
    )?;
    let second = h.run("run_thread_round 2")?;
    ensure!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    assert_eq!(
        h.json(r#"record_changes "$CTX_DATA_DIR/agent-sessions/trial-test.r2w1.events.json""#)?,
        json!([])
    );
    assert_eq!(sent_to_cross(&h, "trial-test.r2x")?, vec!["decisions/x.md"]);
    assert_eq!(
        h.json(r#"record_changes "$CTX_DATA_DIR/agent-sessions/trial-test.r2x.events.json""#)?,
        json!([])
    );
    assert!(!h
        .root
        .join("data/agent-sessions/trial-test.r2g.events.json")
        .exists());
    Ok(())
}

#[test]
fn the_cite_gate_logs_each_citation_it_writes() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let out = gate_run(&h, refused(), gate_applies())?;
    assert!(String::from_utf8_lossy(&out.stderr)
        .contains("cite gate cited echo:C0EXAMPLE09/proof on decisions/x.md"));
    Ok(())
}

#[test]
fn a_readable_thread_citation_compares_its_latest_message() -> Result<()> {
    let mut times = gate_times();
    times.as_object_mut().context("source times")?.insert(
        "gmail:thread/cccccccccccccccc".into(),
        json!({"data":{"results":[{"pointer":"gmail:thread/cccccccccccccccc","error":null,
        "text":"Example conversation","records":[
            {"pointer":"gmail:aaaaaaaaaaaaaaaa","ts":"2026-11-19T00:00:00.000000000Z"},
            {"pointer":"gmail:bbbbbbbbbbbbbbbb","ts":"2026-11-21T00:00:00.000000000Z"}
        ]}]}}),
    );
    let h = gate_fixture("open", &["gmail:thread/cccccccccccccccc"], &times)?;
    let out = gate_run(&h, refused(), gate_applies())?;
    assert!(!h.calls().contains("start trial-test.r1g"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("cited source(s) unreadable"));
    *times
        .pointer_mut("/gmail:thread~1cccccccccccccccc/data/results/0/records/1/ts")
        .context("latest message timestamp")? = json!("2026-11-19T12:00:00.000000000Z");
    let control = gate_fixture("open", &["gmail:thread/cccccccccccccccc"], &times)?;
    let out = gate_run(&control, refused(), gate_applies())?;
    assert!(control.calls().contains("start trial-test.r1g"));
    assert!(!String::from_utf8_lossy(&out.stderr).contains("cited source(s) unreadable"));
    Ok(())
}
