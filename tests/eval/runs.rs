//! `scripts/eval run` on the local path, scored: the end state the runner left, threads a replay
//! left undone, the windows engine, retries, review drains, ports, sessions and thread keys.

use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use super::rig::{files, gap_case, judge_rig, Rig, CASE, RECORD};
use super::{
    cost_holds, eval, figures_after, free_ports, line_holds, printed_line_holds, run_line_holds,
    text, verdict_holds,
};

/// A case trimmed to the records it is about takes the engine's write, though its own record
/// links to a record it leaves out: the run passes and its run.json names no refusal.
#[test]
fn a_case_whose_record_links_outside_itself_takes_the_write() -> Result<()> {
    let rig = gap_case("eval-fixture-gap-none")?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    assert_eq!(rig.run_json("out")?.get("gaps"), Some(&json!([])));
    Ok(())
}

/// A write the server refuses for a link to a record the case holds no file for is the fixture's
/// limit: run.json names the record, the run's reason names the refusal, and the summary counts
/// such runs beside its rates, which read them as they scored. The refused case's record asks for
/// a link to a record no file holds, which its starting tree did not hold either, and the case
/// then fails its own expectation; the other case is answered as any case is.
#[test]
fn a_refused_write_is_named_and_counted_beside_the_rates() -> Result<()> {
    let expect = format!("{RECORD}\tstatus\tanswered\n");
    let rig = judge_rig(
        "eval-fixture-gap",
        &[
            ("gap-case", &expect, "LINK: questions/not-here", None),
            ("read-case", &expect, "", None),
        ],
    )?;
    let output = rig.run_on(
        "out",
        "1",
        "2",
        free_ports(2)?,
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let run: Value =
        serde_json::from_slice(&fs::read(rig.root.join("out/runs/gap-case/1/run.json"))?)?;
    assert_eq!(run.get("gaps"), Some(&json!([RECORD])), "{run}");
    // The refused run is scored by its expectations, with the refusal named first: 1 write and
    // its record, then the failed expectation counted behind `(and 1 more)`; 0 of 1 met.
    run_line_holds(
        &printed,
        "eval: case gap-case run 1: fail ",
        &[RECORD, "(and 1 more)"],
        &["1", "0", "1"],
    )?;
    assert!(
        printed.contains("eval: case read-case run 1: pass 1 of 1 expectations met\n"),
        "{printed}"
    );
    // 1 run of 1 case had a write refused, and the rates count it: 1 of 2 runs passed.
    printed_line_holds(&printed, "eval: fixture gaps: ", &[], &["1", "1"])?;
    printed_line_holds(
        &printed,
        "eval: per-run pass rate ",
        &[],
        &["0.500", "95", "0.013", "0.987", "1", "2"],
    )?;
    // The units and C-eval lines whole, C-eval's last: their figures are the point, and the README
    // gives their text.
    assert!(
        printed.contains("eval: 1 units, k=1: pass^k 0.000 (95% interval 0.000–0.975)\n"),
        "{printed}"
    );
    assert_eq!(
        printed.lines().last().unwrap_or_default(),
        "eval: 2 cases, k=1: pass^k 0.500 (95% interval 0.013–0.987), per-run pass rate 0.500"
    );
    Ok(())
}

#[test]
fn a_run_scores_the_end_state_the_runner_left() -> Result<()> {
    let rig = Rig::new("eval-run-writes")?;
    let output = rig.run("out", "2", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    for n in 1..=2 {
        assert!(
            printed.contains(&format!(
                "eval: case {CASE} run {n}: pass 2 of 2 expectations met\n"
            )),
            "{printed}"
        );
    }
    // C-eval's line whole, last: its figures are the point, and the README gives its text.
    let last = printed.lines().last().unwrap_or_default();
    assert_eq!(
        last,
        "eval: 1 cases, k=2: pass^k 1.000 (95% interval 0.025–1.000), per-run pass rate 1.000"
    );
    // The cost line's first figures: $0.02 over 2 runs, $0.01 a run, 2 turns, none with no cost.
    let cost = figures_after(&printed, "eval: cost ")?;
    assert_eq!(
        cost.get(..5),
        Some(&["0.020000", "2", "0.010000", "2", "0"][..]),
        "{printed}"
    );
    let calls = rig.calls();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines.len(), 2, "{calls}");
    for (n, line) in lines.iter().enumerate() {
        let (name, rest) = line.split_once(' ').context("a call line")?;
        assert_eq!(name, format!("eval-{CASE}-{}", n + 1));
        assert!(rest.starts_with("replay /"), "{line}");
        assert!(rest.ends_with("/threads.txt"), "{line}");
    }
    let run = rig.root.join("out/runs").join(CASE).join("1");
    let diff = fs::read_to_string(run.join("diff.tsv"))?;
    assert_eq!(diff, format!("M\t{RECORD}\n"));
    let end = fs::read_to_string(run.join("end.jsonl"))?;
    let entry: Value = serde_json::from_str(
        end.lines()
            .find(|line| line.contains(RECORD))
            .context("end.jsonl names the record")?,
    )?;
    assert_eq!(
        (entry.get("changed"), entry.get("added")),
        (Some(&json!(true)), Some(&json!(false))),
        "a record the run rewrote is changed, not added: {entry}"
    );
    let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
    assert!(summary.ends_with(&format!("{last}\n")), "{summary}");
    let runs = fs::read_to_string(rig.root.join("out/runs.tsv"))?;
    assert!(
        runs.starts_with(&format!("{CASE}\t1\tpass\t0.010000\t1\t0\t1\t")),
        "{runs}"
    );
    Ok(())
}

/// A replay that leaves its end state right but did not do the work fails: one whose worker left
/// a thread undone, and one that started no session. A run that does nothing cannot pass a case
/// whose expectations the starting tree already meets.
#[test]
fn a_replay_that_did_not_finish_its_threads_fails() -> Result<()> {
    let rig = Rig::new("eval-run-undone")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1"), ("STUB_SKIP_THREADS", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // 1 of the case's 1 thread left undone, named; 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["undone", "echo:C0EXAMPLE01/100"],
        &["1", "1", "2", "2"],
    )?;
    let none = rig.run(
        "out-none",
        "1",
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1"), ("STUB_NO_RESULT", "1")],
    )?;
    let printed = text(&none);
    assert_eq!(none.status.code(), Some(0), "{printed}");
    // None of the case's 1 thread taken; 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["none"],
        &["1", "2", "2"],
    )?;
    Ok(())
}

