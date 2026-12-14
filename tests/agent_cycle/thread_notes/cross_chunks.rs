use super::*;
/// The round's notes on seven records, all of them covered (the records share one cited set,
/// which the first session's citation extends for every record); each session applies its own
/// records with a changed put. So the check passes only when it counts the puts of all three
/// sessions as changed.
fn three_chunk_gate_run(h: &Harness, script: &str) -> Result<std::process::Output> {
    let records = ["a", "b", "c", "e", "f", "g", "z"];
    let notes: Vec<Value> = records
        .iter()
        .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
        .collect();
    let written = |names: &[&str]| -> Vec<String> {
        names
            .iter()
            .map(|name| format!("decisions/{name}.md"))
            .collect()
    };
    h.put(
        "answers",
        &json!([
            worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
            {"written":written(&["a", "b", "c"]),"cite":true},
            {"written":written(&["e", "f", "g"])},
            {"written":written(&["z"])},
            {}
        ]),
    )?;
    let out = h.run(script)?;
    ensure!(
        h.calls().contains("start trial-test.r1x3"),
        "the third cross session did not start: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(out)
}

/// The cite check reads every cross session of the round: a covered note applied in the first,
/// with a changed put and the citation, needs no gate. The control in the same test gives the
/// check only the last session's directory; the note then looks unapplied and the gate starts.
#[test]
fn the_cite_gate_reads_every_cross_session_of_the_round() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let out = three_chunk_gate_run(&h, "run_thread_round 1")?;
    assert!(
        !h.calls().contains("start trial-test.r1g"),
        "{}\n{}",
        h.calls(),
        String::from_utf8_lossy(&out.stderr)
    );
    let control = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let original = crate::fixtures::script_function("cite_gate_failures")?.replacen(
        "cite_gate_failures() {",
        "original_cite_gate_failures() {",
        1,
    );
    let script = format!(
        r#"{original}
cite_gate_failures() {{ original_cite_gate_failures "$(printf '%s\n' "$1" | sed -n '$p')" "$2"; }}
run_thread_round 1"#
    );
    three_chunk_gate_run(&control, &script)?;
    assert!(
        control.calls().contains("start trial-test.r1g"),
        "the control did not start the gate: {}",
        control.calls()
    );
    Ok(())
}

/// A later cross session that does not finish leaves the step's cite check undone, so a covered
/// note an earlier session applied without the citation keeps no acknowledgement: it is logged
/// unacknowledged and waits in the thread state, to be offered again. The control in the same
/// test has the first session add the citation; its notes then keep their acknowledgement.
#[test]
fn a_failed_later_chunk_keeps_an_uncited_earlier_note_waiting() -> Result<()> {
    for cite in [false, true] {
        let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
        std::fs::write(
            h.root.join("after-session"),
            r#"#!/bin/sh
if printf '%s' "$2" | jq -e '.cite // false' >/dev/null; then
    jq --arg p 'echo:C0EXAMPLE09/proof' '.data.cites += [$p]' "$TEST_ROOT/record-cites" > "$TEST_ROOT/new-cites"
    mv "$TEST_ROOT/new-cites" "$TEST_ROOT/record-cites"
fi
case "$1" in *.r1x2) ;; *) exit 0 ;; esac
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","name":"bash"}]}}' >> "$1.events.json"
"#,
        )?;
        let notes: Vec<Value> = ["a", "b", "c", "e"]
            .iter()
            .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
            .collect();
        h.put(
            "answers",
            &json!([
                worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
                {"written":["decisions/a.md","decisions/b.md","decisions/c.md"],"cite":cite},
                {}
            ]),
        )?;
        let out = h.run("run_thread_round 1")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(!out.status.success(), "{cite}: the round passed: {stderr}");
        assert!(
            h.calls().contains("start trial-test.r1x2"),
            "{cite}: {stderr}"
        );
        let want = if cite { "applied" } else { "unacknowledged" };
        let line =
            format!("run-cycle: round 1: note {KEY} decisions/a.md {PROOF} for {NEW}: {want}");
        assert!(
            stderr.lines().any(|l| l == line),
            "{cite}: missing `{line}` in {stderr}"
        );
        let state = h.get("data/agent-sessions/thread-state.json")?;
        let acked = state
            .get("notes")
            .and_then(Value::as_array)
            .context("notes")?
            .iter()
            .filter(|n| n.get("record") == Some(&json!("decisions/a.md")))
            .any(|n| n.get("ack").is_some_and(|a| !a.is_null()));
        assert_eq!(acked, cite, "{cite}: {state}");
    }
    Ok(())
}

