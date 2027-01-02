//! thread-report.sh, the per-thread cost report of a thread run: which lines of a job log
//! it reads, how it sums each thread's cost, wall time and turns, and how it fails on a
//! missing cost or a log with no thread's line.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Result};
use serde_json::json;

use crate::fixtures::{remove_scratch, repo, scratch};

fn report(log: &Path) -> Result<Output> {
    Ok(Command::new("sh")
        .arg(repo().join("runner/thread-report.sh"))
        .arg(log)
        .arg("trial-A")
        .output()?)
}

/// A thread-mode job log: the runner's own lines, the `message_end` and `extract_end` lines
/// `ctx extract` printed for execution `trial-A` (thread `A` twice called, thread `B` skipped,
/// thread `C` filtered, and thread `D` called once, a call that failed with a 429), a windows
/// session's turn, which names no thread, a line of execution `trial-AB`, whose name `trial-A`
/// begins, and a line of thread `A` that names no session.
fn job_log(cost_of_a: serde_json::Value) -> String {
    let turn =
        |session: &str, thread: Option<&str>, cost: serde_json::Value, stop: &str, ms: u64| {
            let mut line = json!({"type":"message_end","session":session,"cost":cost,
            "usage":{"input":1000,"cacheRead":0,"cacheWrite":0,"output":10},
            "message":{"role":"assistant","stopReason":stop},"tool_calls":0,"duration_ms":ms});
            if let (Some(object), Some(key)) = (line.as_object_mut(), thread) {
                object.insert("thread".to_owned(), json!(key));
            }
            line.to_string()
        };
    [
        "run-cycle: the server answered a read in 1s".to_owned(),
        turn("trial-A.t1", Some("A"), cost_of_a, "toolUse", 30000),
        turn("trial-A.t1", Some("A"), json!(0.25), "toolUse", 10000),
        json!({"type":"extract_end","thread":"A","covered_through":"20261127T020000Z-0000"}).to_string(),
        "ctx extract: A written calls 2 cost 0.75 seconds 40 puts 2 extractor x covered_through 20261127T020000Z-0000".to_owned(),
        turn("trial-A.a1.t2", Some("B"), json!(0), "skipped", 500),
        turn("trial-A.a1.t3", Some("C"), json!(0), "filtered", 1500),
        json!({"type":"message_end","session":"trial-A.t4","thread":"D","cost":0,
            "usage":{"input":0,"cacheRead":0,"cacheWrite":0,"output":0},
            "message":{"role":"assistant","stopReason":"error","errorStatus":429},
            "tool_calls":0,"duration_ms":6000})
        .to_string(),
        turn("trial-A", None, json!(4), "stop", 9000),
        turn("trial-AB.t1", Some("wrong"), json!(9), "toolUse", 9000),
        json!({"type":"message_end","thread":"A","cost":5,"message":{"role":"assistant","stopReason":"toolUse"},"duration_ms":9000}).to_string(),
    ]
    .join("\n")
        + "\n"
}

/// thread-report.sh over a job log gives each thread of the execution the sum of its
/// `message_end` lines' cost and `duration_ms`, counts as turns only the lines of a model call,
/// a call that failed among them, and says which threads made none; it reads no line of another
/// execution, no turn that names no thread and no line that names no session.
#[test]
fn thread_report_gives_each_thread_of_a_job_log_its_lines_cost_seconds_and_turns() -> Result<()> {
    let dir = scratch("thread-report-lines")?;
    let log = dir.join("job.log");
    std::fs::write(&log, job_log(json!(0.5)))?;
    let out = report(&log)?;
    remove_scratch(&dir)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)?.lines().collect::<Vec<_>>(),
        [
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "A\ttrial-A.t1\tcalled\t0.75\t40\t2",
            "B\ttrial-A.a1.t2\tskipped\t0\t0.5\t0",
            "C\ttrial-A.a1.t3\tfiltered\t0\t1.5\t0",
            "D\ttrial-A.t4\tcalled\t0\t6\t1",
            "total\t\t\t0.75\t48\t3"
        ]
    );
    Ok(())
}

/// A `message_end` line whose cost is not a number makes its thread's cost unknown, and one with
/// no `duration_ms` its seconds: the report fails naming the thread, never a zero; a log with no
/// thread's line is no report of zero cost either.
#[test]
fn thread_report_of_a_job_log_fails_on_a_line_with_no_cost_and_on_no_line() -> Result<()> {
    let dir = scratch("thread-report-lines-no-cost")?;
    let log = dir.join("job.log");
    std::fs::write(&log, job_log(json!(null)))?;
    let missing = report(&log)?;
    std::fs::write(
        &log,
        format!(
            "{}\n",
            json!({"type":"message_end","session":"trial-A.t1","thread":"A","cost":0.5,
                "message":{"role":"assistant","stopReason":"toolUse"}})
        ),
    )?;
    let no_seconds = report(&log)?;
    std::fs::write(&log, "run-cycle: nothing to ingest\n")?;
    let empty = report(&log)?;
    remove_scratch(&dir)?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&missing.stderr).contains("no cost for thread A"),
        "{}",
        String::from_utf8_lossy(&missing.stderr)
    );
    assert_eq!(no_seconds.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&no_seconds.stderr).contains("no duration_ms for thread A"),
        "{}",
        String::from_utf8_lossy(&no_seconds.stderr)
    );
    assert_eq!(empty.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&empty.stderr).contains("no message_end lines"));
    Ok(())
}

/// thread-report.sh reads a job log and has no mode that reads a directory of session results:
/// given a directory holding a session's result, it refuses and prints no report.
#[test]
fn thread_report_reads_no_directory_of_session_results() -> Result<()> {
    let dir = scratch("thread-report-directory")?;
    std::fs::write(
        dir.join("trial-A.result.json"),
        json!({"session":"trial-A","threads":["A"],"cost":1,"started":0,"ended":1,"turns":1})
            .to_string(),
    )?;
    let out = report(&dir)?;
    remove_scratch(&dir)?;
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot read"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}
