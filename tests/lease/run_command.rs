//! `ctx lease run`: a program that runs while its role's lease is held, and never beside another
//! copy that holds it.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration as Wait, Instant};

use anyhow::{bail, Context as _, Result};
use chrono::{Duration, Utc};
use ctx_memory::lease::Lease;

use crate::fixtures::{frozen, Cloud, BUCKET};
use crate::support::{binary, scratch};

/// `ctx lease run <arguments…>` started in `dir` with `environment` added, its streams captured.
fn lease_run(dir: &Path, arguments: &[&str], environment: &[(String, String)]) -> Command {
    let mut command = binary();
    command
        .args(["lease", "run"])
        .args(arguments)
        .current_dir(dir)
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("CLOUD_RUN_JOB")
        .envs(environment.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Waits until `path` exists, for at most `seconds`.
fn wait_for(path: &Path, seconds: u64) -> Result<()> {
    let deadline = Instant::now() + Wait::from_secs(seconds);
    while !path.exists() {
        if Instant::now() > deadline {
            bail!("{} did not appear within {seconds} s", path.display());
        }
        std::thread::sleep(Wait::from_millis(50));
    }
    Ok(())
}

/// Waits for `child` to exit, for at most `seconds`. One that does not is killed, with the
/// program whose pid it wrote to `dir/pid` and that program's process group, since the program
/// holds the streams `child` was started with open.
fn finish(mut child: Child, seconds: u64, dir: &Path) -> Result<Output> {
    let deadline = Instant::now() + Wait::from_secs(seconds);
    while child.try_wait()?.is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
            for target in [pid.trim().to_owned(), format!("-{}", pid.trim())] {
                let _ = Command::new("kill")
                    .args(["-KILL", "--", &target])
                    .stderr(Stdio::null())
                    .status();
            }
            let output = child.wait_with_output()?;
            bail!(
                "ctx lease run did not exit within {seconds} s: {}",
                stderr_of(&output)
            );
        }
        std::thread::sleep(Wait::from_millis(100));
    }
    child.wait_with_output().context("reading ctx lease run")
}

fn remove(dir: &PathBuf) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
}

#[test]
fn lease_run_runs_the_program_and_releases_the_lease() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-exit")?;

    let output = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", "exit 7"],
        &cloud.environment(),
    )
    .output()?;

    let writes = cloud.storage.writes()?;
    let object = cloud.storage.object("ingest")?;
    remove(&dir)?;
    assert_eq!(output.status.code(), Some(7), "{}", stderr_of(&output));
    assert_eq!(
        writes
            .first()
            .and_then(|write| write.parameter("ifGenerationMatch")),
        Some("0"),
        "the program ran without taking the ingest lease"
    );
    assert!(
        object.is_none(),
        "the lease object outlived the run: {object:?}"
    );
    Ok(())
}

#[test]
fn lease_run_starts_nothing_while_another_copy_holds_the_role() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-held")?;
    let holder = Lease::acquire(BUCKET, "ingest", "other@host")?;

    let output = lease_run(
        &dir,
        &[
            "ingest",
            "--held-status",
            "0",
            "--",
            "sh",
            "-c",
            "touch ran",
        ],
        &cloud.environment(),
    )
    .output()?;

    let ran = dir.join("ran").exists();
    holder.check()?;
    holder.release()?;
    remove(&dir)?;
    let stderr = stderr_of(&output);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(!ran, "the program ran while another copy held the lease");
    assert!(
        stderr.contains("lease: the ingest lease is held by other@host; not starting sh"),
        "the held line is missing: {stderr}"
    );
    Ok(())
}

#[test]
fn lease_run_held_status_defaults_to_3() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-held-default")?;
    let holder = Lease::acquire(BUCKET, "ingest", "other@host")?;

    let output = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", "touch ran"],
        &cloud.environment(),
    )
    .output()?;

    let ran = dir.join("ran").exists();
    holder.release()?;
    remove(&dir)?;
    assert_eq!(output.status.code(), Some(3), "{}", stderr_of(&output));
    assert!(!ran, "the program ran while another copy held the lease");
    Ok(())
}

