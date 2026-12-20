//! How each chunk of a pass ends and what the pass exits with: every chunk run, the completion
//! report, the time limit, a refusal or a model error and its fresh session, a status file that
//! holds no number, another run's sweep, and the chunk results the thread report leaves out.

use std::process::Command;

use anyhow::{ensure, Result};
use serde_json::{json, Value};

use crate::fixtures::{remove_scratch, scratch, script_function};
use crate::job_log::field_at as at;
use crate::outcome::{
    ended_on_a_model_error, finished, refused, stopped_after_a_tool_call, FRESH_SESSION,
    MODEL_ERROR, TIME_LIMIT,
};
use crate::pass_fixtures::{
    ensure_failed_saying, ensure_succeeded, moved_marker, names, record_hash, report,
    separate_records, PassRig, PassVerdict, EXECUTION,
};
use crate::policy::pass_complete_line;

/// Each chunk session of a maintenance pass is given the windows-mode stop threshold,
/// `SESSION_STOP_MINUTES`, 25 minutes, under which `ctx_resolve`'s parts are refused. Its control:
/// a chunk given another, or none, fails the check.
#[test]
fn each_pass_chunk_is_given_its_stop_threshold() -> Result<()> {
    let rig = PassRig::new("pass-stop-threshold", "waiting-on", &separate_records(2))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "every chunk ended with its report")?;
    let stops = rig.text("stops");
    let mut given: Vec<&str> = stops.lines().collect();
    given.sort_unstable();
    ensure!(
        given == [format!("{EXECUTION}.c1 25"), format!("{EXECUTION}.c2 25")],
        "the pass's chunks were not each given 25 minutes as their stop threshold: {given:?}"
    );
    Ok(())
}

/// A pass runs every chunk, as many at once as `CTX_INGEST_WORKERS` allows, logs how many open
/// records it has in how many chunks and how each chunk ended, leaves each chunk's records file
/// and result, and exits 0 only when every chunk completed: a chunk that ends without its
/// completion report fails the pass, and the other chunks still run.
#[test]
fn a_pass_runs_every_chunk_and_fails_when_one_does_not_finish() -> Result<()> {
    let rig = PassRig::new("pass-every-chunk", "waiting-on", &separate_records(3))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "every chunk ended with its report")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c3"]),
        "the pass did not start one session for each chunk: {:?}",
        verdict.starts
    );
    ensure!(
        verdict
            .lines_saying("waiting-on: 3 open record(s) in 3 chunk(s)")
            .len()
            == 1,
        "the pass did not log its records and chunks: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    for k in 1..=3 {
        ensure!(
            verdict
                .lines_saying(&format!("waiting-on: chunk {k} complete"))
                .len()
                == 1,
            "chunk {k}'s end is not logged: {}{}",
            verdict.stdout,
            verdict.stderr
        );
        let records = rig.session_file(&format!("{EXECUTION}.c{k}.records.json"))?;
        let path = format!("questions/q{k}.md");
        ensure!(
            records
                == json!({"pass": "waiting-on", "records": [{"path": path, "sha256": record_hash(&path)}]}),
            "chunk {k}'s records file is {records}"
        );
        let result = rig.session_file(&format!("{EXECUTION}.c{k}.result.json"))?;
        ensure!(
            at(&result, "/kind") == "chunk"
                && at(&result, "/records") == &json!([path])
                && at(&result, "/session") == &json!(format!("{EXECUTION}.c{k}"))
                && at(&result, "/status") == 0,
            "chunk {k}'s result is {result}"
        );
    }

    let rig = PassRig::new("pass-one-chunk-fails", "waiting-on", &separate_records(3))?;
    rig.session("c2", 0, &finished(&report(None)))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure!(
        !verdict.status.success() && verdict.starts == names(&["c1", "c2", "c3"]),
        "a pass one of whose chunks did not finish exited {} after {:?}: {}",
        verdict.status,
        verdict.starts,
        verdict.stderr
    );
    ensure!(
        verdict.lines_saying("waiting-on: chunk 2 failed").len() == 1
            && verdict.lines_saying("chunk 1 complete").len() == 1
            && verdict.lines_saying("chunk 3 complete").len() == 1,
        "the chunks' ends are not logged as they ended: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

/// A pass whose open records cannot be read fails with the read's own status and starts no
/// session; a tree with no open record has nothing to do and exits 0.
#[test]
fn a_pass_that_cannot_list_the_open_records_starts_no_session() -> Result<()> {
    let rig = PassRig::new("pass-open-fails", "waiting-on", &separate_records(2))?;
    std::fs::write(rig.root.join("open-fails"), "")?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.status.code() == Some(4) && verdict.starts.is_empty(),
        "a failed open read exited {} after {:?}: {}",
        verdict.status,
        verdict.starts,
        verdict.stderr
    );

    let rig = PassRig::new("pass-nothing-open", "waiting-on", &[])?;
    let verdict = rig.run("waiting-on", None)?;
    ensure_succeeded(&verdict, "no record is open")?;
    ensure!(
        verdict.starts.is_empty()
            && verdict
                .lines_saying("waiting-on: 0 open record(s) in 0 chunk(s)")
                .len()
                == 1,
        "a pass with no open record started {:?}: {}",
        verdict.starts,
        verdict.stderr
    );
    Ok(())
}

