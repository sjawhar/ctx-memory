//! `ctx lease run`: a program that runs while its role's lease is held, and never beside another
//! copy that holds it.

use std::path::Path;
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

/// The text of `/proc/<pid>/<file>`, or none once the process is gone. A process that goes
/// between the open and the read fails the read with ESRCH, not ENOENT.
fn proc_file(pid: &str, file: &str) -> Result<Option<String>> {
    match std::fs::read_to_string(format!("/proc/{pid}/{file}")) {
        Ok(text) => Ok(Some(text)),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("reading /proc/{pid}/{file}")),
    }
}

fn process_state(pid: &str) -> Result<Option<char>> {
    let Some(stat) = proc_file(pid.trim(), "stat")? else {
        return Ok(None);
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|field| field.chars().next())
        .context("the test process stat has no state")?;
    Ok(Some(state))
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

/// Waits until `done` answers true, for at most `seconds`; `failure` says what did not happen.
fn wait_until(seconds: u64, failure: &str, mut done: impl FnMut() -> Result<bool>) -> Result<()> {
    let deadline = Instant::now() + Wait::from_secs(seconds);
    while !done()? {
        if Instant::now() > deadline {
            bail!("{failure} within {seconds} s");
        }
        std::thread::sleep(Wait::from_millis(50));
    }
    Ok(())
}

/// Waits until `path` exists, for at most `seconds`.
fn wait_for(path: &Path, seconds: u64) -> Result<()> {
    wait_until(
        seconds,
        &format!("{} did not appear", path.display()),
        || Ok(path.exists()),
    )
}

/// Waits until `path` holds a whole line, for at most `seconds`, and answers it without its
/// newline. A shell's `echo $$ > path` creates the file before it writes the line.
fn wait_for_line(path: &Path, seconds: u64) -> Result<String> {
    let mut text = String::new();
    wait_until(
        seconds,
        &format!("{} got no whole line", path.display()),
        || {
            text = match std::fs::read_to_string(path) {
                Ok(text) => text,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()))
                }
            };
            Ok(text.ends_with('\n'))
        },
    )?;
    text.pop();
    Ok(text)
}

/// The size of `path` in bytes; a file not yet created has none.
fn file_size(path: &Path) -> Result<u64> {
    match std::fs::metadata(path) {
        Ok(metadata) => Ok(metadata.len()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error).with_context(|| format!("sizing {}", path.display())),
    }
}

/// Whether the process `pid` can run no more of its own code: it is gone, a zombie, or SIGKILL
/// is pending for it. The kernel queues SIGKILL before `kill` returns, and no process blocks or
/// handles it, but a process acts on it only once the kernel next runs it, which a loaded machine
/// can put off for longer than any fixed wait.
fn killed(pid: &str) -> Result<bool> {
    let Some(status) = proc_file(pid, "status")? else {
        return Ok(true);
    };
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .map(str::trim)
            .with_context(|| format!("the test process status has no {name}"))
    };
    if field("State:")?.starts_with(['Z', 'X']) {
        return Ok(true);
    }
    // The kernel lists pending signals in hexadecimal, signal n at bit n - 1: the thread's own in
    // SigPnd, and in ShdPnd those sent to its whole process, as a process group's are. A thread
    // that starts to exit clears its own SIGKILL, but the whole process's stays until it is reaped.
    let sigkill = 1_u64 << (libc::SIGKILL - 1);
    for pending in ["SigPnd:", "ShdPnd:"] {
        if u64::from_str_radix(field(pending)?, 16)? & sigkill != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the process `pid` is there and not a zombie.
fn running(pid: &str) -> Result<bool> {
    Ok(process_state(pid)?.is_some_and(|state| !matches!(state, 'Z' | 'X')))
}

/// Sends SIGKILL to the process group that `pid` leads, to clean up after a failed check.
fn kill_group(pid: &str) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{pid}")])
        .stderr(Stdio::null())
        .status();
}

/// Makes this process the reaper of every process orphaned below it, so a descendant whose parent
/// has gone becomes this process's child, and its wait status says how it ended.
fn reap_orphans() -> Result<()> {
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(std::io::Error::last_os_error()).context("making the test process a subreaper");
    }
    Ok(())
}

/// How this process's child `pid` ended, reaping it: `signal N`, `exit N`, `running`, or
/// `reaped elsewhere` when it is not, or is no longer, this process's to reap.
fn reap(pid: &str) -> Result<String> {
    let pid: libc::pid_t = pid
        .parse()
        .with_context(|| format!("reading pid {pid:?}"))?;
    let mut status = 0;
    let reaped = unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) };
    if reaped < 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ECHILD) {
            return Ok("reaped elsewhere".to_owned());
        }
        return Err(error).with_context(|| format!("reaping {pid}"));
    }
    Ok(match reaped {
        0 => "running".to_owned(),
        _ if libc::WIFSIGNALED(status) => format!("signal {}", libc::WTERMSIG(status)),
        _ => format!("exit {}", libc::WEXITSTATUS(status)),
    })
}

