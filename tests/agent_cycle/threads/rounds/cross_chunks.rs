use super::*;

mod note_reports;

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

/// Seven records' notes, with unreadable source times, go in path order to three sessions:
/// at most three records each, and all notes of a record in one session.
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
    stop_sessions_at_the_time_limit(&h, "*.r1x2")?;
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

#[test]
fn rules_failure_before_cross_session_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-rules-fail")?;
    two_chunk_notes(&h)?;
    h.put("answers", &json!([{"notes":notes_a_b(&h)?}]))?;
    let original_ctx = include_str!("../../thread_fixtures.rs")
        .split_once("ctx() {\n")
        .and_then(|(_, rest)| rest.split_once("\nstart_session() {"))
        .context("fixture ctx function")?
        .0;
    let script = format!(
        "original_ctx() {{\n{original_ctx}\nctx() {{ if [ \"$*\" = 'rules --json' ]; then return 1; fi; original_ctx \"$@\"; }}\nrun_thread_round 1 || :"
    );
    let out = h.run(&script)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!h.calls().contains("start trial-test.r1x"), "{stderr}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    for key in ["A", "B"] {
        assert!(
            state.pointer(&format!("/failed/{key}")).is_none(),
            "{state}"
        );
    }
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    for note in notes.as_array().context("round notes")? {
        assert!(note.get("session").is_none_or(Value::is_null), "{note}");
    }
    Ok(())
}

#[test]
fn cite_candidate_failure_before_cross_session_counts_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-candidates-fail")?;
    two_chunk_notes(&h)?;
    h.put("answers", &json!([{"notes":notes_a_b(&h)?}]))?;
    let out = h.run("cite_gate_candidates() { return 1; }; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!h.calls().contains("start trial-test.r1x"), "{stderr}");
    let state = h.get("data/agent-sessions/thread-state.json")?;
    for key in ["A", "B"] {
        assert!(
            state.pointer(&format!("/failed/{key}")).is_none(),
            "{state}"
        );
    }
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    for note in notes.as_array().context("round notes")? {
        assert!(note.get("session").is_none_or(Value::is_null), "{note}");
    }
    Ok(())
}

#[test]
fn oldest_window_with_unreadable_source_precedes_continuous_newer_load() -> Result<()> {
    let h = Harness::new("thread-cross-oldest-window")?;
    h.put(
        "pending",
        &answer(
            &[("w1", None), ("w2", None)],
            &[thread("A", 1, &["w1"]), thread("B", 1, &["w2"])],
        ),
    )?;
    let old = note_on("A", "decisions/z.md", "echo:C0EXAMPLE09/unreadable");
    let note_a = note_on("B", "decisions/a.md", "echo:C0EXAMPLE09/a");
    let note_b = note_on("B", "decisions/b.md", "echo:C0EXAMPLE09/b");
    let note_c = note_on("B", "decisions/c.md", "echo:C0EXAMPLE09/c");
    let note_d = note_on("B", "decisions/d.md", "echo:C0EXAMPLE09/d");
    let response = json!({"data":{"results":[{"error":null,"records":[{"ts":"2026-11-20T00:00:00.000000000Z"}]}]}});
    h.put(
        "source-times",
        &json!({
            "echo:C0EXAMPLE09/a":response,
            "echo:C0EXAMPLE09/b":response,
            "echo:C0EXAMPLE09/c":response,
            "echo:C0EXAMPLE09/d":response
        }),
    )?;
    h.put(
        "answers",
        &json!([
            {"notes":[old, note_a, note_b]}, {"written":["decisions/z.md"]},
            {"notes":[note_a, note_b, note_c]}, {"written":["decisions/a.md"]},
            {"notes":[note_a, note_b, note_c, note_d]}, {"written":["decisions/b.md"]}
        ]),
    )?;
    let out = h.run(
        "MAX_CROSS_CHUNKS=1; CROSS_RECORDS_PER_SESSION=1; run_thread_round 1 || :; run_thread_round 2 || :; run_thread_round 3 || :",
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        round_records(&h, "trial-test.r1x")?,
        ["decisions/z.md"],
        "{stderr}"
    );
    assert_eq!(
        round_records(&h, "trial-test.r2x")?,
        ["decisions/a.md"],
        "{stderr}"
    );
    assert_eq!(
        round_records(&h, "trial-test.r3x")?,
        ["decisions/b.md"],
        "{stderr}"
    );
    let first = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    let oldest = first
        .as_array()
        .context("notes")?
        .iter()
        .find(|note| note["record"] == "decisions/z.md")
        .context("oldest note")?;
    assert_eq!(oldest["ack"], "applied", "{first}");
    assert!(!h.calls().contains("marker advance"), "{stderr}");
    Ok(())
}

