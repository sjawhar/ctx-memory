//! `ctx lease run` kills a program that ignores SIGTERM, with its descendant, once its lease has
//! gone unrenewed for too long, and the helpers only that test uses. Linux only: it reads `/proc`
//! and reaps orphans as a subreaper.

use std::ffi::OsString;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration as Wait, Instant};

use anyhow::{anyhow, Context as _, Result};
use chrono::{Duration, Utc};
use ctx_memory::lease::{run_with, Clock, Lease};

use crate::fixtures::{frozen, proc_file, remove, running, wait_for, wait_until, Cloud, BUCKET};
use crate::support::scratch;

/// How a run ended, as the thread that ran it hands it over, or that it had not yet.
type Ended = Result<Result<u8, String>, RecvTimeoutError>;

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

/// How this process's child `pid` ended, reaping it, or `None` while it runs. A process that is
/// not this process's child is an error.
fn reap(pid: &str) -> Result<Option<ExitStatus>> {
    let pid: libc::pid_t = pid
        .parse()
        .with_context(|| format!("reading pid {pid:?}"))?;
    let mut status = 0;
    match unsafe { libc::waitpid(pid, &raw mut status, libc::WNOHANG) } {
        0 => Ok(None),
        reaped if reaped == pid => Ok(Some(ExitStatus::from_raw(status))),
        _ => Err(std::io::Error::last_os_error()).with_context(|| format!("reaping {pid}")),
    }
}

/// The program [`lease_loss_force_kills_a_term_ignoring_program_and_its_descendant`] runs in
/// `dir`. It writes `term` on SIGTERM and runs on, and starts a descendant in its process group
/// that ignores SIGTERM and appends to `activity` 20 times a second. It then ignores every other
/// signal whose default action ends a process, the standard ones and the real-time range, so only
/// SIGKILL can end it. The descendant starts from a subshell that exits at once, so the process
/// `test`, which reaps orphans, is its parent and the only one that can read its wait status: a
/// shell that waited for it could reap it first. Both loops end once `test` is gone, so a test
/// that fails early leaves nothing running.
fn force_kill_program(dir: &Path, test: u32) -> Vec<OsString> {
    let ignored = [
        libc::SIGHUP,
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGABRT,
        libc::SIGBUS,
        libc::SIGFPE,
        libc::SIGUSR1,
        libc::SIGSEGV,
        libc::SIGUSR2,
        libc::SIGPIPE,
        libc::SIGALRM,
        libc::SIGSTKFLT,
        libc::SIGXCPU,
        libc::SIGXFSZ,
        libc::SIGVTALRM,
        libc::SIGPROF,
        libc::SIGIO,
        libc::SIGPWR,
        libc::SIGSYS,
    ]
    .into_iter()
    .chain(libc::SIGRTMIN()..=libc::SIGRTMAX())
    .map(|signal| signal.to_string())
    .collect::<Vec<_>>()
    .join(" ");
    let descendant = format!(
        "trap \"\" TERM; echo $$ > descendant; while kill -0 {test} 2>/dev/null; do echo alive >> activity; sleep 0.05; done"
    );
    let script = format!(
        "cd '{}' && trap 'echo term > term' TERM; (sh -c '{descendant}' &); trap '' {ignored}; echo $$ > pid; while kill -0 {test} 2>/dev/null; do sleep 0.1; done",
        dir.display()
    );
    ["sh", "-c", script.as_str()].map(Into::into).to_vec()
}

/// How long after this test's clock move a supervisor that stops the program correctly may still
/// be stopping it: its first check after the move, a second at most, sends SIGTERM, and the next,
/// another second, kills the program, with a second more for a loaded machine.
const STOPPING: Wait = Wait::from_secs(3);

/// When the first write after this test's takeover that names an older generation arrived, and
/// the generation it named. The takeover returned at `took` and wrote generation `taken`; only the
/// supervisor holds an older one, and its renewal, 30 s after it took the lease, is such a write.
/// Storage refuses it, since the lease has moved on, and the supervisor then kills the program at
/// once, with no SIGTERM and no grace, as it must once another copy holds the lease.
fn refused_renewal(cloud: &Cloud, took: Instant, taken: i64) -> Result<Option<(Instant, i64)>> {
    Ok(cloud
        .storage
        .writes()?
        .iter()
        .filter(|write| write.at > took)
        .find_map(|write| {
            let named = write.parameter("ifGenerationMatch")?.parse::<i64>().ok()?;
            (named < taken).then_some((write.at, named))
        }))
}