/// The program [`lease_loss_force_kills_a_term_ignoring_program_and_its_descendant`] runs in
/// `dir`. It writes `term` on SIGTERM and runs on, and starts a descendant in its process group
/// that ignores SIGTERM and appends to `activity` 20 times a second. It then ignores every other
/// signal that ends a process by default, so only SIGKILL can end it. The descendant starts from
/// a subshell that exits at once, so the process `test`, which reaps orphans, is its parent and
/// the only one that can read its wait status: a shell that waited for it could reap it first.
/// Both loops end once `test` is gone, so a test that fails early leaves nothing running.
fn force_kill_program(dir: &Path, test: u32) -> Vec<std::ffi::OsString> {
    let descendant = format!(
        "trap \"\" TERM; echo $$ > descendant; while kill -0 {test} 2>/dev/null; do echo alive >> activity; sleep 0.05; done"
    );
    let script = format!(
        "cd '{}' && trap 'echo term > term' TERM; (sh -c '{descendant}' &); trap '' 1 2 3 4 5 6 7 8 10 11 12 13 14 16 24 25 26 27 29 30 31; echo $$ > pid; while kill -0 {test} 2>/dev/null; do sleep 0.1; done",
        dir.display()
    );
    ["sh", "-c", script.as_str()].map(Into::into).to_vec()
}