/// A replay's work is read from this run's own sessions alone, those named for its
/// `CTX_EXECUTION`: a result of another execution's session in the data directory, though it
/// finished the case's thread, is no work of this run, which started none and fails.
#[test]
fn only_the_runs_own_sessions_count_as_its_work() -> Result<()> {
    let rig = Rig::new("eval-foreign-result")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_NO_RESULT", "1"),
            ("STUB_FOREIGN_RESULT", "1"),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // None of the case's 1 thread taken; 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["none"],
        &["1", "2", "2"],
    )?;
    assert_eq!(rig.run_json("out")?.get("assigned"), Some(&json!(0)));
    Ok(())
}

/// The control: the same case with a runner that writes nothing fails, and names what it wanted.
#[test]
fn a_run_whose_runner_does_not_write_the_expected_change_fails() -> Result<()> {
    let rig = Rig::new("eval-run-no-write")?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "0")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &[RECORD, "status", "answered", "open"],
        &["1", "2"],
    )?;
    // C-eval's line whole, last: its figures are the point, and the README gives its text.
    assert_eq!(
        printed.lines().last().unwrap_or_default(),
        "eval: 1 cases, k=1: pass^k 0.000 (95% interval 0.000–0.975), per-run pass rate 0.000"
    );
    Ok(())
}