/// A waiting thread's failure names the session that held a note it counts the failure for, not
/// one whose notes count none: the first session applies a, b and c without the citation, and the
/// second (d.md) does not finish, so the dropped acknowledgements of a, b and c count no failure
/// and the failure is d's. The worker emits d first; the control in the same test emits it last.
#[test]
fn a_waiting_threads_failure_names_the_session_of_a_note_it_counts() -> Result<()> {
    for order in [["d", "a", "b", "c"], ["a", "b", "c", "d"]] {
        let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
        std::fs::write(
            h.root.join("after-session"),
            r#"#!/bin/sh
case "$1" in *.r1x2) ;; *) exit 0 ;; esac
printf '%s\n' '{"type":"message_end","message":{"role":"assistant","stopReason":"toolUse","content":[{"type":"toolCall","name":"bash"}]}}' >> "$1.events.json"
"#,
        )?;
        let notes: Vec<Value> = order
            .iter()
            .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
            .collect();
        h.put(
            "answers",
            &json!([
                worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
                {"written":["decisions/a.md","decisions/b.md","decisions/c.md"]},
                {}
            ]),
        )?;
        let out = h.run("run_thread_round 1")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(
            !out.status.success(),
            "{order:?}: the round passed: {stderr}"
        );
        let state = h.get("data/agent-sessions/thread-state.json")?;
        assert_eq!(
            state.pointer(&format!("/failed/{KEY}/sessions")),
            Some(&json!(["trial-test.r1x2"])),
            "{order:?}: {state}\n{stderr}"
        );
    }
    Ok(())
}

/// A handed-on pointer's ledger line names the session that applied the record it names: notes
/// on four records go to two cross sessions, the first declines its three and the second applies
/// d.md, so the line for the pointer names `decisions/d.md` and the second session.
#[test]
fn a_handoff_ledger_line_names_the_session_that_applied_its_record() -> Result<()> {
    let h = fixture("ledger-handoff-session")?;
    let notes: Vec<Value> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| note(&format!("decisions/{name}.md"), true))
        .collect();
    h.put(
        "answers",
        &json!([
            worker(
                json!({"handed_on":"decisions/a.md","pointers":[NEW]}),
                &notes
            ),
            cross(
                vec![],
                ["a", "b", "c"]
                    .iter()
                    .map(|name| ack(&format!("decisions/{name}.md"), Some("nothing-new")))
                    .collect(),
                &[]
            ),
            cross(
                vec![ack("decisions/d.md", None)],
                vec![],
                &["decisions/d.md"]
            )
        ]),
    )?;
    let out = h.run("run_thread_round 1")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let ledger = std::fs::read_to_string(h.root.join("data/dispositions/w1.jsonl"))?;
    let line = ledger
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line.get("pointer") == Some(&json!(NEW)))
        .with_context(|| format!("no line for {NEW} in {ledger}"))?;
    assert_eq!(line.get("record"), Some(&json!("decisions/d.md")), "{line}");
    assert_eq!(
        line.get("session"),
        Some(&json!("trial-test.r1x2")),
        "{line}"
    );
    Ok(())
}