/// The failure for the program of
/// [`lease_loss_force_kills_a_term_ignoring_program_and_its_descendant`] when it never saw SIGTERM.
/// The supervisor renews its lease 30 s after it takes it, and sends SIGTERM at its first check,
/// once a second, after the test moves the clock (`moved`). A test that stalls so that the renewal
/// arrives after its takeover and before that SIGTERM has the takeover refuse the renewal; the
/// supervisor then kills the program at once with no SIGTERM, as it must once another copy holds
/// the lease. That case is named, with what the supervisor did; any other keeps `error`.
fn no_sigterm(
    error: anyhow::Error,
    cloud: &Cloud,
    moved: Instant,
    ended: &dyn std::fmt::Debug,
) -> anyhow::Error {
    let holder = |body: &str| {
        serde_json::from_str::<serde_json::Value>(body)
            .ok()
            .and_then(|written| {
                written
                    .get("holder")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
    };
    let (Ok(writes), Ok(Some((current, _)))) =
        (cloud.storage.writes(), cloud.storage.object("ingest"))
    else {
        return error;
    };
    let Some((takeover, taken)) = writes
        .iter()
        .enumerate()
        .find(|(_, write)| holder(&write.body).as_deref() == Some("ingest@takeover"))
    else {
        return error;
    };
    // The supervisor's write after the takeover, naming a generation older than the lease's, so
    // its precondition refused it, and early enough to come before the SIGTERM: 5 s after the
    // clock move leaves a loaded machine four seconds past the supervisor's check.
    let Some(refused) = writes.iter().skip(takeover + 1).find(|write| {
        holder(&write.body).as_deref() != Some("ingest@takeover")
            && write.at <= moved + Wait::from_secs(5)
            && write
                .parameter("ifGenerationMatch")
                .and_then(|named| named.parse::<i64>().ok())
                .is_some_and(|named| named < current)
    }) else {
        return error;
    };
    let around_move = if refused.at <= moved {
        format!("{:?} before", moved.duration_since(refused.at))
    } else {
        format!("{:?} after", refused.at.duration_since(moved))
    };
    anyhow::anyhow!(
        "this test stalled between its takeover and the program's SIGTERM: the supervisor's renewal, due 30 s after it took the lease, arrived {:?} after the takeover and {around_move} the clock move, naming generation {} while the lease was at {current}. Storage refused it, so the supervisor killed the program at once with no SIGTERM, as it must once another copy holds the lease (the run ended {ended:?}). The shutdown grace this test checks was never reached: {error:#}",
        refused.at.saturating_duration_since(taken.at),
        refused.parameter("ifGenerationMatch").unwrap_or_default()
    )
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

fn remove(dir: &Path) -> Result<()> {
    std::fs::remove_dir_all(dir).with_context(|| format!("removing {}", dir.display()))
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
    wait_for(&dir.join("pid"), 30)?;
    let descendant = std::fs::read_to_string(dir.join("descendant"))?;
    assert!(
        process_state(&descendant)?.is_some_and(|state| state != 'Z'),
        "control: the program never started its descendant"
    );
    let signalled = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?;
    let output = finish(child, 30, &dir)?;
    let deadline = Instant::now() + Wait::from_secs(2);
    let still_running = loop {
        let running = process_state(&descendant)?.is_some_and(|state| state != 'Z');
        if !running || Instant::now() >= deadline {
            break running;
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
    wait_for(&dir.join("pid"), 30)?;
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
        wait_for(&control_dir.join("pid"), 30)?;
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
        wait_for(&dir.join("pid"), 30)?;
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
    let running = process_state(&pid)?.is_some_and(|state| state != 'Z');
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
    assert!(!running, "the program outlived the lease it ran under");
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
    wait_for(&dir.join("pid"), 30)?;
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

/// A lease that goes unrenewed for 88 seconds gets its program SIGTERM and the shutdown grace;
/// a program that ignores the SIGTERM is killed with its descendant once the grace ends. The
/// supervisor runs in this process with a clock the test moves: 88 seconds on, so the lease is
/// lost by age, and once the program has seen SIGTERM, to 3 seconds before takeover, so the grace
/// ends within a second instead of 30. Renewals come every 30 seconds, after this test is over,
/// so another copy's takeover meanwhile never refuses one, unless the test stalls past the first:
/// then the program gets no grace at all, as a refused write must
/// ([`a_taken_over_lease_kills_the_program_before_its_term_trap_writes`]), and the test fails
/// naming the stall ([`no_sigterm`]). Whether the run killed both processes is read from the
/// kernel the moment it returns: each must be gone, a zombie, or have SIGKILL pending. The test
/// then waits for both to exit, since a loaded machine can be slow to run a killed process, and
/// checks that the descendant's work has stopped. The program ignores every signal but SIGKILL
/// that would end it, so the run ends only if SIGKILL reached it; this process reaps the
/// descendant, whose wait status must name SIGKILL.
#[test]
fn lease_loss_force_kills_a_term_ignoring_program_and_its_descendant() -> Result<()> {
    use std::sync::atomic::{AtomicI64, Ordering};
    use std::sync::{mpsc, Arc};

    use ctx_memory::lease::{run_with, Clock};

    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }

    let cloud = Cloud::start()?;
    let dir = scratch("lease-run-force-kill")?;
    let skew = Arc::new(AtomicI64::new(0));
    let skewed = Arc::clone(&skew);
    let clock =
        Clock::from_fn(move || Utc::now() + Duration::seconds(skewed.load(Ordering::SeqCst)));
    reap_orphans()?;
    let program = force_kill_program(&dir, std::process::id());
    let (send, receive) = mpsc::channel();
    let supervisor = std::thread::spawn(move || {
        let ended = run_with(Some(BUCKET), "ingest", 3, &program, &clock);
        let _ = send.send(ended.map_err(|error| format!("{error:#}")));
    });
    // The program writes its pid after it starts the descendant, which can write first.
    let pid = wait_for_line(&dir.join("pid"), 30)?;
    let descendant = wait_for_line(&dir.join("descendant"), 30)?;
    let activity = dir.join("activity");
    let seen = file_size(&activity)?;
    wait_until(
        30,
        "the descendant control never did observable work",
        || Ok(file_size(&activity)? > seen),
    )?;
    // Control: before the stop, the readings taken after the run see both processes running and
    // not killed.
    anyhow::ensure!(
        running(&pid)? && running(&descendant)? && !killed(&pid)? && !killed(&descendant)?,
        "control: the program and its descendant did not read as running before the stop"
    );
    let takeover = Lease::acquire_with(
        BUCKET,
        "ingest",
        "ingest@takeover",
        frozen(Utc::now() + Duration::seconds(121)),
    )?;
    skew.store(88, Ordering::SeqCst);
    let moved = Instant::now();
    let terminated = wait_for(&dir.join("term"), 30);
    let started = Instant::now();
    skew.store(117, Ordering::SeqCst);
    let ended = receive.recv_timeout(if terminated.is_ok() {
        Wait::from_secs(60)
    } else {
        Wait::ZERO
    });
    // These readings come before this test kills anything itself: they show whether either
    // process could still run once the run returned.
    let killed_on_return = killed(&pid).and_then(|parent| Ok((parent, killed(&descendant)?)));
    if ended.is_err() {
        kill_group(&pid);
    }
    supervisor
        .join()
        .map_err(|_| anyhow::anyhow!("the supervisor panicked"))?;
    terminated.map_err(|error| no_sigterm(error, &cloud, moved, &ended))?;
    let elapsed = started.elapsed();
    let (parent_killed, descendant_killed) = killed_on_return?;
    // A killed process exits once the kernel next runs it, however long a loaded machine takes.
    let exited = wait_until(30, "forced shutdown left processes running", || {
        Ok(!running(&pid)? && !running(&descendant)?)
    });
    let parent_running = running(&pid)?;
    let descendant_running = running(&descendant)?;
    let written = file_size(&activity)?;
    std::thread::sleep(Wait::from_millis(200));
    let written_later = file_size(&activity)?;
    let descendant_end = reap(&descendant)?;
    if exited.is_err() {
        kill_group(&pid);
    }
    takeover.check()?;
    remove(&dir)?;
    assert_eq!(ended, Ok(Ok(1)), "the run did not end as a lost lease");
    assert!(
        elapsed < Wait::from_secs(15),
        "the program had the whole shutdown grace instead of being killed before takeover: {elapsed:?}"
    );
    assert!(
        parent_killed && descendant_killed,
        "the run returned before it killed the program and its descendant: parent {parent_killed}, descendant {descendant_killed}"
    );
    assert!(!parent_running && !descendant_running, "forced shutdown left processes running: parent {parent_running}, descendant {descendant_running}");
    assert_eq!(
        descendant_end,
        format!("signal {}", libc::SIGKILL),
        "the descendant was not ended by SIGKILL"
    );
    assert_eq!(
        written, written_later,
        "the descendant kept working after forced shutdown"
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