/// The windows engine runs the cycle with no argument. A cycle that leaves every window pending
/// and the marker where it was is the engine's failure, so the run fails and says so, after that
/// one cycle.
#[test]
fn the_windows_engine_fails_a_run_that_leaves_windows_and_moves_no_marker() -> Result<()> {
    let rig = Rig::new("eval-run-windows")?;
    let windows = fs::read_dir(rig.cases.join(CASE).join("data/windows"))?.count();
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "0")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // Every window still pending after a cycle that moved no marker, then the failed expectation
    // counted behind `(and 1 more)`; 1 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["pending", "marker", "(and 1 more)"],
        &[&windows.to_string(), "1", "2"],
    )?;
    let calls = rig.calls();
    assert_eq!(calls, format!("eval-{CASE}-1 \n"), "{calls}");
    Ok(())
}

/// A port something else listens on at 127.0.0.1 is skipped: the run takes the next slot's.
#[test]
fn a_run_takes_no_port_another_program_holds() -> Result<()> {
    let rig = Rig::new("eval-run-port")?;
    let base = free_ports(2)?;
    let held = TcpListener::bind(("127.0.0.1", base))?;
    let output = rig.run_on(
        "out",
        "1",
        "2",
        base,
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let run: Value = serde_json::from_slice(&fs::read(
        rig.root.join("out/runs").join(CASE).join("1/run.json"),
    )?)?;
    assert_eq!(run.get("port"), Some(&json!(base + 1)), "{run}");
    drop(held);
    Ok(())
}

#[test]
fn changed_paths_keep_unicode_quotes_and_backslashes() -> Result<()> {
    let rig = Rig::new("eval-paths")?;
    let path = "questions/café \"quote\" \\note.md";
    fs::write(
        rig.cases.join(CASE).join("expect.txt"),
        format!("{path}\tadded\tyes\nquestions/*\tcontains\tUnicode and quoted path\n"),
    )?;
    let output = rig.run(
        "out with spaces",
        "1",
        &["--max-cost", "5"],
        &[("STUB_EXTRA_PATH", path)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains("pass 2 of 2 expectations met"),
        "{printed}"
    );
    let entries = fs::read_to_string(
        rig.root
            .join("out with spaces/runs")
            .join(CASE)
            .join("1/end.jsonl"),
    )?;
    let entries: Vec<Value> = entries
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    let [entry] = entries.as_slice() else {
        anyhow::bail!("end.jsonl holds one line: {entries:?}");
    };
    assert_eq!(entry.get("path"), Some(&json!(path)), "{entry}");
    assert_eq!(entry.get("added"), Some(&json!(true)), "{entry}");
    Ok(())
}

/// A run with no verdict the first time that passes on its one retry gives one scored row, one
/// retried attempt with what it spent, the first attempt's files kept beside the run's, and a
/// whole summary.
#[test]
fn a_run_without_a_verdict_recovers_on_its_retry() -> Result<()> {
    let rig = Rig::new("eval-retry-recovers")?;
    let retried = format!("eval-{CASE}-1");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_COST", "0.25"),
            ("STUB_WRITE", "1"),
            ("STUB_FAIL_ONCE", &retried),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // A retry for the unreadable reviews of the thread state (exit 3), then a pass.
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: could not be set up "),
        &["thread state", "reviews"],
        &["3"],
    )?;
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    let out = rig.root.join("out");
    let runs = fs::read_to_string(out.join("runs.tsv"))?;
    assert_eq!(runs.lines().count(), 1, "{runs}");
    assert!(
        runs.starts_with(&format!("{CASE}\t1\tpass\t0.250000\t1\t0\t1\t"))
            && runs.ends_with("\t0\n"),
        "{runs}"
    );
    assert_eq!(
        fs::read_to_string(out.join("retries.tsv"))?,
        format!("{CASE}\t1\t1\t0.250000\t1\t0\t0.000000\t0\n")
    );
    let first = out.join("runs").join(CASE).join("1.failed-1");
    let first_log = fs::read_to_string(first.join("run.log"))?;
    assert!(first_log.contains("\"cost\":0.25"), "{first_log}");
    assert!(!first.join("run.json").exists());
    assert!(out.join("runs").join(CASE).join("1/run.json").exists());
    let summary = fs::read_to_string(out.join("summary.txt"))?;
    let lines: Vec<&str> = summary.lines().collect();
    let [.., cost, rate, units, last] = lines.as_slice() else {
        anyhow::bail!("a summary: {summary}");
    };
    cost_holds(
        cost,
        &[
            "0.250000", "1", "0.250000", "1", "0", "0", "0.000000", "0", "0.000000", "0.000000",
            "0", "0.250000", "1", "0", "0.500000",
        ],
    )?;
    line_holds(
        rate,
        "eval: per-run pass rate ",
        &[],
        &["1.000", "95", "0.025", "1.000", "1", "1"],
    )?;
    // The units and C-eval lines whole, last: their figures are the point, and the README gives
    // their text.
    assert_eq!(
        [*units, *last],
        [
            "eval: 1 units, k=1: pass^k 1.000 (95% interval 0.025–1.000)",
            "eval: 1 cases, k=1: pass^k 1.000 (95% interval 0.025–1.000), per-run pass rate 1.000",
        ]
    );
    assert_eq!(rig.calls().lines().count(), 2, "{}", rig.calls());
    Ok(())
}

/// A runner that exits non-zero fails its run, even with the end state right, and is no run that
/// could not be set up: nothing is tried again. In windows mode an early cycle's failure still
/// counts after a later cycle that succeeded.
#[test]
fn a_runner_that_exits_non_zero_fails_its_run_and_is_not_retried() -> Result<()> {
    let rig = Rig::new("eval-runner-exit")?;
    // The runner's exit status, 1; 2 of 2 expectations met.
    let failed = |printed: &str| {
        run_line_holds(
            printed,
            &format!("eval: case {CASE} run 1: fail "),
            &["runner"],
            &["1", "2", "2"],
        )
    };
    let replay = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1"), ("STUB_EXIT", "1")],
    )?;
    let printed = text(&replay);
    assert_eq!(replay.status.code(), Some(0), "{printed}");
    failed(&printed)?;
    assert_eq!(
        fs::read_to_string(rig.root.join("out/retries.tsv"))?,
        "",
        "{printed}"
    );
    let runs = fs::read_to_string(rig.root.join("out/runs.tsv"))?;
    assert!(
        runs.starts_with(&format!("{CASE}\t1\tfail\t")) && runs.ends_with("\t1\t0.000000\t0\t0\n"),
        "{runs}"
    );
    let windows = rig.run(
        "out-windows",
        "1",
        &["--max-cost", "5", "--engine", "windows"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_EXIT", "1"),
            ("STUB_EXIT_CYCLE", "0"),
            ("STUB_WINDOWS_SEQ", "1 0"),
        ],
    )?;
    let printed = text(&windows);
    assert_eq!(windows.status.code(), Some(0), "{printed}");
    failed(&printed)?;
    let run = rig.run_json("out-windows")?;
    assert_eq!(
        (run.get("cycles"), run.get("exit")),
        (Some(&json!(2)), Some(&json!(1))),
        "{run}"
    );
    assert_eq!(rig.calls().lines().count(), 3, "{}", rig.calls());
    Ok(())
}

