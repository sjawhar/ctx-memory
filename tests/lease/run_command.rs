//! `ctx lease run`: a program that runs while its role's lease is held, and never beside another
//! copy that holds it.

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration as Wait, Instant};

use anyhow::{bail, Context as _, Result};
use chrono::{Duration, Utc};
use ctx_memory::lease::Lease;

use crate::fixtures::{frozen, process_state, remove, running, wait_for_pid, Cloud, BUCKET};
use crate::support::{binary, scratch};

/// How long, in seconds, a `ctx lease run` may take to take its lease, start its program and
/// have it write its pid. It usually takes a second; under a 5% CPU quota with 16 busy
/// processes beside it, one start took over 30 s. The wait ends as soon as the pid is written.
const STARTED: u64 = 120;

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

fn cpu_ticks(pid: &str) -> Result<u64> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
    let mut fields = stat
        .rsplit_once(')')
        .context("the test process stat has no command")?
        .1
        .split_whitespace();
    let user: u64 = fields
        .nth(11)
        .context("the test process stat has no user CPU time")?
        .parse()?;
    let system: u64 = fields
        .next()
        .context("the test process stat has no system CPU time")?
        .parse()?;
    Ok(user + system)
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

#[test]
fn lease_run_runs_the_program_and_releases_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
        wait_for_pid(&dir.join("pid"), STARTED)?;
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

#[test]
fn lease_run_does_not_leave_termination_signals_blocked_in_the_program() -> Result<()> {
    let dir = scratch("lease-run-signal-mask")?;
    let output = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", "kill -TERM $$; echo survived"],
        &[],
    )
    .output()?;
    remove(&dir)?;

    assert_eq!(
        output.status.code(),
        Some(143),
        "the program survived its own SIGTERM: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(output.stdout.is_empty(), "the program ran past SIGTERM");
    Ok(())
}

#[test]
fn lease_run_stops_descendants_before_releasing_a_signalled_programs_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-descendant")?;
    let child = lease_run(
        &dir,
        &[
            "ingest",
            "--",
            "sh",
            "-c",
            "trap 'exit 143' TERM; sleep 300 >/dev/null 2>&1 & echo $! > descendant; echo $$ > pid; wait",
        ],
        &cloud.environment(),
    )
    .spawn()?;
    wait_for_pid(&dir.join("pid"), STARTED)?;
    let descendant = std::fs::read_to_string(dir.join("descendant"))?;
    assert!(
        running(&descendant)?,
        "control: the program never started its descendant"
    );
    let signalled = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let output = finish(child, 30, &dir)?;
    let deadline = Instant::now() + Wait::from_secs(2);
    let still_running = loop {
        let alive = running(&descendant)?;
        if !alive || Instant::now() >= deadline {
            break alive;
        }
        std::thread::sleep(Wait::from_millis(20));
    };
    if still_running {
        Command::new("kill")
            .args(["-KILL", descendant.trim()])
            .status()?;
    }
    let object = cloud.storage.object("ingest")?;
    remove(&dir)?;

    assert!(signalled.success(), "the test did not signal ctx lease run");
    assert_eq!(output.status.code(), Some(143), "{}", stderr_of(&output));
    assert!(
        object.is_none(),
        "the stopped program's lease was not released"
    );
    assert!(
        !still_running,
        "the lease was released while a descendant of its program was still running"
    );
    Ok(())
}