#[test]
fn capped_cross_sessions_offer_the_oldest_record_first() -> Result<()> {
    let h = Harness::new("thread-cross-oldest-first")?;
    stage_round(&h)?;
    let notes = json!([
        note_on("A", "decisions/a.md", "echo:C0EXAMPLE09/a"),
        note_on("A", "decisions/b.md", "echo:C0EXAMPLE09/b"),
        note_on("A", "decisions/c.md", "echo:C0EXAMPLE09/c"),
        note_on("A", "decisions/z.md", "echo:C0EXAMPLE09/new"),
        note_on("A", "decisions/z.md", "echo:C0EXAMPLE09/old")
    ]);
    let response =
        |time: &str| json!({"data":{"results":[{"error":null,"records":[{"ts":time}]}]}});
    h.put(
        "source-times",
        &json!({
            "echo:C0EXAMPLE09/a":response("2026-11-20T00:00:00.000000000Z"),
            "echo:C0EXAMPLE09/b":response("2026-11-20T00:00:00.000000000Z"),
            "echo:C0EXAMPLE09/new":response("2026-11-21T00:00:00.000000000Z"),
            "echo:C0EXAMPLE09/old":response("2026-11-19T00:00:00.000000000Z")
        }),
    )?;
    h.put(
        "answers",
        &json!([
            {"notes":notes},
            {"written":["decisions/z.md","decisions/a.md","decisions/b.md"]}
        ]),
    )?;
    let out = h.run("MAX_CROSS_CHUNKS=1; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        round_records(&h, "trial-test.r1x")?,
        ["decisions/z.md", "decisions/a.md", "decisions/b.md"],
        "{stderr}"
    );
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(
        round
            .get("notes")
            .and_then(Value::as_array)
            .context("notes")?
            .iter()
            .filter(|note| note["record"] == "decisions/z.md")
            .count(),
        2,
        "{round}"
    );
    let saved = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    assert!(
        saved
            .as_array()
            .context("notes")?
            .iter()
            .filter(|note| note["record"] == "decisions/z.md")
            .all(|note| note["ack"] == "applied"),
        "{saved}"
    );
    assert!(!h.calls().contains("start trial-test.r1x2"), "{stderr}");
    Ok(())
}

/// A capped round starts the first chunk and leaves later notes unoffered without counting them.
#[test]
fn notes_past_the_chunk_limit_count_no_failure() -> Result<()> {
    let h = Harness::new("thread-cross-chunk-limit")?;
    two_chunk_notes(&h)?;
    h.put("rules", &json!({"data":{"cycle_log":"metrics/cycles.md"}}))?;
    h.put(
        "answers",
        &json!([{"notes":notes_a_b(&h)?,"written":["decisions/own.md"]}, {"written":["decisions/a.md","decisions/b.md","decisions/c.md"]}]),
    )?;
    let out = h.run("MAX_CROSS_CHUNKS=1; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains(
            "run-cycle: round 1: 1 cross-thread chunk(s) left for the next round; the step does not finish"
        ),
        "{stderr}"
    );
    assert!(h.calls().contains("start trial-test.r1x"), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r1x2"), "{stderr}");
    let round = h.get("data/agent-sessions/trial-test.r1x.round.json")?;
    assert_eq!(round.get("cycle_log"), Some(&Value::Null), "{round}");
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    let unoffered = notes
        .as_array()
        .context("round notes")?
        .iter()
        .find(|note| note["record"] == "decisions/d.md")
        .context("unoffered note")?;
    assert!(unoffered["session"].is_null(), "{notes}");
    assert!(!h.calls().contains("marker advance"), "{stderr}");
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