/// A replay drains the reviews its threads left: reviews that reach none pass; a drain that drains
/// none fails the run and names the work left; reviews still waiting after three drains that each
/// drained some are the harness's limit, no verdict on the engine.
#[test]
fn review_drains_pass_at_none_fail_without_progress_and_stop_after_three() -> Result<()> {
    let rig = Rig::new("eval-review-drains")?;
    let run = |out: &str, reviews: &str| {
        rig.run(
            out,
            "1",
            &["--max-cost", "5"],
            &[("STUB_WRITE", "1"), ("STUB_REVIEWS_SEQ", reviews)],
        )
    };
    let drained = run("out-drained", "2 1 0")?;
    let printed = text(&drained);
    assert_eq!(drained.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    assert_eq!(rig.run_json("out-drained")?.get("cycles"), Some(&json!(3)));
    let stuck = run("out-stuck", "2 2")?;
    let printed = text(&stuck);
    assert_eq!(stuck.status.code(), Some(0), "{printed}");
    // 2 reviews still wait after a drain that drained none; 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["review", "none"],
        &["2", "2", "2"],
    )?;
    let limited = run("out-limited", "4 3 2 1")?;
    let printed = text(&limited);
    assert_eq!(limited.status.code(), Some(1), "{printed}");
    // No verdict twice (exit 3): 1 review still waits after three drains, the harness's limit.
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["review", "three", "harness"],
        &["3", "1"],
    )?;
    assert!(!printed.contains("pass^k"), "{printed}");
    let calls: Vec<String> = rig
        .calls()
        .lines()
        .map(|line| line.split(' ').nth(1).unwrap_or_default().to_owned())
        .collect();
    assert_eq!(
        calls,
        [
            "replay", "review", "review", "replay", "review", "replay", "review", "review",
            "review", "replay", "review", "review", "review",
        ]
    );
    Ok(())
}