/// A chunk is done when its last message is its report and the report ends with the pass's
/// completion line, the line its prompt tells it to end with; a report with no such line, or with
/// more after it, is a chunk that did not get to its end. Markdown emphasis around the line is
/// still the line.
#[test]
fn a_maintenance_pass_must_end_with_its_completion_report() -> Result<()> {
    let complete = pass_complete_line("waiting-on")?;
    for (events, what) in [
        (
            finished(&report(Some(&complete))),
            "the pass ended with its completion report",
        ),
        (
            finished(&report(Some(&format!("**{complete}**")))),
            "the pass ended with its completion line in bold",
        ),
    ] {
        let rig = PassRig::new("pass-report", "waiting-on", &separate_records(1))?;
        rig.session("c1", 0, &events)?;
        ensure_succeeded(&rig.run("waiting-on", None)?, what)?;
    }

    for (events, what) in [
        (
            finished(&report(None)),
            "the pass's report has no completion line",
        ),
        (
            finished(&format!(
                "{}\nNext I will run ctx sweep.",
                report(Some(&complete))
            )),
            "the pass's report goes on past its completion line",
        ),
    ] {
        let rig = PassRig::new("pass-no-report", "waiting-on", &separate_records(1))?;
        rig.session("c1", 0, &events)?;
        ensure_failed_saying(&rig.run("waiting-on", None)?, "completion report", what)?;
    }
    Ok(())
}

/// The time limit fails a chunk as it fails a cycle, with the same one line. A chunk of one
/// record it stopped is not run again: it has no halves to run, and it was not refused.
#[test]
fn a_maintenance_pass_its_time_limit_stopped_fails() -> Result<()> {
    let rig = PassRig::new("pass-time-limit", "waiting-on", &separate_records(1))?;
    rig.session("c1", 0, &stopped_after_a_tool_call())?;
    let verdict = rig.run("waiting-on", None)?;
    ensure_failed_saying(
        &verdict,
        TIME_LIMIT,
        "omp exited 0 after its time limit stopped the chunk after a tool call",
    )?;
    ensure!(
        verdict.starts == names(&["c1"]),
        "the runner gave a fresh session to a chunk its time limit stopped: {:?}",
        verdict.starts
    );
    Ok(())
}

