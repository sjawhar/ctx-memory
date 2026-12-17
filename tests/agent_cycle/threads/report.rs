//! thread-report.sh, the per-thread cost report of a thread run: which session results it reads,
//! how it splits a session's cost, wall time and turns among its threads, and how it fails on a
//! missing cost or an empty population.

use std::collections::BTreeSet;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use crate::thread_fixtures::Harness;

/// thread-report.sh reads an execution's session results through the runner's pattern: the
/// sessions of its first attempt and of a later one, and no other execution's.
#[test]
fn the_thread_report_reads_every_attempt_of_its_execution() -> Result<()> {
    let h = Harness::new("thread-report-attempts")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for (session, key) in [
        ("trial-test.r1w1", "A"),
        ("trial-test.a1.r1w1", "B"),
        ("trial-test2.r1w1", "C"),
    ] {
        std::fs::write(
            dir.join(format!("{session}.result.json")),
            json!({"session":session,"kind":"worker","threads":[key],"started":100,"ended":160,"status":0,
                "done":[{"thread":key,"dispositions":[{"reason":"nothing-new","pointers":[]}]}],"cost":0.5,"turns":1})
            .to_string(),
        )?;
    }
    let out = Command::new("sh")
        .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
        .arg(&dir)
        .arg("trial-test")
        .output()?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows = String::from_utf8(out.stdout)?;
    let sessions: BTreeSet<&str> = rows
        .lines()
        .skip(1)
        .filter_map(|row| row.split('\t').nth(1))
        .filter(|session| !session.is_empty())
        .collect();
    assert_eq!(
        sessions,
        BTreeSet::from(["trial-test.a1.r1w1", "trial-test.r1w1"]),
        "{rows}"
    );
    Ok(())
}

/// A sessions directory as a share a schedule runs on holds it after about a month: 30,000 results
/// of other executions, `ctx-agent-execution-<n>.r1w1`, and one each of `ctx-agent-target` and
/// `ctx-agent-target2`, every one with thread `k`, cost 0.5, one second and one turn. Their paths
/// together pass the command-line limit for one program.
fn long_running_share(h: &Harness) -> Result<std::path::PathBuf> {
    let dir = h.root.join("agent-sessions-of-a-long-running-share");
    std::fs::create_dir(&dir)?;
    let result = |session: &str| {
        json!({"session":session,"kind":"worker","threads":["k"],"started":1,"ended":2,"status":0,
            "done":[],"cost":0.5,"turns":1})
        .to_string()
    };
    for i in 0..30_000 {
        let session = format!("ctx-agent-execution-{i}.r1w1");
        std::fs::write(dir.join(format!("{session}.result.json")), result(&session))?;
    }
    for session in ["ctx-agent-target.r1w1", "ctx-agent-target2.r1w1"] {
        std::fs::write(dir.join(format!("{session}.result.json")), result(session))?;
    }
    Ok(dir)
}

/// Runs thread-report.sh over `dir`, for `execution` when one is given.
fn thread_report(dir: &std::path::Path, execution: Option<&str>) -> Result<Output> {
    Ok(Command::new("sh")
        .arg(crate::fixtures::repo().join("runner/thread-report.sh"))
        .arg(dir)
        .args(execution)
        .output()?)
}

/// thread-report.sh reads the results of the execution it is given, however many other
/// executions' results the directory holds: a share a schedule runs on gains several a run, and
/// 30,000 of them pass the command-line limit for one jq call. An execution whose name begins
/// another's still reports only its own results.
#[test]
fn the_thread_report_reads_its_execution_among_thirty_thousand_others() -> Result<()> {
    let h = Harness::new("thread-report-scale")?;
    let dir = long_running_share(&h)?;
    let out = thread_report(&dir, Some("ctx-agent-target"))?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let rows = String::from_utf8(out.stdout)?;
    assert_eq!(
        rows.lines().collect::<Vec<_>>(),
        [
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "k\tctx-agent-target.r1w1\tnot-done\t0.5\t1\t1",
            "total\t\t\t0.5\t1\t1"
        ],
        "{rows}"
    );
    Ok(())
}

/// thread-report.sh with no execution reports every result of a directory that holds more of
/// them than one command line takes.
#[test]
fn the_thread_report_without_an_execution_reads_thirty_thousand_results() -> Result<()> {
    let h = Harness::new("thread-report-scale-all")?;
    let dir = long_running_share(&h)?;
    let out = thread_report(&dir, None)?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(out.status.success(), "{stderr}");
    let rows = String::from_utf8(out.stdout)?;
    let lines: Vec<&str> = rows.lines().collect();
    assert_eq!(lines.len(), 30_004, "header, 30,002 rows and the total");
    assert_eq!(
        lines.first().copied(),
        Some("thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns")
    );
    assert_eq!(
        lines.last().copied(),
        Some("total\t\t\t15001\t30002\t30002")
    );
    ensure!(lines.contains(&"k\tctx-agent-target.r1w1\tnot-done\t0.5\t1\t1"));
    ensure!(lines.contains(&"k\tctx-agent-execution-29999.r1w1\tnot-done\t0.5\t1\t1"));
    Ok(())
}

