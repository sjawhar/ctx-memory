//! The cost cap on the local path: what --max-cost counts, and a stop that ends every run and
//! every process a run started before the eval exits with no summary.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context as _, Result};

use super::rig::{kill_all, Rig, CASE};
use super::{
    figures_after, free_ports, job_lines, line_holds, line_of, printed_line_holds, some_line_names,
    support, text,
};

/// A stop at --max-cost ends every run, a runner that ignores TERM among them, and the eval exits
/// soon after, with no summary. A run that ignores TERM keeps its run-case.sh waiting too, so
/// only KILL ends it before its sleep does: the eval must exit well inside that sleep.
#[test]
fn the_cost_cap_stops_every_run_and_leaves_no_summary() -> Result<()> {
    let rig = Rig::new("eval-run-cap")?;
    let started = std::time::Instant::now();
    let output = rig.run_on(
        "out",
        "2",
        "2",
        free_ports(2)?,
        &["--max-cost", "1"],
        &[
            ("STUB_COST", "1.5"),
            ("STUB_SLEEP", "600"),
            ("STUB_IGNORE_TERM", "1"),
        ],
    )?;
    let elapsed = started.elapsed();
    assert!(
        elapsed < std::time::Duration::from_secs(300),
        "the eval waited {elapsed:?} for runs that ignore TERM"
    );
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The stop prints no shell notice of the runs it ended, though it ended one that ignores
    // TERM with KILL; its own lines, on standard error, still print.
    let jobs = job_lines(&printed);
    assert!(jobs.is_empty(), "the shell's job lines: {jobs:#?}");
    // The stop names the reading it was decided on, one run's turn or both runs', and the cap.
    let stop = line_of(&printed, "eval: stopping: ")?;
    line_holds(stop, "eval: stopping: ", &[], &["3.000000", "1"])
        .or_else(|_| line_holds(stop, "eval: stopping: ", &[], &["1.500000", "1"]))?;
    // Incomplete, for the cap of $1.
    let incomplete = figures_after(&printed, "eval: incomplete: ")?;
    assert_eq!(incomplete.first(), Some(&"1"), "{printed}");
    assert!(!printed.contains("pass^k"), "{printed}");
    let survivors = rig.survivors()?;
    assert!(
        survivors.is_empty(),
        "a run outlived the stop: {survivors:#?}"
    );
    // A turn with no cost stops it too: the cap cannot count it.
    let unknown = rig.run(
        "out-unknown",
        "1",
        &["--max-cost", "100"],
        &[("STUB_COST", "null"), ("STUB_SLEEP", "120")],
    )?;
    let printed = text(&unknown);
    assert_eq!(unknown.status.code(), Some(1), "{printed}");
    // The stop names the turn with no numeric cost; what it had observed by then varies.
    some_line_names(
        line_of(&printed, "eval: stopping: ")?,
        &["turn", "numeric cost"],
    )?;
    // So does a cost below 0, which would lower the sum the cap reads.
    let negative = rig.run(
        "out-negative",
        "1",
        &["--max-cost", "100"],
        &[("STUB_COST", "-100"), ("STUB_SLEEP", "120")],
    )?;
    let printed = text(&negative);
    assert_eq!(negative.status.code(), Some(1), "{printed}");
    some_line_names(
        line_of(&printed, "eval: stopping: ")?,
        &["turn", "numeric cost"],
    )?;
    let survivors = rig.survivors()?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

#[test]
fn the_cost_cap_counts_costs_below_one_microdollar() -> Result<()> {
    let rig = Rig::new("eval-cost-precision")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "0.0000002"],
        &[("STUB_COST", "0.0000003")],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(printed.contains("passed --max-cost"), "{printed}");
    assert!(!printed.contains("pass^k"), "{printed}");
    Ok(())
}

#[test]
fn the_cost_stop_kills_children_after_the_group_leader_exits() -> Result<()> {
    let rig = Rig::new("eval-stop-orphan")?;
    let pid_file = rig.root.join("child.pid");
    let pid_path = pid_file.to_str().context("a UTF-8 scratch path")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "1"],
        &[
            ("STUB_COST", "1.5"),
            ("STUB_SLEEP", "600"),
            ("STUB_ORPHAN", "1"),
            ("STUB_CHILD_PID", pid_path),
        ],
    )?;
    let survivors = rig.survivors()?;
    if !survivors.is_empty() {
        let pid = fs::read_to_string(&pid_file)?;
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(
        survivors.is_empty(),
        "a child outlived its process group leader: {survivors:#?}"
    );
    Ok(())
}

#[test]
fn an_unreadable_cost_log_stops_without_a_summary() -> Result<()> {
    let rig = Rig::new("eval-cost-read-error")?;
    support::write_executable(
        &rig.bin.join("jq"),
        "#!/bin/sh\n[ \"${1:-}\" != -Rr ] || exit 1\nexec /usr/bin/jq \"$@\"\n",
    )?;
    let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains("cannot read") && printed.contains("cost"),
        "{printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    let survivors = rig.survivors()?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A stop at --max-cost ends a child that `ctx lease run` started in a process group of its own
/// and that ignores TERM: the eval ends each local run's whole session, where a kill of the run's
/// process group would miss that child.
#[test]
fn a_cost_stop_ends_a_lease_child_in_its_own_process_group() -> Result<()> {
    let rig = Rig::new("eval-stop-lease")?;
    let child = rig.root.join("lease-child");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "1"],
        &[
            ("STUB_COST", "1.5"),
            ("STUB_SLEEP", "600"),
            (
                "STUB_LEASE_CHILD",
                child.to_str().context("a UTF-8 scratch path")?,
            ),
        ],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The reading the stop was decided on, $1.50, and the cap, $1.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["1.500000", "1"])?;
    let ids = |path: &Path| -> Result<Vec<u32>> {
        Ok(fs::read_to_string(path)?
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()?)
    };
    let lease = ids(&child)?;
    let runner = ids(&child.with_extension("runner"))?;
    let (&[pid, group, session], &[_, runner_group, runner_session]) =
        (lease.as_slice(), runner.as_slice())
    else {
        anyhow::bail!("<pid> <group> <session>: {lease:?}, {runner:?}");
    };
    assert_eq!(group, pid, "the child leads a process group of its own");
    assert_ne!(group, runner_group, "the child left the runner's group");
    assert_eq!(session, runner_session, "the child is in the run's session");
    assert!(
        survivors.is_empty(),
        "the lease child outlived the stop: {survivors:#?}"
    );
    Ok(())
}