/// Windows cycles go on while a window is pending and the last cycle moved the marker: windows
/// that drain to none pass, a cycle that moved only marker-page.json moved it too, and windows
/// still pending after five cycles that each moved it are the harness's limit, no verdict.
#[test]
fn windows_cycles_pass_once_drained_count_page_progress_and_stop_after_five() -> Result<()> {
    let rig = Rig::new("eval-windows-progress")?;
    let run = |out: &str, windows: &str, marker: &str| {
        rig.run(
            out,
            "1",
            &["--max-cost", "5", "--engine", "windows"],
            &[
                ("STUB_WRITE", "1"),
                ("STUB_WINDOWS_SEQ", windows),
                ("STUB_MARKER", marker),
            ],
        )
    };
    for (out, marker) in [("out-marker", "marker"), ("out-page", "marker-page")] {
        let drained = run(out, "2 1 0", marker)?;
        let printed = text(&drained);
        assert_eq!(drained.status.code(), Some(0), "{marker}: {printed}");
        assert!(
            printed.contains(&format!(
                "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
            )),
            "{marker}: {printed}"
        );
        assert_eq!(
            rig.run_json(out)?.get("cycles"),
            Some(&json!(3)),
            "{marker}"
        );
    }
    let limited = run("out-limited", "5 4 3 2 1", "marker")?;
    let printed = text(&limited);
    assert_eq!(limited.status.code(), Some(1), "{printed}");
    // No verdict twice (exit 3): 1 window still pending after five cycles, the harness's limit.
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: error: "),
        &["window", "pending", "five", "harness"],
        &["3", "1"],
    )?;
    assert!(!printed.contains("pass^k"), "{printed}");
    let calls = rig.calls();
    assert_eq!(calls.lines().count(), 16, "{calls}");
    assert!(
        calls.lines().all(|line| line == format!("eval-{CASE}-1 ")),
        "{calls}"
    );
    Ok(())
}

