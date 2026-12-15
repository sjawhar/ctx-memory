use super::*;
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
            stop_sessions_at_the_time_limit(&h, "*.r1x")?;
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
