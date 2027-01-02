//! `run-cycle.sh settle` runs the settle pass on its own, under a lease role of its own and a time
//! budget: the hourly pass once each UTC hour, and, with `CTX_SETTLE_DAILY=1`, the daily slice of
//! each UTC hour since the last one that ran, the hour a run crosses into among them, each after
//! the run's first only with the time a slice needs left.
//! Each stamp is written only after its run exits 0, and a pass that fails or runs out of time
//! says why and fails the run, keeping every record it already wrote.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};

use super::fixtures::{remove_scratch, runner, scratch, script_function, write_executable};

/// The UTC hour 2026-12-19T10, as seconds since the epoch: the stand-in clock starts there.
const START: i64 = 1_797_674_400;

/// How a stand-in `ctx` behaves: the status it exits with, the seconds it sleeps first, and
/// whether its first daily run moves the stand-in clock on an hour, as a run that crosses an hour
/// would see it; whether `CTX_SETTLE_DAILY` turns the daily pass on; and the job's timeout, when
/// it has one.
#[derive(Clone, Copy)]
struct StandIn {
    status: u8,
    sleep: u32,
    crosses_an_hour: bool,
    daily: bool,
    job_timeout: Option<u32>,
}

const PASSES: StandIn = StandIn {
    status: 0,
    sleep: 0,
    crosses_an_hour: false,
    daily: false,
    job_timeout: None,
};

/// [`PASSES`] with the daily pass on.
const DAILY: StandIn = StandIn {
    daily: true,
    ..PASSES
};

/// The seconds a slice after a run's first needs left, in these runs.
const SLICE: u32 = 1200;

/// Runs the runner's `settle_records` under `set -eu`, as the settle pass does, with a stand-in
/// `ctx` that logs its arguments to `root/calls`, a stand-in clock that `date -u +%s` reads from
/// `root/clock` (every other `date` is the real one), and a budget of `budget` seconds. Prints
/// `settled` when it answers 0 and `not settled` otherwise. The stand-in touches `root/woke`
/// once its sleep is over, which a stand-in stopped in its sleep never does, and a stand-in
/// `timeout` logs its arguments to `root/timeouts` before it runs the real one.
fn settle_records(root: &Path, stand_in: StandIn, budget: u32) -> Result<Output> {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("data"))?;
    let clock = root.join("clock");
    if !clock.exists() {
        std::fs::write(&clock, format!("{START}\n"))?;
    }
    let real_date = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v date"])
            .output()?
            .stdout,
    )?;
    let real_timeout = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v timeout"])
            .output()?
            .stdout,
    )?;
    write_executable(
        &bin.join("timeout"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec {} \"$@\"\n",
            root.join("timeouts").display(),
            real_timeout.trim()
        ),
    )?;
    write_executable(
        &bin.join("date"),
        &format!(
            "#!/bin/sh\nif [ \"$*\" = '-u +%s' ]; then cat '{}'; else exec {} \"$@\"; fi\n",
            clock.display(),
            real_date.trim()
        ),
    )?;
    let cross = if stand_in.crosses_an_hour {
        format!(
            "case \"$*\" in *--daily*) [ -e '{marker}' ] || {{ touch '{marker}'; echo $(($(cat '{clock}') + 3600)) > '{clock}'; }} ;; esac\n",
            marker = root.join("crossed").display(),
            clock = clock.display()
        )
    } else {
        String::new()
    };
    write_executable(
        &bin.join("ctx"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{cross}sleep {} >/dev/null 2>&1\n: > '{woke}'\necho \"settle: the stand-in ran $*\"\nexit {}\n",
            root.join("calls").display(),
            stand_in.sleep,
            stand_in.status,
            woke = root.join("woke").display(),
        ),
    )?;
    let mut functions = String::new();
    for name in [
        "read_settle_left",
        "run_settle",
        "settle_hour",
        "settle_stamped",
        "settle_records",
    ] {
        functions.push_str(&script_function(name)?);
        functions.push('\n');
    }
    let mut run = Command::new("sh");
    run.arg("-c")
        .arg(format!(
            "set -eu\njob_started_at=$(date -u +%s)\nJOB_RESERVE_SECONDS=180\nSETTLE_SECONDS={budget}\nSETTLE_SLICE_SECONDS={SLICE}\n{functions}\
             if settle_records; then echo settled; else echo 'not settled'; fi\n"
        ))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_SETTLE_DAILY", if stand_in.daily { "1" } else { "" })
        .env_remove("CTX_JOB_TIMEOUT_SECONDS")
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        ;
    if let Some(seconds) = stand_in.job_timeout {
        run.env("CTX_JOB_TIMEOUT_SECONDS", seconds.to_string());
    }
    run.output().context("running settle_records")
}