/// The threads a replay finished are its workers' (a cross-thread or review session is no
/// thread's), against the threads the case requested: a thread a worker left undone, and one no
/// worker was given, stay undone though a cross and a review session report them done, whatever
/// duplicates the workers' lists hold. Workers that together finish every thread pass.
#[test]
fn a_thread_no_worker_finished_stays_undone_whoever_else_reports_it() -> Result<()> {
    let rig = Rig::new("eval-sessions")?;
    // Three threads of the case's own data: a pointer its windows hold no message of has no
    // verdict, so the threads a session reports are these.
    let [first, second, third] = [
        "echo:C0EXAMPLE01/100",
        "echo:C0EXAMPLE02/300",
        "echo:C0EXAMPLE03/500",
    ];
    fs::write(
        rig.cases.join(CASE).join("threads.txt"),
        format!("{first}\n{second}\n{third}\n"),
    )?;
    let result = |session: &str, kind: &str, given: &[&str], done: &[&str]| {
        let done: Vec<Value> = done
            .iter()
            .map(|thread| json!({"thread": thread, "dispositions": []}))
            .collect();
        json!({"session": session, "kind": kind, "threads": given, "done": done,
               "status": 0, "cost": 0.01, "turns": 1})
    };
    let undone = json!([
        result("worker-a", "worker", &[first, second], &[first]),
        result("worker-b", "worker", &[first, first], &[first, first]),
        result("cross", "cross", &[second, third], &[second, third]),
        result("review", "review", &[second, third], &[second, third]),
    ]);
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1"), ("STUB_RESULTS", &undone.to_string())],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // 2 of the case's 3 threads left undone, named; 2 of 2 expectations met.
    run_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: fail "),
        &["undone", second, third],
        &["2", "3", "2", "2"],
    )?;
    let run = rig.run_json("out")?;
    assert_eq!(
        (run.get("requested"), run.get("assigned"), run.get("undone")),
        (
            Some(&json!([first, second, third])),
            Some(&json!(2)),
            Some(&json!([second, third]))
        ),
        "{run}"
    );
    let finished = json!([
        result("worker-a", "worker", &[first, second], &[first]),
        result("worker-b", "worker", &[second, third], &[second, third]),
        result("worker-c", "worker", &[first], &[first]),
        result("cross", "cross", &[first], &[]),
    ]);
    let output = rig.run(
        "out-finished",
        "1",
        &["--max-cost", "5"],
        &[("STUB_WRITE", "1"), ("STUB_RESULTS", &finished.to_string())],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    let run = rig.run_json("out-finished")?;
    assert_eq!(
        (run.get("assigned"), run.get("undone")),
        (Some(&json!(3)), Some(&json!([]))),
        "{run}"
    );
    Ok(())
}

/// A record the run deleted is a changed record a wildcard group sees, whose `exists` is no: it
/// meets `questions/*\texists\tno`, and fails `questions/*\t!changed\tyes`.
#[test]
fn a_wildcard_group_sees_a_record_the_run_deleted() -> Result<()> {
    let rig = Rig::new("eval-deleted")?;
    fs::write(
        rig.cases.join(CASE).join("expect.txt"),
        "questions/*\texists\tno\n",
    )?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_DELETE_PATH", RECORD)],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 1 of 1 expectations met\n"
        )),
        "{printed}"
    );
    let run = rig.root.join("out/runs").join(CASE).join("1");
    assert_eq!(
        fs::read_to_string(run.join("diff.tsv"))?,
        format!("D\t{RECORD}\n")
    );
    let end: Value = serde_json::from_str(fs::read_to_string(run.join("end.jsonl"))?.trim_end())?;
    assert_eq!(
        (
            end.get("path"),
            end.get("exists"),
            end.get("changed"),
            end.get("added")
        ),
        (
            Some(&json!(RECORD)),
            Some(&json!(false)),
            Some(&json!(true)),
            Some(&json!(false))
        ),
        "{end}"
    );
    let forbidding = rig.root.join("forbidding");
    fs::create_dir_all(&forbidding)?;
    fs::write(
        forbidding.join("expect.txt"),
        "questions/*\t!changed\tyes\n",
    )?;
    let scored = eval(&rig.root, &rig.bin)
        .args(["score", "--case"])
        .arg(&forbidding)
        .arg("--run")
        .arg(&run)
        .output()?;
    assert_eq!(scored.status.code(), Some(0), "{}", text(&scored));
    verdict_holds(
        &String::from_utf8(scored.stdout)?,
        "fail",
        &["questions/*", "!changed", "yes", RECORD],
        &["0", "1"],
    )?;
    Ok(())
}

