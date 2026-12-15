//! Resolves the trial cannot read as a read: each makes its session UNKNOWN, never clean. The rig
//! and its helpers come from the parent module.

use super::*;

/// Three resolves this program cannot read, each with the result it ends with: in round 0 one
/// the read tool refused as too long, one refused before it ran and one that never ended; in
/// round 1 one whose answer omp cut out of the middle, a JSON answer that is no JSON, and the
/// real text answer of a resolve that exited 1.
fn unreadable_resolves(rig: &Rig, round: u8) -> Result<[(&'static str, String); 3]> {
    let pointers = json!({"pointers": ["echo:C0EXAMPLE01/reply"]});
    if round == 0 {
        return Ok([
            (
                "too-long",
                read_call(
                    "read-1",
                    "ctx_resolve",
                    &pointers,
                    Some((
                        "answer too long: 300000 bytes",
                        json!({"exitCode": 0, "bytes": 300_000, "tooLong": true}),
                        true,
                    )),
                ),
            ),
            (
                "error",
                read_call(
                    "read-1",
                    "bash",
                    &json!({"command": "ctx resolve echo:C0EXAMPLE01/reply"}),
                    Some(("Tool \"bash\" requires approval", json!({}), true)),
                ),
            ),
            (
                "unfinished",
                read_call("read-1", "ctx_resolve", &pointers, None),
            ),
        ]);
    }
    let text = real_answer(
        rig,
        &["resolve", "echo:C0EXAMPLE01/reply", "echo:C0EXAMPLE01/999"],
    )?;
    ensure!(
        text.status.code() == Some(1),
        "{}",
        String::from_utf8_lossy(&text.stderr)
    );
    let middle = json!({"meta": {"truncation": {"direction": "middle", "truncatedBy": "bytes",
            "totalLines": 80, "totalBytes": 4096, "outputLines": 41, "outputBytes": 2048,
            "headRange": {"start": 1, "end": 20}, "tailRange": {"start": 61, "end": 80},
            "elidedLines": 40, "elidedBytes": 2048, "artifactId": "0"}}});
    Ok([
        (
            "cut",
            read_call(
                "read-1",
                "bash",
                &json!({"command": "ctx resolve echo:C0EXAMPLE01/reply echo:C0EXAMPLE01/old"}),
                Some((
                    "echo:C0EXAMPLE01/reply\nSettled source\n[…40 ln elided…]\nOld source",
                    middle,
                    false,
                )),
            ),
        ),
        (
            "unparsed",
            read_call(
                "read-1",
                "bash",
                &json!({"command": "ctx --json resolve echo:C0EXAMPLE01/reply"}),
                Some((
                    "echo:C0EXAMPLE01/reply not json",
                    json!({"exitCode": 0}),
                    false,
                )),
            ),
        ),
        (
            "exit-1",
            bash_answer(
                "read-1",
                "ctx resolve echo:C0EXAMPLE01/reply echo:C0EXAMPLE01/999",
                &text,
            ),
        ),
    ])
}

/// A session whose resolve this program cannot read is UNKNOWN, never clean, though it has a
/// resolve row (`unreadable_resolves`). Each run's one worker holds one of them.
#[test]
fn thread_trial_marks_a_session_unknown_for_a_resolve_it_cannot_read() -> Result<()> {
    for round in 0..2 {
        let rig = Rig::new()?;
        let cases = unreadable_resolves(&rig, round)?;
        for (run, (_, events)) in ["A", "B", "C"].iter().zip(&cases) {
            std::fs::write(rig.root.join(format!("read-events-trial-{run}")), events)?;
        }
        let out = rig.run(false, false)?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            rig.json("summary.json")?.pointer("/reads_unknown"),
            Some(&json!({"A":["trial-A.r1w1"],"B":["trial-B.r1w1"],"C":["trial-C.r1w1"]})),
            "round {round}"
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        for (run, (result, _)) in ["A", "B", "C"].iter().zip(&cases) {
            assert!(
                    stderr.contains(&format!(
                        "thread-trial: reads: trial-{run}.r1w1 has a resolve that ended {result}; what it read is UNKNOWN"
                    )),
                    "{stderr}"
                );
        }
    }
    Ok(())
}

/// A text read whose answer names none of the pointers it asked for read nothing the trial can
/// see: such a resolve, and such a thread read, end `unnamed`, and their sessions are UNKNOWN,
/// never sessions that read nothing. An answer that names every pointer it asked for is a read,
/// and credits them.
#[test]
fn thread_trial_marks_a_session_unknown_for_a_text_read_that_names_nothing() -> Result<()> {
    let rig = Rig::new()?;
    for (run, command, answer) in [
        ("A", "ctx resolve echo:C0EXAMPLE01/reply", "x"),
        (
            "B",
            "ctx resolve --thread echo:C0EXAMPLE01/reply",
            "echo:C0EXAMPLE01/old Old source",
        ),
        (
            "C",
            "ctx resolve echo:C0EXAMPLE01/reply echo:C0EXAMPLE01/old",
            "echo:C0EXAMPLE01/reply Settled source\necho:C0EXAMPLE01/old Old source",
        ),
    ] {
        std::fs::write(
            rig.root.join(format!("read-events-trial-{run}")),
            bash_call("read-1", command, answer),
        )?;
    }
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        rig.json("summary.json")?.pointer("/reads_unknown"),
        Some(&json!({"A":["trial-A.r1w1"],"B":["trial-B.r1w1"],"C":[]}))
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    for run in ["A", "B"] {
        assert!(
            stderr.contains(&format!(
                "thread-trial: reads: trial-{run}.r1w1 has a resolve that ended unnamed; \
                 what it read is UNKNOWN"
            )),
            "{stderr}"
        );
    }
    let reads = std::fs::read_to_string(rig.root.join("out/c3-reads.tsv"))?;
    let read = table_row(&reads, &["C", "decisions/example.md"])?;
    assert_eq!(read.get(3), Some(&"trial-C.r1w1"), "{reads}");
    for run in ["A", "B"] {
        let row = table_row(&reads, &[run, "decisions/example.md"])?;
        assert_eq!(row.get(3), Some(&"-"), "{reads}");
        assert_eq!(row.get(4), Some(&"-"), "{reads}");
    }
    Ok(())
}