/// Whether a renewal refused at `refused` came no later than [`STOPPING`] after this test's clock
/// move at `moved`, while a supervisor that stops the program correctly may still have been
/// stopping it, or before the move. The refusal's kill may then have come first, so the run cannot
/// show the stop before takeover, and this test stalled until the renewal was due.
fn within_stop(refused: Instant, moved: Instant) -> bool {
    refused <= moved + STOPPING
}

/// The failure for the program of
/// [`lease_loss_force_kills_a_term_ignoring_program_and_its_descendant`] when it never saw
/// SIGTERM, from the supervisor's renewal that storage refused after this test's takeover
/// ([`refused_renewal`]). A refusal [`within_stop`] of the clock move (`moved`) means this test
/// stalled until the renewal was due, which came before the supervisor's checks after the move
/// could send SIGTERM. A later refusal came when the supervisor should already have sent SIGTERM
/// at its first check after the move, once a second: either its thread stalled past that check or
/// it sent no SIGTERM there, and both are named. With no refused write, `error` stands.
fn no_sigterm(
    error: anyhow::Error,
    cloud: &Cloud,
    took: Instant,
    taken: i64,
    moved: Instant,
    ended: &Ended,
) -> anyhow::Error {
    let Ok(Some((refused, named))) = refused_renewal(cloud, took, taken) else {
        return error;
    };
    let after_takeover = refused.duration_since(took);
    if within_stop(refused, moved) {
        let around_move = if refused <= moved {
            format!("{:?} before", moved.duration_since(refused))
        } else {
            format!("{:?} after", refused.duration_since(moved))
        };
        return anyhow!(
            "this test stalled until the supervisor's renewal was due, 30 s after it took the lease: the renewal arrived {after_takeover:?} after the takeover and {around_move} the clock move, not later than the {STOPPING:?} after the move a supervisor that stops the program correctly may take to send SIGTERM and kill it, naming generation {named} where the takeover had written {taken}. Storage refused it, so the supervisor killed the program at once with no SIGTERM, as it must once another copy holds the lease (the run ended {ended:?}). The shutdown grace this test checks was never reached: {error:#}"
        );
    }
    anyhow!(
        "the program saw no SIGTERM. The supervisor's renewal, due 30 s after it took the lease, arrived {after_takeover:?} after this test's takeover and {:?} after its clock move, naming generation {named} where the takeover had written {taken}, and storage refused it (the run ended {ended:?}). The supervisor's first check after the move, at most a second after it, should have sent SIGTERM: either its thread stalled past that check, or it sent no SIGTERM there: {error:#}",
        refused.duration_since(moved)
    )
}

/// The failure of the wait for the program `pid` and its descendant to exit, `error`, with which of
/// them still runs.
fn still_running(error: &anyhow::Error, pid: &str, descendant: &str) -> anyhow::Error {
    let state = |process: &str| {
        running(process).map_or_else(
            |error| format!("unreadable ({error:#})"),
            |alive| if alive { "running" } else { "gone" }.to_owned(),
        )
    };
    anyhow!(
        "{error:#}: the program is {}, the descendant {}",
        state(pid),
        state(descendant)
    )
}