/// A small directory: three results, named so that byte order (`B` before `a`, `-` before `.`)
/// decides their order, a cross-thread step among them.
fn small_share(h: &Harness) -> Result<std::path::PathBuf> {
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for result in [
        json!({"session":"B.r1w1","kind":"worker","threads":["b1","b2"],"started":0,"ended":10,"status":0,
            "done":[{"thread":"b1","dispositions":[{"record":"decisions/x.md","pointers":[]}]}],"cost":1,"turns":4}),
        json!({"session":"a-b.r1w1","kind":"worker","threads":["x"],"started":5,"ended":6,"status":0,
            "done":[{"thread":"x","dispositions":[{"reason":"nothing-new","pointers":[]}]}],"cost":0.25,"turns":1}),
        json!({"session":"a.r1x","kind":"cross","threads":["y"],"started":7,"ended":10,"status":0,
            "done":[],"cost":0.5,"turns":2}),
    ] {
        let session = result
            .get("session")
            .and_then(serde_json::Value::as_str)
            .context("session")?;
        std::fs::write(
            dir.join(format!("{session}.result.json")),
            result.to_string(),
        )?;
    }
    Ok(dir)
}

/// thread-report.sh with no execution gives a small directory the report it gave before it read
/// its files through find, byte for byte: the same rows, in the shell glob's byte order.
#[test]
fn the_thread_report_without_an_execution_keeps_its_rows_and_order() -> Result<()> {
    let h = Harness::new("thread-report-small")?;
    let dir = small_share(&h)?;
    let out = thread_report(&dir, None)?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8(out.stdout)?,
        "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns\n\
         b1\tB.r1w1\twritten\t0.5\t5\t2\n\
         b2\tB.r1w1\tnot-done\t0.5\t5\t2\n\
         x\ta-b.r1w1\tnone\t0.25\t1\t1\n\
         y\ta.r1x\tcross\t0.5\t3\t2\n\
         total\t\t\t1.75\t14\t7\n"
    );
    Ok(())
}

/// thread-report.sh with no execution fails, with no report, when it cannot read one of the
/// results: a directory where a result should be, and a result that is not JSON.
#[test]
fn the_thread_report_without_an_execution_fails_on_a_result_it_cannot_read() -> Result<()> {
    for broken in ["directory", "not-json"] {
        let h = Harness::new("thread-report-unreadable")?;
        let dir = small_share(&h)?;
        let path = dir.join("zz.r1w1.result.json");
        if broken == "directory" {
            std::fs::create_dir(&path)?;
        } else {
            std::fs::write(&path, "{\"session\":")?;
        }
        let out = thread_report(&dir, None)?;
        assert_eq!(out.status.code(), Some(1), "{broken}");
        assert!(out.stdout.is_empty(), "{broken}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("could not read session results"),
            "{broken}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(())
}

/// thread-report.sh gives each thread of an execution its session's cost, wall time and turns,
/// split evenly among the threads one session worked, and a total.
#[test]
fn thread_report_gives_each_thread_its_sessions_cost_and_wall_time() -> Result<()> {
    let h = Harness::new("thread-report")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    for (name, threads, cost, ended) in [
        ("trial-A.r1w1", vec!["A"], 0.42, 160),
        ("trial-A.r1w2", vec!["B", "C"], 1.0, 200),
    ] {
        let done = threads
            .iter()
            .map(|key| json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":[]}]}))
            .collect::<Vec<_>>();
        std::fs::write(
            dir.join(format!("{name}.result.json")),
            serde_json::to_vec(
                &json!({"session":name,"threads":threads,"done":done,"cost":cost,"started":100,"ended":ended,"turns":2}),
            )?,
        )?;
    }
    let out = thread_report(&dir, Some("trial-A"))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(
        text.lines().collect::<Vec<_>>(),
        vec![
            "thread_key\tsession\toutcome\tcost_usd\twall_seconds\tturns",
            "A\ttrial-A.r1w1\twritten\t0.42\t60\t2",
            "B\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "C\ttrial-A.r1w2\twritten\t0.5\t50\t1",
            "total\t\t\t1.42\t160\t4"
        ]
    );
    Ok(())
}

/// thread-report.sh fails, naming the thread, when a session that worked it has no cost.
#[test]
fn thread_report_fails_when_a_thread_has_no_cost_line() -> Result<()> {
    let h = Harness::new("thread-report-no-cost")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["echo:C0EXAMPLE01/1"],"done":[],"cost":null,"started":100,"ended":160,"turns":0}),
        )?,
    )?;
    let out = thread_report(&dir, Some("trial-A"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("echo:C0EXAMPLE01/1"));
    Ok(())
}