/// The argument lists the stand-in `ctx` was run with, one a run.
fn calls(root: &Path) -> Result<Vec<String>> {
    logged(root, "calls")
}

/// The lines of the log `name` under `root`, none when there is no such file.
fn logged(root: &Path, name: &str) -> Result<Vec<String>> {
    match std::fs::read_to_string(root.join(name)) {
        Ok(text) => Ok(text.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

fn shown(output: &Output) -> String {
    format!(
        "{}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

/// The UTC hour `hours` after [`START`], as a stamp names it.
fn hour(hours: i64) -> Result<String> {
    Ok(chrono::DateTime::from_timestamp(START + hours * 3600, 0)
        .context("a time out of range")?
        .format("%Y-%m-%dT%H")
        .to_string())
}

/// The hourly pass runs when its stamp names no hour or another one than the current UTC hour,
/// and the stamp is written with that hour after the run exits 0.
#[test]
fn the_hourly_settle_runs_once_each_utc_hour() -> Result<()> {
    let root = scratch("settle-hourly-stamp")?;
    let result = (|| -> Result<()> {
        let stamp = root.join("data/settle/hourly");
        let first = settle_records(&root, PASSES, 1800)?;
        ensure!(stdout(&first).ends_with("settled\n"), "{}", shown(&first));
        ensure!(calls(&root)? == ["settle --hourly"], "{:?}", calls(&root)?);
        ensure!(
            std::fs::read_to_string(&stamp)?.trim() == hour(0)?,
            "the hourly stamp names {:?}",
            std::fs::read_to_string(&stamp)?
        );

        let again = settle_records(&root, PASSES, 1800)?;
        ensure!(stdout(&again).ends_with("settled\n"), "{}", shown(&again));
        ensure!(
            calls(&root)?.len() == 1,
            "it ran twice in one hour: {:?}",
            calls(&root)?
        );

        std::fs::write(&stamp, format!("{}\n", hour(-1)?))?;
        settle_records(&root, PASSES, 1800)?;
        ensure!(
            calls(&root)? == ["settle --hourly", "settle --hourly"],
            "{:?}",
            calls(&root)?
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// With `CTX_SETTLE_DAILY=1`, the daily pass runs the slice of each UTC hour since the
/// hour its stamp names, oldest first, and the current hour's alone when there is no stamp;
/// without the setting it runs none.
#[test]
fn the_daily_settle_runs_each_hours_slice_since_the_last() -> Result<()> {
    let root = scratch("settle-daily-stamp")?;
    let result = (|| -> Result<()> {
        let off = settle_records(&root, PASSES, 1800)?;
        ensure!(stdout(&off).ends_with("settled\n"), "{}", shown(&off));
        ensure!(
            !calls(&root)?.iter().any(|call| call.contains("--daily")),
            "the daily pass ran while not enabled: {:?}",
            calls(&root)?
        );

        settle_records(&root, DAILY, 1800)?;
        let daily = |root: &Path| -> Result<Vec<String>> {
            Ok(calls(root)?
                .into_iter()
                .filter(|call| call.contains("--daily"))
                .collect())
        };
        ensure!(
            daily(&root)? == ["settle --daily --slice 10"],
            "{:?}",
            daily(&root)?
        );
        let stamp = root.join("data/settle/daily");
        ensure!(std::fs::read_to_string(&stamp)?.trim() == hour(0)?, "stamp");

        settle_records(&root, DAILY, 1800)?;
        ensure!(
            daily(&root)?.len() == 1,
            "ran twice in one hour: {:?}",
            daily(&root)?
        );

        std::fs::write(&stamp, format!("{}\n", hour(-3)?))?;
        settle_records(&root, DAILY, 1800)?;
        ensure!(
            daily(&root)?
                == [
                    "settle --daily --slice 10",
                    "settle --daily --slice 08",
                    "settle --daily --slice 09",
                    "settle --daily --slice 10",
                ],
            "{:?}",
            daily(&root)?
        );
        ensure!(std::fs::read_to_string(&stamp)?.trim() == hour(0)?, "stamp");
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A run that crosses into the next UTC hour while it settles runs that hour's slice too, so a day
/// of runs covers every slice.
#[test]
fn a_run_that_crosses_an_hour_runs_that_hours_slice_too() -> Result<()> {
    let root = scratch("settle-daily-cross")?;
    let result = (|| -> Result<()> {
        std::fs::create_dir_all(root.join("data/settle"))?;
        std::fs::write(root.join("data/settle/daily"), format!("{}\n", hour(-1)?))?;
        let run = settle_records(
            &root,
            StandIn {
                crosses_an_hour: true,
                ..DAILY
            },
            100_000,
        )?;
        ensure!(stdout(&run).ends_with("settled\n"), "{}", shown(&run));
        let daily: Vec<String> = calls(&root)?
            .into_iter()
            .filter(|call| call.contains("--daily"))
            .collect();
        ensure!(
            daily == ["settle --daily --slice 10", "settle --daily --slice 11"],
            "{daily:?}"
        );
        ensure!(
            std::fs::read_to_string(root.join("data/settle/daily"))?.trim() == hour(1)?,
            "stamp"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A slice after the run's first starts only with the time a slice needs left, of the settle
/// budget or of the job's timeout less its reserve of 180 s, whichever ends first: here the first
/// takes an hour of 4,700 s, which leaves 1,100 s of the 1,200 s a slice needs. The run leaves the
/// next slice to the next run, says so, and ends well.
#[test]
fn a_later_slice_waits_for_the_next_run_when_too_little_time_is_left() -> Result<()> {
    for (name, budget, job_timeout) in [
        ("settle-daily-wait", 4700, None),
        ("settle-daily-wait-job", 100_000, Some(4880)),
    ] {
        let root = scratch(name)?;
        let result = (|| -> Result<()> {
            std::fs::create_dir_all(root.join("data/settle"))?;
            std::fs::write(root.join("data/settle/daily"), format!("{}\n", hour(-1)?))?;
            let stand_in = StandIn {
                crosses_an_hour: true,
                job_timeout,
                ..DAILY
            };
            let run = settle_records(&root, stand_in, budget)?;
            ensure!(stdout(&run).ends_with("settled\n"), "{}", shown(&run));
            ensure!(
                stdout(&run).contains(&format!(
                    "run-cycle: settle: the daily slice of {} waits for the next run: 1100 s are \
                     left of the settle budget, and a slice needs 1200",
                    hour(1)?
                )),
                "{}",
                shown(&run)
            );
            ensure!(
                logged(&root, "timeouts")?
                    == [
                        "--foreground 4700 ctx settle --hourly",
                        "--foreground 4700 ctx settle --daily --slice 10"
                    ],
                "{:?}",
                logged(&root, "timeouts")?
            );
            ensure!(
                std::fs::read_to_string(root.join("data/settle/daily"))?.trim() == hour(0)?,
                "stamp"
            );

            settle_records(&root, DAILY, 1100)?;
            ensure!(
                calls(&root)?.last().map(String::as_str) == Some("settle --daily --slice 11"),
                "the next run did not start the slice as its first: {:?}",
                calls(&root)?
            );
            Ok(())
        })();
        remove_scratch(&root)?;
        result?;
    }
    Ok(())
}

/// The budget the runner ships holds an hourly pass and a slice of the length it asks for.
#[test]
fn the_settle_budget_holds_an_hourly_pass_and_a_slice() -> Result<()> {
    let script = runner("lib/settle.sh")?;
    let seconds = |name: &str| -> Result<u32> {
        script
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
            .with_context(|| format!("settle.sh sets no {name}"))?
            .parse()
            .with_context(|| format!("{name} is no number"))
    };
    let (budget, slice) = (seconds("SETTLE_SECONDS")?, seconds("SETTLE_SLICE_SECONDS")?);
    ensure!(
        slice >= 4200 && budget >= slice + 1200,
        "{budget} s for a run and {slice} s for a slice"
    );
    Ok(())
}

/// The first slice of a daily pass that has no stamp yet, when it fails, is tried again by a run
/// of a later hour, before that hour's own.
#[test]
fn a_first_slice_that_fails_is_tried_again_in_a_later_hour() -> Result<()> {
    let root = scratch("settle-daily-first")?;
    let result = (|| -> Result<()> {
        settle_records(&root, StandIn { status: 2, ..DAILY }, 1800)?;
        std::fs::write(root.join("clock"), format!("{}\n", START + 3600))?;
        settle_records(&root, DAILY, 1800)?;
        let daily: Vec<String> = calls(&root)?
            .into_iter()
            .filter(|call| call.contains("--daily"))
            .collect();
        ensure!(
            daily
                == [
                    "settle --daily --slice 10",
                    "settle --daily --slice 10",
                    "settle --daily --slice 11"
                ],
            "{daily:?}"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A slice that fails when the daily pass is a day late is tried again by the next run, as the one
/// of the same hour a day on, and is not left out for a later slice. However many days late the
/// pass is, it goes on with the slice after the one its stamp names, up to the current hour's.
#[test]
fn a_slice_a_day_late_is_not_left_out() -> Result<()> {
    let root = scratch("settle-daily-late")?;
    let result = (|| -> Result<()> {
        let stamp = root.join("data/settle/daily");
        std::fs::create_dir_all(root.join("data/settle"))?;
        let daily = |root: &Path| -> Result<Vec<String>> {
            Ok(calls(root)?
                .into_iter()
                .filter(|call| call.contains("--daily"))
                .collect())
        };

        std::fs::write(&stamp, format!("{}\n", hour(-24)?))?;
        settle_records(&root, StandIn { status: 2, ..DAILY }, 1800)?;
        std::fs::write(root.join("clock"), format!("{}\n", START + 3600))?;
        settle_records(&root, DAILY, 1800)?;
        ensure!(
            daily(&root)? == ["settle --daily --slice 11", "settle --daily --slice 11"],
            "{:?}",
            daily(&root)?
        );
        ensure!(std::fs::read_to_string(&stamp)?.trim() == hour(1)?, "stamp");

        std::fs::write(&stamp, format!("{}\n", hour(-74)?))?;
        settle_records(&root, DAILY, 1800)?;
        ensure!(
            daily(&root)?
                == [
                    "settle --daily --slice 11",
                    "settle --daily --slice 11",
                    "settle --daily --slice 09",
                    "settle --daily --slice 10",
                    "settle --daily --slice 11",
                ],
            "{:?}",
            daily(&root)?
        );
        ensure!(std::fs::read_to_string(&stamp)?.trim() == hour(1)?, "stamp");
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A pass that fails says so on a `run-cycle: settle failed:` line, writes no stamp, starts no
/// later slice, and fails the run; the next run tries it again.
#[test]
fn a_failed_settle_fails_the_run_and_writes_no_stamp() -> Result<()> {
    let root = scratch("settle-failed")?;
    let result = (|| -> Result<()> {
        std::fs::create_dir_all(root.join("data/settle"))?;
        std::fs::write(root.join("data/settle/daily"), format!("{}\n", hour(-3)?))?;
        let failed = settle_records(&root, StandIn { status: 2, ..DAILY }, 1800)?;
        let stderr = String::from_utf8_lossy(&failed.stderr);
        ensure!(
            stdout(&failed).ends_with("not settled\n"),
            "{}",
            shown(&failed)
        );
        ensure!(
            stderr.contains("run-cycle: settle failed: ctx settle --hourly exited 2"),
            "{}",
            shown(&failed)
        );
        ensure!(
            stderr.contains("run-cycle: settle failed: ctx settle --daily --slice 08 exited 2"),
            "{}",
            shown(&failed)
        );
        ensure!(
            calls(&root)? == ["settle --hourly", "settle --daily --slice 08"],
            "a failed slice started a later one: {:?}",
            calls(&root)?
        );
        ensure!(
            !root.join("data/settle/hourly").exists()
                && std::fs::read_to_string(root.join("data/settle/daily"))?.trim() == hour(-3)?,
            "a failed pass wrote a stamp"
        );

        let next = settle_records(&root, DAILY, 1800)?;
        ensure!(stdout(&next).ends_with("settled\n"), "{}", shown(&next));
        ensure!(calls(&root)?.len() == 6, "{:?}", calls(&root)?);
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A pass still running when the run's time budget ends is stopped: it says so, writes no stamp
/// and fails the run, and every record it wrote before stays written. The stand-in sleeps 30 s
/// against a budget of 2 s. The pass runs under `timeout --foreground 2`, and it must not wake,
/// so no clock reading decides the test, however slowly a loaded machine runs it.
#[test]
fn a_settle_past_its_budget_is_stopped() -> Result<()> {
    let root = scratch("settle-budget")?;
    let result = (|| -> Result<()> {
        let run = settle_records(
            &root,
            StandIn {
                sleep: 30,
                ..PASSES
            },
            2,
        )?;
        let stderr = String::from_utf8_lossy(&run.stderr);
        ensure!(stdout(&run).ends_with("not settled\n"), "{}", shown(&run));
        ensure!(
            stderr.contains(
                "run-cycle: settle failed: ctx settle --hourly ran past the 2 s left of the settle \
                 budget and was stopped; the records it wrote stay written"
            ),
            "{}",
            shown(&run)
        );
        ensure!(
            !root.join("woke").exists(),
            "the budget did not stop the pass: the stand-in slept its 30 s through"
        );
        ensure!(
            logged(&root, "timeouts")? == ["--foreground 2 ctx settle --hourly"],
            "the pass did not run under a 2 s timeout: {:?}",
            logged(&root, "timeouts")?
        );
        ensure!(
            !root.join("data/settle/hourly").exists(),
            "a stopped pass wrote a stamp"
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// `run-cycle.sh settle` is a run of its own, under the lease role `settle`, which settles and
/// exits after the protocol check; a cycle no longer settles before its session.
#[test]
fn the_settle_pass_runs_alone_under_its_own_lease() -> Result<()> {
    let script = runner("run-cycle.sh")?;
    ensure!(
        script.contains("\n1:settle) settle_only=true ;;\n")
            && script.contains("\ncheck_model_settings\n"),
        "no settle mode"
    );
    ensure!(
        script.contains("\tlease_role=settle\n"),
        "no settle lease role"
    );
    let protocol = script
        .find("\ncheck_protocol\n")
        .context("run-cycle.sh never calls check_protocol")?;
    let alone = script
        .find("\nif [ \"$settle_only\" = true ]; then\n")
        .context("run-cycle.sh never runs the settle pass alone")?;
    let pending = script
        .find("if pending=\"$(job_ctx pending --json \"$@\")\"; then")
        .context("run-cycle.sh never reads the pending windows")?;
    ensure!(
        protocol < alone && alone < pending,
        "the settle pass runs out of order"
    );
    ensure!(
        script.matches("\tsettle_records").count() == 1
            && script.get(alone..pending).is_some_and(|between| {
                between.contains("\tgive_ctx_the_model_credential\n\tsettle_records")
            }),
        "settle_records runs outside the settle pass, or with no model credential"
    );
    ensure!(
        script_function("run_settle")?.contains("timeout --foreground"),
        "a settle run has no time limit"
    );
    Ok(())
}
