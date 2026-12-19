//! The cycle runs `ctx settle` by its stamps on the share before it reads the pending windows:
//! the hourly pass when its stamp is older than an hour, and the daily slice of the current UTC
//! hour once that hour while the daily pass is enabled. Each stamp is written only after its
//! run exits 0, and a settle that fails says so and never stops the cycle.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};

use super::fixtures::{remove_scratch, runner, scratch, script_function, write_executable};

/// Runs the runner's `settle_records` under `set -eu`, as the cycle does, with a stand-in `ctx`
/// that logs its arguments to `root/calls`, says it ran, and exits `status`; then prints
/// `the cycle goes on`.
fn settle_records(root: &Path, status: u8) -> Result<Output> {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(root.join("data"))?;
    write_executable(
        &bin.join("ctx"),
        &format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho \"settle: the stand-in ran $*\"\nexit {status}\n",
            root.join("calls").display()
        ),
    )?;
    Command::new("sh")
        .arg("-c")
        .arg(format!(
            "set -eu\n{}\n{}\nsettle_records\necho 'the cycle goes on'\n",
            script_function("run_settle")?,
            script_function("settle_records")?
        ))
        .env("CTX_DATA_DIR", root.join("data"))
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .output()
        .context("running settle_records")
}

/// The argument lists the stand-in `ctx` was run with, one a run.
fn calls(root: &Path) -> Result<Vec<String>> {
    match std::fs::read_to_string(root.join("calls")) {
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

/// Sets the modification time of `path` to `seconds` before now.
fn age(path: &Path, seconds: i64) -> Result<()> {
    let at = chrono::Utc::now().timestamp() - seconds;
    let status = Command::new("touch")
        .arg("-d")
        .arg(format!("@{at}"))
        .arg(path)
        .status()?;
    ensure!(status.success(), "touch -d @{at} failed");
    Ok(())
}

/// The UTC hour as the runner stamps the daily pass with it, and the slice it names.
fn hour_now() -> (String, String) {
    let now = chrono::Utc::now();
    (
        now.format("%Y-%m-%dT%H").to_string(),
        now.format("%H").to_string(),
    )
}

/// The hourly pass runs when its stamp is missing or older than an hour, and the stamp is
/// written after the run exits 0; a stamp younger than an hour runs nothing.
#[test]
fn the_hourly_settle_runs_once_its_stamp_is_an_hour_old() -> Result<()> {
    let root = scratch("settle-hourly-stamp")?;
    let result = (|| -> Result<()> {
        let stamp = root.join("data/settle/hourly");
        let first = settle_records(&root, 0)?;
        ensure!(first.status.success(), "{}", shown(&first));
        ensure!(
            calls(&root)? == ["settle --hourly"],
            "{:?}\n{}",
            calls(&root)?,
            shown(&first)
        );
        ensure!(stamp.exists(), "no hourly stamp after a run that passed");
        ensure!(
            String::from_utf8_lossy(&first.stdout)
                .contains("settle: the stand-in ran settle --hourly"),
            "{}",
            shown(&first)
        );

        let fresh = settle_records(&root, 0)?;
        ensure!(fresh.status.success(), "{}", shown(&fresh));
        ensure!(
            calls(&root)?.len() == 1,
            "a fresh stamp ran it again: {:?}",
            calls(&root)?
        );

        age(&stamp, 3599)?;
        settle_records(&root, 0)?;
        ensure!(
            calls(&root)?.len() == 1,
            "a stamp under an hour old ran it: {:?}",
            calls(&root)?
        );

        age(&stamp, 3601)?;
        let stale = settle_records(&root, 0)?;
        ensure!(stale.status.success(), "{}", shown(&stale));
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

/// The daily pass runs only while `settle/daily-enabled` exists, once each UTC hour, over that
/// hour's slice, and its stamp names the hour it ran in.
#[test]
fn the_daily_settle_runs_once_each_utc_hour_while_enabled() -> Result<()> {
    let root = scratch("settle-daily-stamp")?;
    let result = (|| -> Result<()> {
        let off = settle_records(&root, 0)?;
        ensure!(off.status.success(), "{}", shown(&off));
        ensure!(
            !calls(&root)?.iter().any(|call| call.contains("--daily")),
            "the daily pass ran while not enabled: {:?}",
            calls(&root)?
        );

        std::fs::write(root.join("data/settle/daily-enabled"), "")?;
        let (hour_before, slice_before) = hour_now();
        let on = settle_records(&root, 0)?;
        let (hour_after, slice_after) = hour_now();
        ensure!(on.status.success(), "{}", shown(&on));
        let daily: Vec<String> = calls(&root)?
            .into_iter()
            .filter(|call| call.contains("--daily"))
            .collect();
        ensure!(
            daily == [format!("settle --daily --slice {slice_before}")]
                || daily == [format!("settle --daily --slice {slice_after}")],
            "{daily:?}"
        );
        let stamped = std::fs::read_to_string(root.join("data/settle/daily"))?;
        ensure!(
            stamped.trim() == hour_before || stamped.trim() == hour_after,
            "the daily stamp names {stamped:?}"
        );

        let again = settle_records(&root, 0)?;
        ensure!(again.status.success(), "{}", shown(&again));
        let daily_runs = calls(&root)?
            .iter()
            .filter(|call| call.contains("--daily"))
            .count();
        ensure!(
            daily_runs == 1 || hour_now().0 != hour_after,
            "the daily pass ran twice in one hour: {:?}",
            calls(&root)?
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A settle that fails logs `run-cycle: settle failed:` with why, writes no stamp, and the cycle
/// goes on under `set -eu`; the next cycle runs it again.
#[test]
fn a_failed_settle_does_not_stop_the_cycle() -> Result<()> {
    let root = scratch("settle-failed")?;
    let result = (|| -> Result<()> {
        std::fs::create_dir_all(root.join("data/settle"))?;
        std::fs::write(root.join("data/settle/daily-enabled"), "")?;
        let failed = settle_records(&root, 2)?;
        let stdout = String::from_utf8_lossy(&failed.stdout);
        let stderr = String::from_utf8_lossy(&failed.stderr);
        ensure!(failed.status.success(), "{}", shown(&failed));
        ensure!(
            stdout.ends_with("the cycle goes on\n"),
            "{}",
            shown(&failed)
        );
        ensure!(
            stderr.contains("run-cycle: settle failed: ctx settle --hourly exited 2"),
            "{}",
            shown(&failed)
        );
        ensure!(
            stderr.contains("run-cycle: settle failed: ctx settle --daily"),
            "{}",
            shown(&failed)
        );
        ensure!(
            !root.join("data/settle/hourly").exists() && !root.join("data/settle/daily").exists(),
            "a failed settle wrote a stamp"
        );

        let next = settle_records(&root, 0)?;
        ensure!(next.status.success(), "{}", shown(&next));
        ensure!(
            calls(&root)?.len() == 4,
            "the next cycle did not run both again: {:?}",
            calls(&root)?
        );
        Ok(())
    })();
    remove_scratch(&root)?;
    result
}

/// A cycle settles after the protocol check and before it reads the pending windows, so it
/// settles whether or not a window waits; a maintenance pass, a replay and a review-only run do
/// not.
#[test]
fn the_cycle_settles_before_it_reads_the_pending_windows() -> Result<()> {
    let script = runner("run-cycle.sh")?;
    let protocol = script
        .find("\ncheck_protocol\n")
        .context("run-cycle.sh never calls check_protocol")?;
    let cycle_only = script
        .find("if [ -z \"$pass\" ] && [ -z \"$replay_file\" ] && [ \"$review_only\" != true ]; then\n")
        .context("run-cycle.sh has no cycle-only block")?;
    let settle = script
        .find("\n\tsettle_records\n")
        .context("run-cycle.sh never calls settle_records in a block")?;
    let pending = script
        .find("if pending=\"$(ctx pending --json \"$@\")\"; then")
        .context("run-cycle.sh never reads the pending windows")?;
    assert!(
        protocol < cycle_only,
        "the cycle-only block comes before the protocol check"
    );
    assert!(
        cycle_only < settle,
        "settle_records is not in the cycle-only block"
    );
    assert!(settle < pending, "settle_records comes after ctx pending");
    Ok(())
}