/// The records of a chunk its time limit stopped run again once, in a later round of the same
/// pass, as two chunks of half its records each, `.c<K>a` with the first half of its listed
/// order and `.c<K>b` with the rest, and the pass says so in one line. When both halves end with
/// their reports, the chunk is complete and so is the pass.
#[test]
fn a_chunk_its_time_limit_stopped_runs_again_as_two_halves() -> Result<()> {
    let rig = PassRig::new("pass-halves", "waiting-on", &separate_records(5))?;
    rig.session("c1", 0, &stopped_after_a_tool_call())?;
    let verdict = rig.run("waiting-on", Some(5))?;
    ensure!(
        verdict.status.success() && verdict.starts == names(&["c1", "c1a", "c1b"]),
        "the chunk its time limit stopped did not run again as two halves that completed ({}, \
         {:?}): {}{}",
        verdict.status,
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );
    ensure!(
        verdict.lines_saying("ran out of time")
            == ["run-cycle: waiting-on: chunk 1 ran out of time; its 5 records run again as two chunks"]
            && verdict.lines_saying("waiting-on: chunk 1 complete").len() == 1,
        "the halves are not said in one line, or the chunk is not complete once: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    let paths = |ns: &[usize]| -> Value {
        json!(ns
            .iter()
            .map(|n| format!("questions/q{n}.md"))
            .collect::<Vec<_>>())
    };
    for (half, expected) in [("c1a", paths(&[1, 2, 3])), ("c1b", paths(&[4, 5]))] {
        let records = rig.session_file(&format!("{EXECUTION}.{half}.records.json"))?;
        let listed = json!(records
            .pointer("/records")
            .and_then(Value::as_array)
            .map(|records| records
                .iter()
                .map(|r| r["path"].clone())
                .collect::<Vec<_>>())
            .unwrap_or_default());
        ensure!(
            listed == expected,
            "{half} does not list {expected}: {records}"
        );
        let result = rig.session_file(&format!("{EXECUTION}.{half}.result.json"))?;
        ensure!(
            at(&result, "/kind") == "chunk" && at(&result, "/records") == &expected,
            "{half}'s result is {result}"
        );
    }
    Ok(())
}

/// A half is not run again: a half its time limit stopped is not split again, and a half the
/// model refused, or a model error ended, gets no fresh session, so the pass exits 1.
#[test]
fn a_half_chunk_that_does_not_finish_fails_the_pass() -> Result<()> {
    for (half, status, events, what) in [
        (
            "c1a",
            0,
            stopped_after_a_tool_call(),
            "its time limit stopped a half",
        ),
        ("c1b", 1, refused(), "the model refused a half"),
        (
            "c1a",
            1,
            ended_on_a_model_error(Some(503)),
            "a model error ended a half",
        ),
    ] {
        let rig = PassRig::new("pass-half-fails", "waiting-on", &separate_records(4))?;
        rig.session("c1", 0, &stopped_after_a_tool_call())?;
        rig.session(half, status, &events)?;
        let verdict = rig.run("waiting-on", Some(4))?;
        ensure!(
            verdict.status.code() == Some(1)
                && verdict.starts == names(&["c1", "c1a", "c1b"])
                && verdict.lines_saying("waiting-on: chunk 1 failed").len() == 1
                && verdict.lines_saying("chunk 1 complete").is_empty(),
            "{what}, yet the pass exited {} after {:?}: {}{}",
            verdict.status,
            verdict.starts,
            verdict.stdout,
            verdict.stderr
        );
    }
    Ok(())
}

/// A termination signal stops the pass with one line that says so, also when it comes in the
/// last round, after which no chunk would have started anyway.
#[test]
fn a_termination_is_said_once_in_whichever_round_it_comes() -> Result<()> {
    for (count, what) in [(2, "the last round"), (3, "a round before the last")] {
        let rig = PassRig::new("pass-terminated", "waiting-on", &separate_records(count))?;
        rig.terminate_during("c2")?;
        let verdict = rig.run("waiting-on", Some(1))?;
        ensure!(
            verdict.status.code() == Some(1)
                && verdict.starts == names(&["c1", "c2"])
                && verdict.lines_saying("termination signal").len() == 1,
            "a termination in {what} was not said once, or a chunk started after it ({}, {:?}): \
             {}{}",
            verdict.status,
            verdict.starts,
            verdict.stdout,
            verdict.stderr
        );
    }
    Ok(())
}

