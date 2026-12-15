//! A review session reads the sources its records cite from the files the runner wrote for it
//! (`<session>.inputs`), and the trial reports those reads as it reports ctx's own. The events
//! are a real review session's from a replay probe, `tests/fixtures/review-input-reads.jsonl`.

use super::*;

/// The real read events whose call id ends with one of `ids`, their paths naming `owner`'s inputs
/// in place of the capture's `trial-B.r1v1`.
fn review_read_events(ids: &[&str], owner: &str) -> Result<String> {
    let mut events = String::new();
    for line in
        std::fs::read_to_string(repo().join("tests/fixtures/review-input-reads.jsonl"))?.lines()
    {
        let event: Value = serde_json::from_str(line)?;
        let id = event
            .get("toolCallId")
            .and_then(Value::as_str)
            .unwrap_or("");
        if ids.iter().any(|wanted| id.ends_with(wanted)) {
            events.push_str(&line.replace("trial-B.r1v1.inputs", &format!("{owner}.inputs")));
            events.push('\n');
        }
    }
    Ok(events)
}

/// The capture's real inputs, as the runner wrote them for `trial-B.r1v1`, given to the rig for
/// run `run`'s review session `.r1v1`.
fn give_inputs(rig: &Rig, run: &str) -> Result<()> {
    let copied = Command::new("cp")
        .arg("-R")
        .arg(repo().join("tests/fixtures/review-inputs/trial-B.r1v1.inputs"))
        .arg(rig.root.join(format!("read-inputs-trial-{run}.v1")))
        .status()?;
    ensure!(copied.success(), "could not copy the review inputs");
    Ok(())
}

/// A review session's whole read of its own cited answer reads that answer's records, as a whole
/// resolve would, though its session's events are archived before the reads are taken: the
/// inputs stay on the scratch, where the trial maps each file through their `index.json`. A read
/// of another session's inputs, and a cut or selected read of its own, read nothing, and each
/// makes its session UNKNOWN.
#[test]
fn thread_trial_credits_a_review_sessions_whole_read_of_its_own_cited_input() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("settling.txt"),
        "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/example.md\techo:C0EXAMPLE01/700\n\
         decisions/other.md\techo:C0EXAMPLE01/reply\n",
    )?;
    // B reads its own cited/2.json whole: the answer for echo:C0EXAMPLE01/700.
    give_inputs(&rig, "B")?;
    std::fs::write(
        rig.root.join("read-events-trial-B.v1"),
        review_read_events(&["Nc5ZxW"], "trial-B.r1v1")?,
    )?;
    // C reads the same file of B's session: another session's inputs.
    std::fs::write(
        rig.root.join("read-events-trial-C.v1"),
        review_read_events(&["Nc5ZxW"], "trial-B.r1v1")?,
    )?;
    // A reads its own cited/2.json whole, and its own records/0.json cut and then selected.
    give_inputs(&rig, "A")?;
    std::fs::write(
        rig.root.join("read-events-trial-A.v1"),
        review_read_events(&["Nc5ZxW", "japKMp", "n6CyPf"], "trial-A.r1v1")?,
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        rig.root.join("out/sessions/trial-B.r1v1").is_dir(),
        "the session was not archived"
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let pointer = "echo:C0EXAMPLE01/700";
    let read_by: Vec<&str> = ["A", "B", "C"]
        .iter()
        .map(|run| {
            table_row(&reads, &[run, "decisions/example.md", pointer])
                .map(|row| row.get(3).copied().unwrap_or(""))
        })
        .collect::<Result<_>>()?;
    assert_eq!(read_by, ["trial-A.r1v1", "trial-B.r1v1", "-"], "{reads}");
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(
            &json!({"A":["trial-A.r1v1","trial-A.r1w1"],"B":["trial-B.r1w1"],
                     "C":["trial-C.r1v1","trial-C.r1w1"]})
        )
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for (session, why) in [
        ("trial-A.r1v1", "has an input read that ended cut, selected"),
        ("trial-C.r1v1", "has an input read that ended foreign"),
    ] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: {session} {why}; what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    let table = std::fs::read_to_string(rig.root.join("out/reads.tsv"))?;
    let row = table_row(&table, &["B", "trial-B.r1v1"])?;
    assert_eq!(
        row.get(4..8),
        Some(&["resolve", "--input,cited/2.json", "ok", pointer][..]),
        "{table}"
    );
    Ok(())
}

/// A review session's read of its inputs spelled other than by their plain path, and a grep that
/// climbs out of its directory with `..`, read nothing the trial can tie to a file, so the session
/// is UNKNOWN even though its plain read of `cited/2.json` credits `/700`. A session whose reads
/// are all plain stays out of `reads_unknown`.
#[test]
fn thread_trial_marks_a_session_unknown_for_an_input_read_spelled_another_way() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(
        rig.root.join("settling.txt"),
        "decisions/example.md\techo:C0EXAMPLE01/reply\ndecisions/example.md\techo:C0EXAMPLE01/700\n\
         decisions/other.md\techo:C0EXAMPLE01/reply\n",
    )?;
    for run in ["A", "B", "C"] {
        give_inputs(&rig, run)?;
    }
    // A reads its own records/1.json through a relative path that climbs out of its directory.
    let relative = review_read_events(&["63Up"], "trial-A.r1v1")?
        .replace("@CTX_DATA_DIR@/agent-sessions/", "../");
    std::fs::write(
        rig.root.join("read-events-trial-A.v1"),
        review_read_events(&["Nc5ZxW"], "trial-A.r1v1")? + &relative,
    )?;
    // B greps the directory above its own, which holds every session's inputs.
    let grep_start = json!({"type":"tool_execution_start","toolCallId":"grep-1","toolName":"grep",
                            "args":{"pattern":"C0EXAMPLE","path":".."}});
    let grep_end = json!({"type":"tool_execution_end","toolCallId":"grep-1","toolName":"grep",
                          "result":{"content":[{"type":"text","text":"cited/2.json:1:echo:C0EXAMPLE01/700"}],
                                    "details":{}},"isError":false});
    std::fs::write(
        rig.root.join("read-events-trial-B.v1"),
        review_read_events(&["Nc5ZxW"], "trial-B.r1v1")? + &format!("{grep_start}\n{grep_end}\n"),
    )?;
    // C reads its own cited/2.json by its plain path only.
    std::fs::write(
        rig.root.join("read-events-trial-C.v1"),
        review_read_events(&["Nc5ZxW"], "trial-C.r1v1")?,
    )?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let read_by: Vec<&str> = ["A", "B", "C"]
        .iter()
        .map(|run| {
            table_row(
                &reads,
                &[run, "decisions/example.md", "echo:C0EXAMPLE01/700"],
            )
            .map(|row| row.get(3).copied().unwrap_or(""))
        })
        .collect::<Result<_>>()?;
    assert_eq!(
        read_by,
        ["trial-A.r1v1", "trial-B.r1v1", "trial-C.r1v1"],
        "{reads}"
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(
            &json!({"A":["trial-A.r1v1","trial-A.r1w1"],"B":["trial-B.r1v1","trial-B.r1w1"],
                     "C":["trial-C.r1w1"]})
        )
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for (session, why) in [
        ("trial-A.r1v1", "has an input read that ended unmapped"),
        ("trial-B.r1v1", "has an input read that ended searched"),
    ] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: {session} {why}; what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    Ok(())
}