#[test]
fn an_unleased_program_still_waits_between_polls_after_the_renewal_interval() -> Result<()> {
    let dir = scratch("lease-run-unleased-poll")?;
    let child = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", "echo $$ > pid; exec sleep 300"],
        &[],
    )
    .spawn()?;
    wait_for_pid(&dir.join("pid"), STARTED)?;
    let pid = child.id().to_string();
    assert!(
        process_state(&pid)?.is_some(),
        "control: the supervisor did not start"
    );
    std::thread::sleep(Wait::from_secs(31));
    let mut control = Command::new("sh")
        .args(["-c", "while :; do :; done"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let measured = (|| -> Result<(u64, u64)> {
        let control_pid = control.id().to_string();
        let control_start = cpu_ticks(&control_pid)?;
        let supervisor_start = cpu_ticks(&pid)?;
        std::thread::sleep(Wait::from_secs(2));
        Ok((
            cpu_ticks(&control_pid)? - control_start,
            cpu_ticks(&pid)? - supervisor_start,
        ))
    })();
    let stopped = control.kill();
    let reaped = control.wait();
    let signalled = Command::new("kill").args(["-TERM", &pid]).status()?;
    let output = finish(child, 30, &dir)?;
    remove(&dir)?;
    stopped?;
    reaped?;
    let (control_ticks, supervisor_ticks) = measured?;

    assert!(signalled.success(), "the test did not stop the supervisor");
    assert_eq!(output.status.code(), Some(143), "{}", stderr_of(&output));
    assert!(
        control_ticks >= 4,
        "UNKNOWN: the busy-process control used only {control_ticks} CPU ticks"
    );
    assert!(
        supervisor_ticks <= (control_ticks / 10).max(2),
        "the unleased supervisor busy-spun: {supervisor_ticks} CPU ticks versus the busy control's {control_ticks}"
    );
    Ok(())
}

/// The holder checks its lease every 30 seconds while the program runs. Once another copy has
/// taken it over, the program is stopped, and the run fails.
#[test]
fn lease_run_stops_the_program_when_the_lease_is_lost() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
        wait_for_pid(&dir.join("pid"), STARTED)?;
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

/// `echo $$ > pid` creates the file before it writes the pid, so a pid file that exists may
/// still be empty, and a program killed in between leaves it empty for good. The takeover test
/// below waited only for the file, read an empty pid, and so read `/proc//stat`, which is
/// `/proc/stat`: it failed under a CPU quota with `the test process stat has no state`. The
/// tests now wait for a written pid, and an empty one is refused by name.
#[test]
fn a_pid_file_counts_once_its_pid_is_written() -> Result<()> {
    let dir = scratch("lease-run-pid-file")?;
    let path = dir.join("pid");
    std::fs::write(&path, "")?;
    let empty = wait_for_pid(&path, 1);
    std::fs::write(&path, format!("{}\n", std::process::id()))?;
    let written = wait_for_pid(&path, 1);
    let unnamed = process_state("");
    remove(&dir)?;

    anyhow::ensure!(empty.is_err(), "an empty pid file counted as a written pid");
    written.context("a written pid file did not count")?;
    let refused = format!(
        "{:#}",
        unnamed
            .err()
            .context("an empty pid was read as a process")?
    );
    assert!(refused.contains("not a process id"), "{refused}");
    Ok(())
}

/// The program [`a_taken_over_lease_kills_the_program_before_its_term_trap_writes`] runs, shaped
/// like `run-cycle.sh`: a SIGTERM ends the session it waits for, and the script then goes on to
/// write a disposition ledger line and move the marker, each a file in its directory.
const WRITES_AFTER_TERM: &str = "trap 'kill -TERM \"$session\" 2>/dev/null || :' TERM; \
    sleep 300 & session=$!; echo $$ > pid; \
    wait \"$session\" || :; while kill -0 \"$session\" 2>/dev/null; do wait \"$session\" || :; done; \
    echo '{\"pointer\":\"echo:C0EXAMPLE01/1\"}' >> ledger.jsonl; echo 'advance w1' >> moves";

/// A renewal whose write Cloud Storage refused means another copy already holds the role, so
/// nothing the program does after that is this copy's to do: it and everything it started are
/// killed at once, with no shutdown grace in which a TERM trap writes a ledger line or moves the
/// marker. The control: the same program, sent SIGTERM while its lease is held, writes both.
#[test]
fn a_taken_over_lease_kills_the_program_before_its_term_trap_writes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let control_dir = scratch("lease-run-term-writes")?;
    let control = lease_run(
        &control_dir,
        &["ingest", "--", "sh", "-c", WRITES_AFTER_TERM],
        &cloud.environment(),
    )
    .spawn()?;
    let signalled = (|| -> Result<()> {
        wait_for_pid(&control_dir.join("pid"), STARTED)?;
        let status = Command::new("kill")
            .args(["-TERM", &control.id().to_string()])
            .status()?;
        if !status.success() {
            bail!("kill -TERM {} failed: {status}", control.id());
        }
        Ok(())
    })();
    let controlled = finish(
        control,
        if signalled.is_ok() { 30 } else { 0 },
        &control_dir,
    );
    let control_wrote = (
        control_dir.join("ledger.jsonl").exists(),
        control_dir.join("moves").exists(),
    );
    remove(&control_dir)?;
    signalled?;
    let controlled = controlled?;
    assert!(
        control_wrote == (true, true),
        "control: the program did not write after SIGTERM (ledger, moves): {control_wrote:?}; {}",
        stderr_of(&controlled)
    );

    let dir = scratch("lease-run-taken-over")?;
    let child = lease_run(
        &dir,
        &["ingest", "--", "sh", "-c", WRITES_AFTER_TERM],
        &cloud.environment(),
    )
    .spawn()?;
    let taken = (|| -> Result<Lease> {
        wait_for_pid(&dir.join("pid"), STARTED)?;
        Lease::acquire_with(
            BUCKET,
            "ingest",
            "ingest@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        )
    })();
    let finished = finish(child, if taken.is_ok() { 45 } else { 0 }, &dir);
    std::thread::sleep(Wait::from_millis(200));
    let wrote = (
        dir.join("ledger.jsonl").exists(),
        dir.join("moves").exists(),
    );
    let pid = std::fs::read_to_string(dir.join("pid")).unwrap_or_default();
    let alive = running(&pid)?;
    remove(&dir)?;
    let takeover = taken?;
    let output = finished?;
    takeover.check()?;
    let stderr = stderr_of(&output);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("lease: lost the ingest lease") && stderr.contains("taken over"),
        "the line naming the takeover is missing: {stderr}"
    );
    assert!(
        wrote == (false, false),
        "the program wrote after another copy took its lease (ledger, moves): {wrote:?}"
    );
    assert!(!alive, "the program outlived the lease it ran under");
    Ok(())
}