/// Each attempt starts from a fresh copy of the case: a first attempt that answered the question
/// and added a file in the tree it served, and then had no verdict, leaves nothing in the tree its
/// retry starts from or ends with, and the case itself as it was.
#[test]
fn a_retry_starts_from_a_fresh_copy_of_the_case() -> Result<()> {
    let rig = Rig::new("eval-retry-fresh")?;
    let case = rig.cases.join(CASE);
    fs::write(
        case.join("expect.txt"),
        format!("{RECORD}\tstatus\topen\nfirst-attempt.txt\texists\tno\n"),
    )?;
    let contents = |dir: &Path| -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut found = Vec::new();
        for file in files(dir)? {
            let bytes = fs::read(dir.join(&file))?;
            found.push((file, bytes));
        }
        Ok(found)
    };
    let before = contents(&case)?;
    let retried = format!("eval-{CASE}-1");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[("STUB_FAIL_ONCE", &retried), ("STUB_FAIL_WRITES", "1")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    assert_eq!(
        fs::read_to_string(rig.root.join("first-attempt.log"))?,
        "status: answered\nwritten by the first attempt\n",
        "the first attempt wrote both to the tree it served"
    );
    // A retry for the unreadable reviews of the thread state (exit 3), then a pass.
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: could not be set up "),
        &["thread state", "reviews"],
        &["3"],
    )?;
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    let run = rig.root.join("out/runs").join(CASE).join("1");
    assert_eq!(fs::read_to_string(run.join("diff.tsv"))?, "");
    let facts: Value = serde_json::from_slice(&fs::read(run.join("run.json"))?)?;
    assert_eq!(
        facts.get("base"),
        facts.get("head"),
        "the retry wrote nothing: {facts}"
    );
    assert!(
        contents(&case)? == before,
        "the runs changed the case they read"
    );
    Ok(())
}

/// Cases that read one thread are one unit, whether or not their labels.json names one: a
/// thread's cases are not independent. Two cases of one pointer and no unit are one unit; a
/// third, on its own thread, is a unit of its own. Each run records its case's thread keys.
#[test]
fn cases_that_share_a_thread_are_one_unit() -> Result<()> {
    let rig = judge_rig(
        "eval-units-thread",
        &[
            ("shared-one", &format!("{RECORD}\texists\tyes\n"), "", None),
            (
                "shared-other",
                &format!("{RECORD}\texists\tyes\n"),
                "",
                None,
            ),
            ("apart", &format!("{RECORD}\texists\tyes\n"), "", None),
        ],
    )?;
    // The two read the probe case's thread, as judge_rig's copies do; the third reads another of
    // the case's own threads, and a comment line is no pointer.
    fs::write(
        rig.cases.join("apart/threads.txt"),
        "# a thread no other case reads\necho:C0EXAMPLE02/300\n",
    )?;
    let output = rig.run_on("out", "1", "3", free_ports(3)?, &["--max-cost", "5"], &[])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let out = rig.root.join("out");
    for (id, key) in [
        ("apart", "echo:C0EXAMPLE02/300"),
        ("shared-one", "echo:C0EXAMPLE01/100"),
        ("shared-other", "echo:C0EXAMPLE01/100"),
    ] {
        let run: Value =
            serde_json::from_slice(&fs::read(out.join("runs").join(id).join("1/run.json"))?)?;
        assert_eq!(run.get("thread_keys"), Some(&json!([key])), "{id}");
    }
    let plan: Value = serde_json::from_slice(&fs::read(out.join("plan.json"))?)?;
    assert_eq!(
        plan.get("cases"),
        Some(&json!([
            {"id": "apart", "unit": null},
            {"id": "shared-one", "unit": null},
            {"id": "shared-other", "unit": null},
        ])),
        "{plan}"
    );
    // The units and C-eval lines whole, C-eval's last: their figures are the point, and the README
    // gives their text.
    assert!(
        printed.contains("eval: 2 units, k=1: pass^k 1.000 (95% interval 0.158–1.000)\n"),
        "{printed}"
    );
    assert_eq!(
        printed.lines().last().unwrap_or_default(),
        "eval: 3 cases, k=1: pass^k 1.000 (95% interval 0.292–1.000), per-run pass rate 1.000"
    );
    Ok(())
}