/// A finished run's lease child, in a process group of its own, that outlives the runner which
/// started it and the harness above that, is ended with its run: the eval reads the run's whole
/// session, which the child keeps once its parents have exited and it is given to another parent.
/// The run is scored as any other.
#[test]
fn a_lease_child_that_outlives_its_run_is_ended() -> Result<()> {
    let rig = Rig::new("eval-orphan-lease")?;
    let child = rig.root.join("lease-child");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            (
                "STUB_LEASE_CHILD",
                child.to_str().context("a UTF-8 scratch path")?,
            ),
        ],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 1: pass "),
        &[],
        &["2", "2"],
    )?;
    let lease: Vec<u32> = fs::read_to_string(&child)?
        .split_whitespace()
        .map(str::parse)
        .collect::<Result<_, _>>()?;
    let [pid, group, _] = lease.as_slice() else {
        anyhow::bail!("<pid> <group> <session>: {lease:?}");
    };
    assert_eq!(group, pid, "the child leads a process group of its own");
    assert!(
        survivors.is_empty(),
        "the lease child outlived its run: {survivors:#?}"
    );
    Ok(())
}

/// The cap reads the sum of every run's turns: two runs in parallel at $0.75 each pass a $1 cap
/// that neither passes alone, and the stop ends both before either finishes.
#[test]
fn the_cost_stop_sums_runs_in_parallel_that_each_stay_under_the_cap() -> Result<()> {
    let rig = Rig::new("eval-cost-sum")?;
    let output = rig.run_on(
        "out",
        "2",
        "2",
        free_ports(2)?,
        &["--max-cost", "1"],
        &[("STUB_COST", "0.75"), ("STUB_SLEEP", "60")],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The reading the stop was decided on, both runs' $0.75, and the cap, $1.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["1.500000", "1"])?;
    let calls = rig.calls();
    for n in 1..=2 {
        assert!(
            calls.contains(&format!("eval-{CASE}-{n} replay ")),
            "{calls}"
        );
    }
    assert!(
        !printed.contains(&format!("eval: case {CASE} run")),
        "a run finished before the stop: {printed}"
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// The cap counts what finished runs and retried attempts spent: a run that finished at $0.375 and
/// a retried attempt at $0.375 leave a $1 cap unpassed, and the retry's own $0.375 passes it, which
/// a total of the runs still going alone would not.
#[test]
fn the_cost_stop_counts_finished_runs_and_retried_attempts() -> Result<()> {
    let rig = Rig::new("eval-cost-history")?;
    let retried = format!("eval-{CASE}-2");
    let output = rig.run(
        "out",
        "2",
        &["--max-cost", "1"],
        &[
            ("STUB_COST", "0.375"),
            ("STUB_WRITE", "1"),
            ("STUB_FAIL_ONCE", &retried),
        ],
    )?;
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    assert!(
        printed.contains(&format!(
            "eval: case {CASE} run 1: pass 2 of 2 expectations met\n"
        )),
        "{printed}"
    );
    // Run 2's first attempt has no verdict (exit 3, the thread state's reviews) and is retried.
    printed_line_holds(
        &printed,
        &format!("eval: case {CASE} run 2: could not be set up "),
        &["thread state", "reviews"],
        &["3"],
    )?;
    // The reading the stop was decided on, run 1's, the retried attempt's and the retry's $0.375
    // each, and the cap, $1.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["1.125000", "1"])?;
    assert_eq!(
        fs::read_to_string(rig.root.join("out/retries.tsv"))?,
        format!("{CASE}\t2\t1\t0.375000\t1\t0\t0.000000\t0\n")
    );
    assert!(!printed.contains("pass^k"), "{printed}");
    Ok(())
}

/// What the incomplete line says the eval spent is read once the stop has ended every run: a turn
/// a run logs while it is being stopped counts, though the stop was decided before it.
#[test]
fn the_incomplete_line_counts_a_turn_that_ends_during_the_stop() -> Result<()> {
    let rig = Rig::new("eval-late-turn")?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "1"],
        &[
            ("STUB_COST", "1.5"),
            ("STUB_LATE_COST", "0.25"),
            ("STUB_SLEEP", "600"),
        ],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(1), "{printed}");
    // The reading the stop was decided on, $1.50, and the cap, $1.
    printed_line_holds(&printed, "eval: stopping: ", &[], &["1.500000", "1"])?;
    // Incomplete for the cap of $1, having spent $1.75 with the late turn; 0 of 1 runs scored.
    printed_line_holds(
        &printed,
        "eval: incomplete: ",
        &[],
        &["1", "1.750000", "0", "1"],
    )?;
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}