/// A failure the gate never produced is not counted. When a later chunk does not start, a note an
/// earlier chunk applied without the citation loses its acknowledgement, but its thread counts no
/// failure, since no gate judged the note. The control in the same test is a round whose gate
/// started with the note and did not finish (it moved the marker): the note was the gate's, so its
/// thread counts the failure.
#[test]
fn a_note_the_gate_never_judged_counts_no_failure() -> Result<()> {
    for gate_ran in [false, true] {
        let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
        std::fs::write(h.root.join("after-session"), "#!/bin/sh\n")?;
        let records: &[&str] = if gate_ran {
            &["a", "b", "c"]
        } else {
            &["a", "b", "c", "e"]
        };
        let notes: Vec<Value> = records
            .iter()
            .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
            .collect();
        let written = json!(["decisions/a.md", "decisions/b.md", "decisions/c.md"]);
        let answers = if gate_ran {
            json!([
                worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
                {"written":written},
                {"moves_marker":true}
            ])
        } else {
            json!([
                worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
                {"elapsed":2850,"written":written},
                {}
            ])
        };
        h.put("answers", &answers)?;
        let out = h.run("run_started=100; run_thread_round 1")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        ensure!(
            !out.status.success(),
            "{gate_ran}: the round passed: {stderr}"
        );
        assert_eq!(
            h.calls().contains("start trial-test.r1g"),
            gate_ran,
            "{gate_ran}: {stderr}"
        );
        assert_eq!(
            state_count(&h)?,
            if gate_ran { Some(1) } else { None },
            "{gate_ran}: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn a_gate_that_cannot_start_counts_no_failure_and_is_not_named() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    h.put("answers", &gate_answers(refused(), gate_applies()))?;
    let out = h.run(
        r#"cross_prompt() {
    case "$1" in *.r1g.round.json) start_session() { return 1; } ;; esac
}
run_thread_round 1 || :"#,
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(h.calls().contains("start trial-test.r1x"), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert_eq!(state_count(&h)?, None, "{stderr}");
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    assert_eq!(notes.pointer("/0/ack"), Some(&json!("none")), "{notes}");
    assert_eq!(
        notes.pointer("/0/session"),
        Some(&json!("trial-test.r1x")),
        "{notes}"
    );
    assert!(!h.calls().contains("marker advance"), "{stderr}");
    Ok(())
}

#[test]
fn a_gate_whose_input_cannot_be_written_counts_no_failure() -> Result<()> {
    for suffix in ["round.json", "threads.json"] {
        let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
        h.put("answers", &gate_answers(refused(), gate_applies()))?;
        std::fs::create_dir(
            h.root
                .join(format!("data/agent-sessions/trial-test.r1g.{suffix}")),
        )?;
        let out = h.run("run_thread_round 1 || :")?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !h.calls().contains("start trial-test.r1g"),
            "{suffix}: {stderr}"
        );
        assert_eq!(state_count(&h)?, None, "{suffix}: {stderr}");
        let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
        assert_eq!(
            notes.pointer("/0/session"),
            Some(&json!("trial-test.r1x")),
            "{suffix}: {notes}"
        );
    }
    Ok(())
}

#[test]
fn termination_before_gate_start_does_not_count_or_name_the_gate() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    h.put("answers", &gate_answers(refused(), gate_applies()))?;
    let out = h.run(
        r#"cross_prompt() {
    case "$1" in *.r1g.round.json) run_terminated=1 ;; esac
}
run_thread_round 1 || :"#,
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!h.calls().contains("start trial-test.r1g"), "{stderr}");
    assert_eq!(state_count(&h)?, None, "{stderr}");
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    assert_eq!(
        notes.pointer("/0/session"),
        Some(&json!("trial-test.r1x")),
        "{notes}"
    );
    Ok(())
}

#[test]
fn failed_cite_check_preserves_supported_declines_but_drops_a_gated_ack() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let notes: Vec<Value> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
        .collect();
    let result = json!({
        "applied":[ack("decisions/c.md", None)],
        "declined":[ack("decisions/a.md", Some("already-recorded")),
                    ack("decisions/b.md", Some("conflict"))]
    });
    h.put(
        "answers",
        &json!([
            worker(json!({"handed_on":"decisions/a.md","pointers":[NEW]}), &notes),
            {"elapsed":2850,"written":["decisions/c.md"],
             "text":format!("cross-thread-result {result}\ncross-thread step complete")}
        ]),
    )?;
    let out =
        h.run("cite_gate_failures() { return 1; }; run_started=100; run_thread_round 1 || :")?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(h.calls().contains("start trial-test.r1x"), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r1x2"), "{stderr}");
    let recorded = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    for (record, wanted, reason) in [
        ("decisions/a.md", "declined", Some("already-recorded")),
        ("decisions/b.md", "declined", Some("conflict")),
        ("decisions/c.md", "none", None),
        ("decisions/d.md", "none", None),
    ] {
        let entry = recorded
            .as_array()
            .context("round notes")?
            .iter()
            .find(|n| n["record"] == record)
            .context("missing note")?;
        assert_eq!(entry["ack"], wanted, "{record}: {recorded}");
        assert_eq!(
            entry.get("reason").and_then(Value::as_str),
            reason,
            "{record}: {recorded}"
        );
    }
    assert_eq!(state_count(&h)?, None, "{stderr}");
    Ok(())
}