/// thread-report.sh refuses a directory with no session result, rather than report a cost of 0.
#[test]
fn thread_report_refuses_an_empty_population_instead_of_reporting_zero_cost() -> Result<()> {
    let h = Harness::new("thread-report-empty")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    let out = thread_report(&dir, Some("trial-A"))?;
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("no session results"));
    Ok(())
}

/// thread-report.sh reports a session's real cost of 0 as 0, not as a missing cost.
#[test]
fn thread_report_accepts_a_real_zero_cost_without_treating_missing_cost_as_zero() -> Result<()> {
    let h = Harness::new("thread-report-zero-cost")?;
    let dir = h.root.join("sessions");
    std::fs::create_dir(&dir)?;
    std::fs::write(
        dir.join("trial-A.r1w1.result.json"),
        serde_json::to_vec(
            &json!({"session":"trial-A.r1w1","threads":["A"],"cost":0,"started":100,"ended":101,"turns":1}),
        )?,
    )?;
    let out = thread_report(&dir, Some("trial-A"))?;
    ensure!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout)?;
    assert_eq!(
        text.lines()
            .nth(1)
            .context("A row")?
            .split('\t')
            .nth(3)
            .context("A cost")?
            .parse::<f64>()?,
        0.0
    );
    Ok(())
}

/// thread-report.sh reads the results `write_session_result` writes, over 128 KiB each, with each
/// worker session's own end time, and reports a thread's cost only when every turn of its session
/// has one: a turn with no cost fails the report, naming the thread.
#[test]
fn thread_report_reads_large_runner_results_with_each_childs_end_time_and_complete_cost_only(
) -> Result<()> {
    for missing in [true, false] {
        let h = Harness::new("thread-report-runner-results")?;
        for (worker, threads, costs, ended) in [
            (
                "w1",
                vec!["A"],
                vec![Some(0.125), if missing { None } else { Some(0.375) }],
                160,
            ),
            ("w2", vec!["B", "C"], vec![Some(0.25), Some(0.75)], 200),
        ] {
            let session = format!("trial-A.r1{worker}");
            std::fs::create_dir(h.root.join(&session))?;
            h.put(&format!("{session}/.started"), &json!(true))?;
            let touched = Command::new("touch")
                .args(["-d", "@100"])
                .arg(h.root.join(format!("{session}/.started")))
                .status()?;
            ensure!(touched.success(), "could not set fixture start time");
            h.put(&format!("{session}.ended"), &json!(ended))?;
            h.put("assignment",&json!({"threads":threads.iter().map(|key|json!({"thread_key":key})).collect::<Vec<_>>()}))?;
            let proofs = (0..5000)
                .map(|n| format!("echo:C0EXAMPLE01/{n:020}"))
                .collect::<Vec<_>>();
            h.put("result",&json!({"done":threads.iter().map(|key|json!({"thread":key,"dispositions":[{"record":"decisions/x.md","pointers":proofs}]})).collect::<Vec<_>>(),"notes":[]}))?;
            assert!(std::fs::metadata(h.root.join("result"))?.len() > 128 * 1024);
            let events=costs.into_iter().map(|cost|json!({"type":"message_end","message":{"role":"assistant","content":[],"usage":cost.map(|n|json!({"cost":{"total":n}}))}}).to_string()).collect::<Vec<_>>().join("\n");
            std::fs::write(
                h.root.join(format!("{session}.events.json")),
                format!("{events}\n"),
            )?;
            let out=h.run(&format!("ctx_session={session}; write_session_result \"$TEST_ROOT/{session}\" worker 0 \"$(thread_session_fields \"$TEST_ROOT/assignment\" \"$(cat \"$TEST_ROOT/result\")\")\""))?;
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let out = thread_report(&h.root, Some("trial-A"))?;
        if missing {
            assert_eq!(out.status.code(), Some(1));
            assert!(String::from_utf8_lossy(&out.stderr).contains("no cost for thread A"));
        } else {
            ensure!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let rows = String::from_utf8(out.stdout)?;
            assert!(
                rows.contains("A\ttrial-A.r1w1\twritten\t0.5\t60\t2\n"),
                "{rows}"
            );
            assert!(
                rows.contains("B\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(
                rows.contains("C\ttrial-A.r1w2\twritten\t0.5\t50\t1\n"),
                "{rows}"
            );
            assert!(rows.contains("total\t\t\t1.5\t160\t4\n"), "{rows}");
        }
    }
    Ok(())
}