#[test]
fn slow_ownership_reads_do_not_postpone_the_local_stop_deadline() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    use crate::support::fake_http::{self, Response};

    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }

    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-slow-ownership")?;
    let reads = Arc::new(AtomicUsize::new(0));
    let writes = Arc::new(AtomicUsize::new(0));
    let observed_reads = Arc::clone(&reads);
    let storage = cloud.storage.url();
    let client = reqwest::blocking::Client::new();
    let endpoint = fake_http::serve("slow lease storage", move |request, _| {
        if request.method == "GET" && observed_reads.fetch_add(1, Ordering::SeqCst) > 0 {
            std::thread::sleep(Wait::from_secs(18));
        }
        if request.method == "POST" && writes.fetch_add(1, Ordering::SeqCst) > 0 {
            return Ok(Response::json(503, r#"{"error":"renewal unavailable"}"#));
        }
        let response = client
            .request(
                request.method.parse()?,
                format!("{storage}{}", request.target),
            )
            .header("Authorization", "Bearer test")
            .body(request.body.clone())
            .send()?;
        Ok(Response::json(response.status().as_u16(), response.text()?))
    })?;
    let mut environment = cloud.environment();
    environment.retain(|(key, _)| key != "CTX_STORAGE_URL");
    environment.push(("CTX_STORAGE_URL".to_owned(), format!("http://{endpoint}")));
    let child = lease_run(
        &dir,
        &[
            "ingest",
            "--",
            "sh",
            "-c",
            "trap 'exit 0' TERM; echo $$ > pid; while :; do sleep 0.1; done",
        ],
        &environment,
    )
    .spawn()?;
    wait_for_pid(&dir.join("pid"), STARTED)?;
    let started = Instant::now();
    let control_started = Instant::now();
    let control = reqwest::blocking::Client::new()
        .get(format!("http://{endpoint}/storage/v1/b/{BUCKET}/o/ingest"))
        .send()?;
    assert!(control.status().is_success());
    assert!(
        control_started.elapsed() >= Wait::from_secs(18),
        "the slow-read control did not block"
    );
    let output = finish(child, 74, &dir);
    let elapsed = started.elapsed();
    remove(&dir)?;
    let output = output?;
    assert_eq!(output.status.code(), Some(1), "{}", stderr_of(&output));
    assert!(
        elapsed < Wait::from_secs(92),
        "the local stop deadline moved behind an ownership read: {elapsed:?}"
    );
    assert_eq!(
        reads.load(Ordering::SeqCst),
        2,
        "the supervisor waited on ownership reads instead of its local renewal deadline"
    );
    Ok(())
}

#[test]
fn lease_run_without_a_bucket_runs_the_program_unleased() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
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
