//! Which of a run's directories the trial reads as sessions: a round's worker, review,
//! cross-thread chunk and cite gate, and never the runner's own directory for a call. The rig and
//! its helpers come from the parent module.

use super::*;

/// The runner makes a directory for each of its calls, `<execution>` or `<execution>.a<N>`,
/// holding only its `.started` stamp (`run-cycle.sh`). That directory is no session: it is in
/// neither `reads.tsv` nor `reads_unknown`. A worker session with no events is still UNKNOWN.
#[test]
fn thread_trial_reads_no_runner_call_directory() -> Result<()> {
    let rig = Rig::new()?;
    std::fs::write(rig.root.join("call-directories"), "")?;
    std::fs::write(rig.root.join("eventless-worker"), "")?;
    let out = rig.run(false, false)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let unknown = rig.json("summary.json")?;
    let unknown = unknown
        .pointer("/reads_unknown")
        .context("no reads_unknown")?;
    let mut sessions = Vec::new();
    for run in ["A", "B", "C"] {
        for session in unknown
            .get(run)
            .and_then(Value::as_array)
            .with_context(|| format!("no reads_unknown for {run}"))?
        {
            sessions.push(session.as_str().context("a session that is not a name")?);
        }
    }
    let calls: Vec<&&str> = sessions
        .iter()
        .filter(|session| !session.contains(".r"))
        .collect();
    assert!(
        calls.is_empty(),
        "call directories in reads_unknown: {unknown}"
    );
    assert!(sessions.contains(&"trial-B.r2w1"), "{unknown}");
    let reads = std::fs::read_to_string(rig.root.join("out/reads.tsv"))?;
    let rows: Vec<&str> = reads
        .lines()
        .skip(1)
        .filter(|line| {
            line.split('\t')
                .nth(1)
                .is_some_and(|session| !session.contains(".r"))
        })
        .collect();
    assert!(rows.is_empty(), "{reads}");
    let stderr = String::from_utf8_lossy(&out.stderr);
    for run in ["A", "B", "C"] {
        assert!(
            !stderr.contains(&format!("thread-trial: reads: trial-{run} ")),
            "{stderr}"
        );
    }
    assert!(
        stderr.contains("thread-trial: reads: trial-B.r2w1 has no events; what it read is UNKNOWN"),
        "{stderr}"
    );
    Ok(())
}

/// The names whose reads the trial reports are a round's sessions of the run, in any attempt:
/// workers, reviews, cross-thread chunks and cite gates, fresh sessions included. The runner's
/// call directories, a windows session's retry, a pass's chunks and another run's sessions are
/// not, though `session_name` in `contract.jq` takes the first three.
#[test]
fn the_reads_program_reads_only_a_runs_round_sessions() -> Result<()> {
    let taken = [
        "trial-A.r1w1",
        "trial-A.a2.r3w12",
        "trial-A.r1v1",
        "trial-A.a1.r2v10",
        "trial-A.r1x",
        "trial-A.r1xr",
        "trial-A.r2x2",
        "trial-A.r2x12r",
        "trial-A.r1g",
        "trial-A.a3.r1gr",
    ];
    let refused = [
        "trial-A",
        "trial-A.a1",
        "trial-A-retry",
        "trial-A.c1",
        "trial-A.c1r",
        "trial-B.r1w1",
        "trial-AB.r1w1",
        "trial-A.r1w1x",
    ];
    let names: Vec<&str> = taken.iter().chain(&refused).copied().collect();
    let out = Command::new("jq")
        .args(["-nc", "-L"])
        .arg(repo().join("runner/lib"))
        .args(["--argjson", "names"])
        .arg(serde_json::to_string(&names)?)
        .arg(
            r#"include "contract"; include "reads"; [$names[] | {name: ., contract: session_name("trial-A"), read: read_session("trial-A")}]"#,
        )
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Vec<Value> = serde_json::from_slice(&out.stdout)?;
    let read: Vec<(&str, bool)> = rows
        .iter()
        .filter_map(|row| Some((row.get("name")?.as_str()?, row.get("read")?.as_bool()?)))
        .collect();
    let expected: Vec<(&str, bool)> = taken
        .iter()
        .map(|name| (*name, true))
        .chain(refused.iter().map(|name| (*name, false)))
        .collect();
    assert_eq!(read, expected);
    // The call directories, the retry and the chunks are names contract.jq takes: the read
    // loop's own test is what leaves them out.
    let contract: Vec<bool> = rows
        .iter()
        .skip(taken.len())
        .take(5)
        .map(|row| row.get("contract") == Some(&json!(true)))
        .collect();
    assert_eq!(contract, [true; 5]);
    Ok(())
}