/// When several chunks of a round fail, each chunk's `failed` line comes right after the line
/// that says why, so each reason can be told whose it is.
#[test]
fn each_failed_chunk_is_named_right_after_its_reason() -> Result<()> {
    let rig = PassRig::new("pass-two-fail", "waiting-on", &separate_records(2))?;
    rig.session("c1", 0, &finished(&report(None)))?;
    rig.session("c2", 0, &finished(&report(None)))?;
    let verdict = rig.run("waiting-on", Some(1))?;
    let lines: Vec<&str> = verdict
        .stderr
        .lines()
        .filter(|line| line.starts_with("run-cycle: "))
        .collect();
    let reasons: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.contains("completion report"))
        .map(|(index, _)| index)
        .collect();
    let failed = |k: usize| {
        lines
            .iter()
            .position(|line| *line == format!("run-cycle: waiting-on: chunk {k} failed"))
    };
    ensure!(
        !verdict.status.success()
            && reasons.len() == 2
            && failed(1) == reasons.first().map(|index| index + 1)
            && failed(2) == reasons.get(1).map(|index| index + 1),
        "each chunk's failed line does not follow its reason: {lines:#?}"
    );
    Ok(())
}

/// A refused chunk gets one fresh session, as a refused cycle does: a pass moves no marker, so
/// running a chunk again is safe. The fresh session is judged like the first, and the marker is
/// read after its round too: a chunk that ends with its report completes; a second refusal, a
/// report-less end or a moved marker fails the pass. A chunk whose first session moved the marker
/// gets no fresh session.
#[test]
fn a_refused_maintenance_pass_gets_one_fresh_session_judged_like_the_first() -> Result<()> {
    let refused = refused();
    let first_refused_then = |label: &str, events: &str| -> Result<PassVerdict> {
        let rig = PassRig::new(label, "waiting-on", &separate_records(1))?;
        rig.session("c1", 1, &refused)?;
        rig.session("c1r", 0, events)?;
        rig.run("waiting-on", None)
    };

    let complete = pass_complete_line("waiting-on")?;
    let verdict = first_refused_then("pass-refused-done", &finished(&report(Some(&complete))))?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_succeeded(
        &verdict,
        "the refused chunk's fresh session ended with its report",
    )?;
    ensure!(
        verdict.lines_saying("model refusal").len() == 1
            && verdict.lines_saying(FRESH_SESSION).len() == 1,
        "the refusal and the fresh session are not one line: {}{}",
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-refused-twice", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.session("c1r", 1, &refused)?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]) && verdict.status.code() == Some(1),
        "a chunk refused twice did not fail with status 1 after two sessions ({:?}, {}): {}",
        verdict.starts,
        verdict.status,
        verdict.stderr
    );

    let verdict = first_refused_then("pass-refused-no-report", &finished(&report(None)))?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "completion report",
        "the refused chunk's fresh session ended without its report",
    )?;

    let rig = PassRig::new("pass-refused-moved", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.marker_after(
        "c1r",
        &moved_marker(Some("agent@example.com (pass-test.c1r)")),
    )?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a refused chunk did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused chunk's fresh session moved the marker",
    )?;

    let rig = PassRig::new("pass-moved-refused", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &refused)?;
    rig.marker_after(
        "c1",
        &moved_marker(Some("agent@example.com (pass-test.c1)")),
    )?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1"]),
        "the runner gave a fresh session to a refused chunk that had moved the marker: {:?}",
        verdict.starts
    );
    ensure_failed_saying(
        &verdict,
        "moved the marker",
        "the refused chunk's first session moved the marker",
    )
}