#[test]
fn capped_chunks_retry_uncited_notes_and_progress_across_three_rounds() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    let notes: Vec<Value> = ["a", "b", "c", "d"]
        .iter()
        .map(|name| proved(&format!("decisions/{name}.md"), PROOF))
        .collect();
    let w = worker(
        json!({"handed_on":"decisions/a.md","pointers":[NEW]}),
        &notes,
    );
    h.put(
        "answers",
        &json!([
            w, {"written":["decisions/a.md","decisions/b.md"]},
            w, {"written":["decisions/a.md","decisions/b.md"],"cite":true},
            w, {"written":["decisions/c.md","decisions/d.md"]}
        ]),
    )?;
    let out = h.run(
        r#"MAX_CROSS_CHUNKS=1; CROSS_RECORDS_PER_SESSION=2
run_thread_round 1 || :
cp "$thread_state_file" "$TEST_ROOT/state-round1"
cp "$TEST_ROOT/calls" "$TEST_ROOT/calls-round1"
run_thread_round 2 || :
cp "$thread_state_file" "$TEST_ROOT/state-round2"
cp "$TEST_ROOT/calls" "$TEST_ROOT/calls-round2"
run_thread_round 3"#,
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    assert_eq!(
        sent_to_cross(&h, "trial-test.r1x")?,
        ["decisions/a.md", "decisions/b.md"]
    );
    assert_eq!(
        sent_to_cross(&h, "trial-test.r2x")?,
        ["decisions/a.md", "decisions/b.md"]
    );
    assert_eq!(
        sent_to_cross(&h, "trial-test.r3x")?,
        ["decisions/c.md", "decisions/d.md"]
    );
    let first = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    assert!(
        first
            .as_array()
            .context("round notes")?
            .iter()
            .all(|n| n["ack"] == "none"),
        "{first}"
    );
    for round in [1, 2] {
        let state = h.get(&format!("state-round{round}"))?;
        assert!(
            state.pointer(&format!("/failed/{KEY}")).is_none(),
            "{state}"
        );
        let calls = std::fs::read_to_string(h.root.join(format!("calls-round{round}")))?;
        assert!(!calls.contains("marker advance"), "{calls}");
    }
    for record in ["decisions/c.md", "decisions/d.md"] {
        let entry = first
            .as_array()
            .context("round notes")?
            .iter()
            .find(|n| n["record"] == record)
            .context("unoffered note")?;
        assert!(entry["session"].is_null(), "{first}");
    }
    assert_eq!(state_count(&h)?, None, "{stderr}");
    assert!(h.calls().contains("marker advance w1"), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r1x2"), "{stderr}");
    assert!(!h.calls().contains("start trial-test.r2x2"), "{stderr}");
    Ok(())
}

#[test]
fn cite_check_failure_after_all_chunks_keeps_note_unacknowledged() -> Result<()> {
    let h = gate_fixture("open", &["echo:C0EXAMPLE09/old"], &gate_times())?;
    h.put(
        "answers",
        &gate_answers(
            cross(
                vec![ack("decisions/x.md", None)],
                vec![],
                &["decisions/x.md"],
            ),
            gate_applies(),
        ),
    )?;
    let out = h.run("cite_gate_failures() { return 1; }; run_thread_round 1 || :")?;
    let notes = h.get("data/agent-sessions/trial-test.r1.notes.json")?;
    assert_eq!(
        notes.pointer("/0/ack"),
        Some(&json!("none")),
        "{}\n{notes}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(state_count(&h)?, None);
    Ok(())
}

#[test]
fn a_failed_cite_check_handles_dropped_notes_larger_than_one_argument() -> Result<()> {
    let h = fixture("large-dropped-notes")?;
    let out = h.run(r#"
        acknowledged_notes="$(jq -cn '[range(0;400) as $i | {thread:"A",record:"decisions/a.md",pointer:("echo:C0EXAMPLE01/"+($i|tostring)+("x"*512)),disposition:"record"}]')"
        gate_candidates="$(printf '%s' "$acknowledged_notes" | jq -c 'map(del(.disposition))')"
        cross_chunks='[[]]'
        cross_chunk=1
        chunk_started=false
        cross_dirs=started
        cite_gate_failures() { return 1; }
        cross_chunk_failed
        printf '%s' "$cross_uncounted" | jq length
    "#)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "400");
    Ok(())
}