/// The failure for a run that returned after the supervisor's renewal was refused at `refused`,
/// naming generation `named`, whose kill may then have ended the run rather than the supervisor's
/// stop before takeover. A refusal later than [`within_stop`] of the clock move at `moved` came
/// when a correct supervisor would already have stopped the program, so the stop before takeover
/// did not happen. One within it means this test stalled until the renewal was due, and the run
/// cannot show which stop came first.
fn stopped_by_refusal(
    refused: Instant,
    named: i64,
    took: Instant,
    taken: i64,
    moved: Instant,
    returned: Instant,
) -> anyhow::Error {
    let after_takeover = refused.duration_since(took);
    let before_return = returned.duration_since(refused);
    if within_stop(refused, moved) {
        return anyhow!(
            "this test stalled until the supervisor's renewal was due, 30 s after it took the lease: the renewal arrived {after_takeover:?} after the takeover and {:?} after the clock move, naming generation {named} where the takeover had written {taken}, and storage refused it {before_return:?} before the run returned. A supervisor that stops the program before takeover needs up to {STOPPING:?} after the move, so this run cannot show whether it did or the refusal's kill ended the run",
            refused.saturating_duration_since(moved)
        );
    }
    anyhow!(
        "the program was stopped only when its renewal was refused, not before takeover: the supervisor's renewal arrived {after_takeover:?} after this test's takeover, naming generation {named} where the takeover had written {taken}, and storage refused it {before_return:?} before the run returned"
    )
}

/// A lease that goes unrenewed for 88 seconds gets its program SIGTERM and the shutdown grace;
/// a program that ignores the SIGTERM is killed with its descendant once the grace ends. The
/// supervisor runs in this process with a clock the test moves: 88 seconds on, so the lease is
/// lost by age, and once the program has seen SIGTERM, to 3 seconds before takeover, so the grace
/// ends within a second instead of 30. Renewals come every 30 seconds, after this test is over,
/// so another copy's takeover meanwhile never refuses one, unless the test stalls past the first:
/// then the program gets no grace at all, as a refused write must
/// (`a_taken_over_lease_kills_the_program_before_its_term_trap_writes`), and the test fails
/// naming the stall ([`no_sigterm`]). The run must end by the supervisor's own stop before
/// takeover, not by the kill a refused renewal brings, which ends a supervisor that gave the whole
/// grace ([`stopped_by_refusal`]). Whether the run killed both processes is read from the kernel
/// the moment it returns: each must be gone, a zombie, or have SIGKILL pending. The test then
/// waits for both to exit, since a loaded machine can be slow to run a killed process. The program
/// ignores every signal but SIGKILL that would end it, so the run ends only if SIGKILL reached it;
/// this process reaps the descendant, whose wait status must name SIGKILL.
#[test]
fn lease_loss_force_kills_a_term_ignoring_program_and_its_descendant() -> Result<()> {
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
    let took = Instant::now();
    let (taken, _) = cloud.held_by("ingest")?;
    skew.store(88, Ordering::SeqCst);
    let moved = Instant::now();
    let terminated = wait_for(&dir.join("term"), 30);
    let started = Instant::now();
    skew.store(117, Ordering::SeqCst);
    let ended: Ended = receive.recv_timeout(if terminated.is_ok() {
        Wait::from_secs(60)
    } else {
        Wait::ZERO
    });
    let returned = Instant::now();
    // These readings come before this test kills anything itself: they show whether either
    // process could still run once the run returned.
    let killed_on_return = killed(&pid).and_then(|parent| Ok((parent, killed(&descendant)?)));
    if ended.is_err() {
        kill_group(&pid);
    }
    supervisor
        .join()
        .map_err(|_| anyhow!("the supervisor panicked"))?;
    terminated.map_err(|error| no_sigterm(error, &cloud, took, taken, moved, &ended))?;
    let elapsed = started.elapsed();
    let (parent_killed, descendant_killed) = killed_on_return?;
    // A killed process exits once the kernel next runs it, however long a loaded machine takes.
    let exited = wait_until(30, "forced shutdown left processes running", || {
        Ok(!running(&pid)? && !running(&descendant)?)
    })
    .map_err(|error| still_running(&error, &pid, &descendant));
    let descendant_end = reap(&descendant);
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
    if let Some((refused, named)) =
        refused_renewal(&cloud, took, taken)?.filter(|&(at, _)| at < returned)
    {
        return Err(stopped_by_refusal(
            refused, named, took, taken, moved, returned,
        ));
    }
    assert!(
        parent_killed && descendant_killed,
        "the run returned before it killed the program and its descendant: parent {parent_killed}, descendant {descendant_killed}"
    );
    exited?;
    let descendant_end = descendant_end?;
    assert_eq!(
        descendant_end.and_then(|status| status.signal()),
        Some(libc::SIGKILL),
        "the descendant was not ended by SIGKILL: {descendant_end:?}"
    );
    Ok(())
}