/// A chunk a model error ended gets one fresh session, as a refused chunk does, with one line
/// naming the error's class and status and none of its prose; the fresh session is judged like
/// the first.
#[test]
fn a_maintenance_pass_that_ended_on_a_model_error_gets_one_fresh_session() -> Result<()> {
    let rig = PassRig::new("pass-model-error", "waiting-on", &separate_records(1))?;
    rig.session("c1", 1, &ended_on_a_model_error(Some(503)))?;
    let verdict = rig.run("waiting-on", None)?;
    ensure!(
        verdict.starts == names(&["c1", "c1r"]),
        "a chunk a model error ended did not get its fresh session: {:?}",
        verdict.starts
    );
    ensure_succeeded(
        &verdict,
        "the fresh session of a chunk a model error ended finished with its report",
    )?;
    let lines = verdict.lines_saying(MODEL_ERROR);
    ensure!(
        lines.len() == 1
            && lines.iter().all(|line| line.contains(FRESH_SESSION)
                && line.contains("(errorClass server_error, errorStatus 503)"))
            && !verdict.stdout.contains("SECRET")
            && !verdict.stderr.contains("SECRET"),
        "the model error is not one line naming its class and status and starting a fresh \
         session, or the runner repeated its prose: {}{}",
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}

/// A pass's chunk results lie beside the thread workers' on the share, and `thread-report.sh`
/// read over the whole directory reports threads: a chunk's result, which names records, adds no
/// row and no cost to its total, and one with no cost does not fail it.
#[test]
fn the_thread_report_leaves_out_a_passs_chunk_results() -> Result<()> {
    let dir = scratch("thread-report-chunks")?;
    let write = |name: &str, result: &Value| -> Result<()> {
        std::fs::write(dir.join(format!("{name}.result.json")), result.to_string())?;
        Ok(())
    };
    let outcome = (|| -> Result<std::process::Output> {
        write(
            "trial-A.r1w1",
            &json!({"session": "trial-A.r1w1", "threads": ["A"], "done": [], "cost": 0.42, "started": 100, "ended": 160, "turns": 2}),
        )?;
        write(
            "pass-1.c1",
            &json!({"session": "pass-1.c1", "kind": "chunk", "threads": [], "records": ["questions/q1.md"], "done": [], "cost": 2.0, "started": 100, "ended": 400, "turns": 9}),
        )?;
        write(
            "pass-1.c2",
            &json!({"session": "pass-1.c2", "kind": "chunk", "threads": [], "records": ["questions/q2.md"], "done": [], "cost": null, "started": 100, "ended": 400, "turns": 0}),
        )?;
        Ok(Command::new("sh")
            .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
            .arg(&dir)
            .output()?)
    })();
    remove_scratch(&dir)?;
    let out = outcome?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = String::from_utf8(out.stdout)?;
    ensure!(
        rows.lines().collect::<Vec<_>>()
            == vec![
                "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
                "A\ttrial-A.r1w1\tnot-done\t0.42\t60\t2",
                "total\t\t\t0.42\t60\t2",
            ],
        "the report counted a chunk's result: {rows}"
    );
    Ok(())
}

/// A chunk's result keeps the fields its pass gives it and has a cost only when every model turn
/// of its session reports one: their sum, 0 among them; one turn without usage leaves it null.
#[test]
fn a_chunk_result_has_a_cost_only_when_every_turn_reports_one() -> Result<()> {
    let write_session_result = script_function("write_session_result")?;
    for (costs, expected) in [
        (vec![Some(1.25), Some(2.5)], Some(3.75)),
        (vec![Some(1.25), None], None),
        (vec![None, None], None),
        (vec![Some(0.0), Some(0.0)], Some(0.0)),
    ] {
        let root = scratch("chunk-result-cost")?;
        let outcome = (|| -> Result<Value> {
            std::fs::create_dir(root.join("pass-1.c1"))?;
            std::fs::write(root.join("pass-1.c1/.started"), "true")?;
            std::fs::write(root.join("pass-1.c1.ended"), "123")?;
            let events = costs
                .iter()
                .map(|cost| {
                    let message = json!({"role":"assistant","content":[],
                        "usage":cost.map(|cost|json!({"cost":{"total":cost}}))});
                    json!({"type":"message_end","message":message}).to_string()
                })
                .collect::<Vec<_>>()
                .join("\n");
            std::fs::write(root.join("pass-1.c1.events.json"), format!("{events}\n"))?;
            let out = Command::new("sh")
                .arg("-c")
                .arg(format!(
                    "set -eu\nchown() {{ :; }}\n{write_session_result}\n\
                     write_session_result \"$1/pass-1.c1\" chunk 0 '{{\"records\":[\"questions/q1.md\"]}}'"
                ))
                .arg("sh")
                .arg(&root)
                .output()?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            Ok(serde_json::from_slice(&std::fs::read(
                root.join("pass-1.c1.result.json"),
            )?)?)
        })();
        remove_scratch(&root)?;
        let result = outcome?;
        let cost = result.get("cost");
        let cost_matches = match expected {
            Some(sum) => cost.and_then(Value::as_f64) == Some(sum),
            None => cost.is_some_and(Value::is_null),
        };
        ensure!(
            cost_matches
                && result.get("kind") == Some(&json!("chunk"))
                && result.get("records") == Some(&json!(["questions/q1.md"]))
                && result.get("turns") == Some(&json!(costs.len())),
            "costs {costs:?}: {result}"
        );
    }
    Ok(())
}

/// A chunk session whose status file holds no number, as a write of it that failed partway
/// leaves it, counts as a failure, status 1, whatever its last message says: the pass fails, and
/// the runner neither reads the text as a status nor stops on it.
#[test]
fn a_chunk_whose_status_file_holds_no_number_fails_with_status_1() -> Result<()> {
    for written in ["", "garbage\n"] {
        let rig = PassRig::new("pass-status-garbage", "waiting-on", &separate_records(1))?;
        std::fs::write(rig.root.join("status-c1"), written)?;
        let verdict = rig.run("waiting-on", None)?;
        ensure!(
            verdict.status.code() == Some(1)
                && verdict.starts == names(&["c1"])
                && !verdict.stderr.contains("Illegal number")
                && !verdict.stderr.contains("integer expression"),
            "status file {written:?}: exit {}, sessions {:?}: {}{}",
            verdict.status,
            verdict.starts,
            verdict.stdout,
            verdict.stderr
        );
    }
    Ok(())
}

/// Another run's start-up sweep seals a transcript directory whose start stamp is older than a
/// session's time limit, which a chunk that ended early in a long round can reach while the round
/// still waits for its later chunks (a revisit round reads each chunk's context before it starts
/// it). Each chunk is waited for and judged as soon as it ends, in start order, and sealed then,
/// so a sweep while the round waits for a later chunk finds nothing left to take: a chunk that
/// finished is judged finished, and a refused one still gets its fresh session.
#[test]
fn a_chunk_another_run_seals_while_its_round_waits_is_judged_as_it_ended() -> Result<()> {
    let rig = PassRig::new("pass-sweep-finished", "waiting-on", &separate_records(2))?;
    rig.sweep_while_waiting("c2", "c1")?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "the first chunk finished before the sweep")?;
    ensure!(
        verdict.starts == names(&["c1", "c2"])
            && verdict.lines_saying("waiting-on: chunk 1 complete").len() == 1,
        "a finished chunk the sweep sealed was not judged finished ({:?}): {}{}",
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );

    let rig = PassRig::new("pass-sweep-refused", "waiting-on", &separate_records(2))?;
    rig.session("c1", 1, &refused())?;
    rig.sweep_while_waiting("c2", "c1")?;
    let verdict = rig.run("waiting-on", Some(1))?;
    ensure_succeeded(&verdict, "the refused first chunk's fresh session finished")?;
    ensure!(
        verdict.starts == names(&["c1", "c2", "c1r"])
            && verdict.lines_saying("model refusal").len() == 1,
        "a refused chunk the sweep sealed lost its fresh session ({:?}): {}{}",
        verdict.starts,
        verdict.stdout,
        verdict.stderr
    );
    Ok(())
}