/// Two cases that list different messages of one thread are one unit: the join reads the thread
/// key each run recorded (run.json's `thread_keys`), not the pointers the cases list. The probe
/// case's `/100` and its reply `/101` are of one thread, and no pointer of theirs is the same.
#[test]
fn cases_of_one_thread_are_one_unit_though_they_list_other_messages() -> Result<()> {
    let rig = judge_rig(
        "eval-units-thread-key",
        &[
            ("thread-root", &format!("{RECORD}\texists\tyes\n"), "", None),
            (
                "thread-reply",
                &format!("{RECORD}\texists\tyes\n"),
                "",
                None,
            ),
        ],
    )?;
    fs::write(
        rig.cases.join("thread-reply/threads.txt"),
        "echo:C0EXAMPLE01/101\n",
    )?;
    let output = rig.run_on("out", "1", "2", free_ports(2)?, &["--max-cost", "5"], &[])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let out = rig.root.join("out");
    assert_ne!(
        fs::read_to_string(rig.cases.join("thread-root/threads.txt"))?,
        fs::read_to_string(rig.cases.join("thread-reply/threads.txt"))?,
        "the cases list different pointers"
    );
    // Each run recorded the one thread key its pointer names.
    for id in ["thread-root", "thread-reply"] {
        let run: Value =
            serde_json::from_slice(&fs::read(out.join("runs").join(id).join("1/run.json"))?)?;
        for field in ["thread_keys", "requested"] {
            assert_eq!(
                run.get(field),
                Some(&json!(["echo:C0EXAMPLE01/100"])),
                "{id} {field}"
            );
        }
    }
    // The units line whole: its figures are the point, and the README gives its text.
    assert!(
        printed.contains("eval: 1 units, k=1: pass^k 1.000 (95% interval 0.025–1.000)\n"),
        "{printed}"
    );
    Ok(())
}

/// Under the windows engine too, two cases that list different messages of one thread are one
/// unit: every run records the thread keys `ctx thread` names for its pointers, though windows
/// finishes no thread of its own and requests none.
#[test]
fn cases_of_one_thread_are_one_unit_under_the_windows_engine() -> Result<()> {
    let rig = judge_rig(
        "eval-units-thread-windows",
        &[
            ("thread-root", &format!("{RECORD}\texists\tyes\n"), "", None),
            (
                "thread-reply",
                &format!("{RECORD}\texists\tyes\n"),
                "",
                None,
            ),
        ],
    )?;
    fs::write(
        rig.cases.join("thread-reply/threads.txt"),
        "echo:C0EXAMPLE01/101\n",
    )?;
    let output = rig.run_on(
        "out",
        "1",
        "2",
        free_ports(2)?,
        &["--max-cost", "5", "--engine", "windows"],
        &[("STUB_WRITE", "1"), ("STUB_WINDOWS_SEQ", "0")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let out = rig.root.join("out");
    for id in ["thread-root", "thread-reply"] {
        let run: Value =
            serde_json::from_slice(&fs::read(out.join("runs").join(id).join("1/run.json"))?)?;
        assert_eq!(
            (
                run.get("engine"),
                run.get("thread_keys"),
                run.get("requested")
            ),
            (
                Some(&json!("windows")),
                Some(&json!(["echo:C0EXAMPLE01/100"])),
                Some(&json!([]))
            ),
            "{id}"
        );
    }
    // The units line whole: its figures are the point, and the README gives its text.
    assert!(
        printed.contains("eval: 1 units, k=1: pass^k 1.000 (95% interval 0.025–1.000)\n"),
        "{printed}"
    );
    Ok(())
}