#[test]
fn lease_run_forwards_sigterm_to_the_program() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-sigterm")?;
    let child = lease_run(
        &dir,
        &[
            "ingest",
            "--",
            "sh",
            "-c",
            "trap 'echo got > term; exit 9' TERM; echo $$ > pid; while :; do sleep 0.1; done",
        ],
        &cloud.environment(),
    )
    .spawn()?;

    let signalled = (|| -> Result<()> {
        wait_for(&dir.join("pid"), 30)?;
        let status = Command::new("kill")
            .args(["-TERM", &child.id().to_string()])
            .status()?;
        if !status.success() {
            bail!("kill -TERM {} failed: {status}", child.id());
        }
        Ok(())
    })();
    let finished = finish(child, if signalled.is_ok() { 30 } else { 0 }, &dir);
    let term = std::fs::read_to_string(dir.join("term")).unwrap_or_default();
    let object = cloud.storage.object("ingest")?;
    remove(&dir)?;
    signalled?;
    let output = finished?;
    assert_eq!(output.status.code(), Some(9), "{}", stderr_of(&output));
    assert_eq!(term, "got\n", "the program never saw the SIGTERM");
    assert!(
        object.is_none(),
        "the lease object outlived the run: {object:?}"
    );
    Ok(())
}

/// The holder checks its lease every 30 seconds while the program runs. Once another copy has
/// taken it over, the program is stopped, and the run fails.
#[test]
fn lease_run_stops_the_program_when_the_lease_is_lost() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-lost")?;
    let child = lease_run(
        &dir,
        &[
            "ingest",
            "--",
            "sh",
            "-c",
            "echo $$ > pid; while :; do sleep 0.1; done",
        ],
        &cloud.environment(),
    )
    .spawn()?;

    let taken = (|| -> Result<Lease> {
        wait_for(&dir.join("pid"), 30)?;
        Lease::acquire_with(
            BUCKET,
            "ingest",
            "ingest@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        )
    })();
    let finished = finish(child, if taken.is_ok() { 120 } else { 0 }, &dir);
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
    remove(&dir)?;
    let takeover = taken?;
    let output = finished?;
    let still_running = Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()?
        .success();
    takeover.check()?;
    let stderr = stderr_of(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("lease: lost the ingest lease"),
        "the lost line is missing: {stderr}"
    );
    assert!(
        !still_running,
        "the program outlived the lease it ran under"
    );
    Ok(())
}

#[test]
fn lease_run_without_a_bucket_runs_the_program_unleased() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-unleased")?;
    let environment: Vec<(String, String)> = cloud
        .environment()
        .into_iter()
        .filter(|(name, _)| name != "CTX_LEASE_BUCKET")
        .collect();

    let output = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", "touch ran"],
        &environment,
    )
    .output()?;

    let ran = dir.join("ran").exists();
    let requests = cloud.storage.requests()?;
    remove(&dir)?;
    assert_eq!(output.status.code(), Some(0), "{}", stderr_of(&output));
    assert!(ran, "the program did not run");
    assert!(
        requests.is_empty(),
        "a run with no lease bucket asked Cloud Storage for a lease: {requests:?}"
    );
    Ok(())
}

#[test]
fn lease_run_refuses_a_role_that_is_not_one_name() -> Result<()> {
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-role")?;
    let mut outputs = Vec::new();
    for role in ["../x", "", "Ingest", "ingest/x"] {
        outputs.push((
            role,
            lease_run(
                &dir,
                &[role, "--", "sh", "-c", "touch ran"],
                &cloud.environment(),
            )
            .output()?,
        ));
    }

    let ran = dir.join("ran").exists();
    let requests = cloud.storage.requests()?;
    remove(&dir)?;
    for (role, output) in &outputs {
        let stderr = stderr_of(output);
        assert_eq!(output.status.code(), Some(2), "role {role:?}: {stderr}");
        assert!(
            stderr.contains("the lease role must be one name"),
            "role {role:?} was not refused by the role rule: {stderr}"
        );
    }
    assert!(!ran, "a program ran under a role that is not one name");
    assert!(
        requests.is_empty(),
        "a refused role reached Cloud Storage: {requests:?}"
    );
    Ok(())
}
