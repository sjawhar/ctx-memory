//! `ctx lease run`: a program that runs only while this copy holds its role's lease.
//!
//! A scheduled job that a platform can start twice at once, such as the ingest cycle, runs its
//! program under the lease of its role, so two copies never run beside each other. The program
//! is started once the lease is taken, its renewal state is checked every second while it runs,
//! and it is given up once the program has exited. A program whose lease another copy took over
//! is killed at once, with every process it started, since the role is already that copy's. One
//! whose lease went unrenewed too long is stopped: SIGTERM, then SIGKILL to every process it
//! started within 30 seconds and before lease takeover.
//!
//! The signals that stop a job (SIGTERM, SIGINT, SIGHUP) are passed on to the program, which
//! decides how it stops. They are blocked in every thread of this process, and a thread of their
//! own takes each with `sigwait` and hands it to the thread that waits for the program, so none
//! of them can arrive between two steps and be lost. `sigwait` is POSIX, so this works on Linux
//! and macOS alike. The kernel sends the first process of a container no signal that process has
//! no handler for, and a blocked signal it waits for reaches it all the same.

use std::ffi::OsString;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use super::{bucket, holder_name, ChangedWhileTaken, Clock, HeldElsewhere, Lease, TakenOver};
use crate::redact::one_line;

/// How long a program whose lease went unrenewed has to stop after SIGTERM before it is killed.
const STOP_GRACE: Duration = Duration::from_secs(30);

/// The longest a wait for a signal lasts, so a program's exit is seen even when its SIGCHLD is
/// not.
const POLL: Duration = Duration::from_secs(1);

/// Runs `program` while this copy holds `role`'s lease, and answers the status to exit with:
/// the program's own, 128 plus the signal that stopped it, `held_status` when another copy holds
/// the lease (the program is not started), or 1 when the lease cannot be taken or is lost.
/// Without `CTX_LEASE_BUCKET` the program runs with no lease, as every local command does.
///
/// # Errors
///
/// Returns an error when `role` is not one name, or the program cannot be started.
pub fn run(role: &str, held_status: u8, program: &[OsString]) -> Result<u8> {
    run_with(
        bucket().as_deref(),
        role,
        held_status,
        program,
        &Clock::system(),
    )
}

/// Runs `program` as [`run`] does, with its lease taken in `bucket` (with none, the program runs
/// unleased) and its age judged by `clock`. A test hands in a clock it moves itself, so the
/// minute and a half an unrenewed lease takes to be lost costs it seconds.
///
/// # Errors
///
/// As [`run`].
pub fn run_with(
    bucket: Option<&str>,
    role: &str,
    held_status: u8,
    program: &[OsString],
    clock: &Clock,
) -> Result<u8> {
    if !one_name(role) {
        bail!(
            "the lease role must be one name of lowercase letters, digits and '-' that starts with a letter, at most 63 characters: got {role:?}"
        );
    }
    let (first, arguments) = program
        .split_first()
        .ok_or_else(|| anyhow!("ctx lease run needs a program after --"))?;
    let name = Path::new(first)
        .file_name()
        .map_or_else(|| first.to_string_lossy(), |name| name.to_string_lossy())
        .into_owned();
    let signals = Signals::block()?;
    let lease = match bucket {
        None => None,
        Some(bucket) => match take(bucket, role, clock) {
            Taken::Held(lease) => Some(lease),
            Taken::Elsewhere(holder) => {
                eprintln!("lease: the {role} lease is held by {holder}; not starting {name}");
                return Ok(held_status);
            }
            Taken::Failed(why) => {
                eprintln!("lease: could not take the {role} lease ({why}); not starting {name}");
                return Ok(1);
            }
        },
    };
    let mut command = Command::new(first);
    command.args(arguments).process_group(0);
    let previous = signals.previous;
    // Only async-signal-safe calls run between fork and exec. The program must not inherit the
    // supervisor's blocked signals: exec preserves the mask, even for a default signal action.
    unsafe {
        command.pre_exec(move || {
            if libc::sigprocmask(libc::SIG_SETMASK, &raw const previous, std::ptr::null_mut()) != 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = command
        .spawn()
        .map_err(|error| anyhow!("starting {name}: {error}"))?;
    let ended = supervise(child, lease.as_ref(), &signals);
    match ended {
        Ended::Exited(status) => {
            if let Some(lease) = lease {
                if let Err(error) = lease.release() {
                    eprintln!(
                        "lease: could not give the {role} lease back: {}",
                        one_line(&format!("{error:#}"))
                    );
                }
            }
            Ok(exit_code(status))
        }
        Ended::Lost(why) => {
            if let Some(lease) = lease {
                // Keep the takeover delay even after local work stops: a remote request from
                // the program may still be in flight.
                lease.forsake();
            }
            eprintln!("lease: lost the {role} lease ({why}); stopped {name}");
            Ok(1)
        }
    }
}

/// Whether `role` is one name a lease object can carry: a lowercase letter, then at most 62
/// lowercase letters, digits and '-'.
fn one_name(role: &str) -> bool {
    let mut letters = role.chars();
    letters
        .next()
        .is_some_and(|first| first.is_ascii_lowercase())
        && role.len() <= 63
        && letters
            .all(|letter| letter.is_ascii_lowercase() || letter.is_ascii_digit() || letter == '-')
}

/// What one attempt to take a role's lease came to.
enum Taken {
    Held(Lease),
    Elsewhere(String),
    Failed(String),
}

/// Takes `role`'s lease in `bucket`, trying once more when it changed while it was taken.
fn take(bucket: &str, role: &str, clock: &Clock) -> Taken {
    let holder = holder_name(role);
    let mut tries = 0;
    loop {
        tries += 1;
        match Lease::acquire_with(bucket, role, &holder, clock.clone()) {
            Ok(lease) => return Taken::Held(lease),
            Err(error) => {
                if let Some(held) = error.downcast_ref::<HeldElsewhere>() {
                    return Taken::Elsewhere(held.holder().to_owned());
                }
                if tries < 2 && error.downcast_ref::<ChangedWhileTaken>().is_some() {
                    continue;
                }
                return Taken::Failed(one_line(&format!("{error:#}")));
            }
        }
    }
}

/// How the program's run ended.
enum Ended {
    /// The program exited, or a signal ended it, with the lease held throughout.
    Exited(ExitStatus),
    /// The lease was lost, and the program was stopped.
    Lost(String),
}

/// Renewal writes check ownership in the background. Supervision checks only local state, so a
/// slow ownership request cannot move the stop deadline past the time reserved for shutdown.
fn supervise(mut child: Child, lease: Option<&Lease>, signals: &Signals) -> Ended {
    let pid = child_pid(&child);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                // A shell can exit on a signal while its commands still run. They must stop
                // before the lease is returned and another copy starts beside them.
                kill_group(pid);
                return Ended::Exited(status);
            }
            Ok(None) => {}
            Err(error) => {
                return stop(
                    &mut child,
                    pid,
                    lease,
                    signals,
                    format!("waiting for it: {error}"),
                )
            }
        }
        if let Some(lease) = lease {
            if let Err(error) = lease.check_local(STOP_GRACE + 2 * POLL) {
                let why = one_line(&format!("{error:#}"));
                if error.downcast_ref::<TakenOver>().is_some() {
                    // Another copy holds the role now: nothing the program does from here on is
                    // this copy's to do, so it gets no grace to do it in.
                    return kill(&mut child, pid, why);
                }
                return stop(&mut child, pid, Some(lease), signals, why);
            }
        }
        if let Some(signal) = signals.wait(POLL) {
            if signal != libc::SIGCHLD {
                send(pid, signal);
            }
        }
    }
}

/// Stops the program whose lease went unrenewed too long, or that could not be waited for:
/// SIGTERM, and SIGKILL to its whole process group once it has exited or its shutdown budget has
/// passed. The budget leaves room before takeover even when supervision was delayed, and ends at
/// once when a renewal during it finds another copy has taken the lease over. Signals that
/// arrive meanwhile are still passed on.
fn stop(
    child: &mut Child,
    pid: libc::pid_t,
    lease: Option<&Lease>,
    signals: &Signals,
    why: String,
) -> Ended {
    send(pid, libc::SIGTERM);
    let deadline = Instant::now() + STOP_GRACE;
    while matches!(child.try_wait(), Ok(None)) {
        let mut remaining = deadline.saturating_duration_since(Instant::now());
        if let Some(lease) = lease {
            // A renewal refused during the grace means another copy holds the role now, so the
            // program gets no more time to act beside it.
            if lease.taken_over() {
                break;
            }
            let until_takeover = lease
                .until_takeover()
                .map_or_default(|left| left.saturating_sub(2 * POLL));
            remaining = remaining.min(until_takeover);
        }
        if remaining.is_zero() {
            break;
        }
        if let Some(signal) = signals.wait(POLL.min(remaining)) {
            if signal != libc::SIGCHLD {
                send(pid, signal);
            }
        }
    }
    kill_group(pid);
    let _ = child.wait();
    Ended::Lost(why)
}

/// Kills the program whose lease another copy took over, with its whole process group, at once.
fn kill(child: &mut Child, pid: libc::pid_t, why: String) -> Ended {
    kill_group(pid);
    let _ = child.wait();
    Ended::Lost(why)
}

fn kill_group(pid: libc::pid_t) {
    if pid > 0 {
        // The program leads its own process group (`process_group(0)`), so -pid names it and
        // everything it started that is still in it. A group already gone answers ESRCH.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
}

fn child_pid(child: &Child) -> libc::pid_t {
    libc::pid_t::try_from(child.id()).unwrap_or(0)
}

fn send(pid: libc::pid_t, signal: libc::c_int) {
    if pid > 0 {
        // A program that has already exited answers ESRCH, which changes nothing here.
        unsafe { libc::kill(pid, signal) };
    }
}

/// The status a run ends with: the program's exit code, or 128 plus the signal that ended it.
fn exit_code(status: ExitStatus) -> u8 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| 128 + signal))
        .and_then(|code| u8::try_from(code).ok())
        .unwrap_or(1)
}

/// SIGTERM, SIGINT, SIGHUP and SIGCHLD, blocked in this thread and in every thread it starts
/// from now on. A thread of their own takes each with `sigwait`, wherever it was sent, and hands
/// it to [`Self::wait`]. The program's pre-exec hook restores the mask from before this
/// supervisor blocked them.
struct Signals {
    previous: libc::sigset_t,
    received: Receiver<libc::c_int>,
    stopping: Arc<AtomicBool>,
    /// The thread that takes the signals, and its POSIX id, by which it is woken to stop.
    waiter: Option<(JoinHandle<()>, libc::pthread_t)>,
}

/// A thread's POSIX id, which the thread that started it may signal until it joins it. musl
/// spells `pthread_t` as a pointer, which Rust does not move between threads by itself.
struct PosixThread(libc::pthread_t);

// The id is only passed to `pthread_kill`, which takes it from any thread.
unsafe impl Send for PosixThread {}

impl Signals {
    fn block() -> Result<Self> {
        // A zeroed `sigset_t` is a valid value for `sigemptyset` to fill.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut previous: libc::sigset_t = unsafe { std::mem::zeroed() };
        // `set` is a valid `sigset_t` these calls fill.
        unsafe {
            libc::sigemptyset(&raw mut set);
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
                libc::sigaddset(&raw mut set, signal);
            }
        }
        // Both sets outlive the call; the original mask is restored in the child before exec.
        let failed =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, &raw mut previous) };
        if failed != 0 {
            bail!(
                "blocking the signals passed on to the program: {}",
                std::io::Error::from_raw_os_error(failed)
            );
        }
        let (send, received) = mpsc::channel();
        let (started, posix_thread) = mpsc::sync_channel(1);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopping);
        // The thread starts with the signals blocked, as `sigwait` needs.
        let waiter = std::thread::Builder::new()
            .name("lease-signals".to_owned())
            .spawn(move || {
                let _ = started.send(PosixThread(unsafe { libc::pthread_self() }));
                loop {
                    let mut signal: libc::c_int = 0;
                    // `set` is this thread's copy of the blocked set.
                    if unsafe { libc::sigwait(&raw const set, &raw mut signal) } != 0 {
                        break;
                    }
                    let _ = send.send(signal);
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                }
            });
        let started = waiter
            .map_err(|error| anyhow!("{error}"))
            .and_then(|waiter| match posix_thread.recv() {
                Ok(PosixThread(thread)) => Ok((waiter, thread)),
                Err(_) => Err(anyhow!("it stopped as it started")),
            });
        match started {
            Ok(waiter) => Ok(Self {
                previous,
                received,
                stopping,
                waiter: Some(waiter),
            }),
            Err(error) => {
                restore(&previous);
                bail!("starting the thread that takes the program's signals: {error}")
            }
        }
    }

    /// The next of the blocked signals to arrive within `wait`, or `None` when none did.
    fn wait(&self, wait: Duration) -> Option<libc::c_int> {
        match self.received.recv_timeout(wait) {
            Ok(signal) => Some(signal),
            Err(RecvTimeoutError::Timeout) => None,
            // The thread that takes the signals is gone: wait out the time, so a caller that
            // polls still polls once a `wait`.
            Err(RecvTimeoutError::Disconnected) => {
                std::thread::sleep(wait);
                None
            }
        }
    }
}

impl Drop for Signals {
    fn drop(&mut self) {
        // The thread that takes the signals stops at the next one, which this sends it.
        self.stopping.store(true, Ordering::Release);
        if let Some((waiter, thread)) = self.waiter.take() {
            // The thread is not joined yet, so its id still names it; one that has already
            // stopped answers ESRCH, which changes nothing.
            unsafe { libc::pthread_kill(thread, libc::SIGCHLD) };
            let _ = waiter.join();
        }
        // Blocking belongs to this invocation, not its caller or a later run on this thread.
        restore(&self.previous);
        // A signal taken after the last wait is delivered as a pending one would have been once
        // the mask was restored: SIGTERM, SIGINT or SIGHUP with the caller's handling.
        for signal in self.received.try_iter() {
            if signal != libc::SIGCHLD {
                unsafe { libc::raise(signal) };
            }
        }
    }
}

/// Sets this thread's signal mask back to `previous`.
fn restore(previous: &libc::sigset_t) {
    unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, previous, std::ptr::null_mut()) };
}

#[cfg(test)]
mod tests {
    use super::Signals;
    use anyhow::Result;

    /// A signal the waiting thread took after the last wait is raised once when the supervisor
    /// stops, in the stopping thread; one that `wait` already handed over is not raised again.
    /// It clears the raised signal with `sigtimedwait`, which only Linux has.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_signal_taken_after_the_last_wait_is_raised_once_on_drop() -> Result<()> {
        use std::time::{Duration, Instant};

        let seen = std::thread::spawn(|| -> Result<Vec<(bool, bool)>> {
            let mut hup: libc::sigset_t = unsafe { std::mem::zeroed() };
            unsafe {
                libc::sigemptyset(&raw mut hup);
                libc::sigaddset(&raw mut hup, libc::SIGHUP);
            }
            // This thread blocks SIGHUP itself, so a re-raised SIGHUP stays pending, where the
            // test can see it, instead of ending the test process.
            anyhow::ensure!(
                unsafe {
                    libc::pthread_sigmask(libc::SIG_BLOCK, &raw const hup, std::ptr::null_mut())
                } == 0,
                "blocking SIGHUP in the test thread"
            );
            let pending = || {
                let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
                unsafe { libc::sigpending(&raw mut set) };
                unsafe { libc::sigismember(&raw const set, libc::SIGHUP) == 1 }
            };
            let take = || {
                let none = libc::timespec {
                    tv_sec: 0,
                    tv_nsec: 0,
                };
                unsafe {
                    libc::sigtimedwait(&raw const hup, std::ptr::null_mut(), &raw const none)
                };
            };
            let mut seen = Vec::new();
            for read_before_drop in [false, true] {
                let before = pending();
                let signals = Signals::block()?;
                let thread = signals
                    .waiter
                    .as_ref()
                    .map(|(_, thread)| *thread)
                    .ok_or_else(|| anyhow::anyhow!("no waiting thread"))?;
                unsafe { libc::pthread_kill(thread, libc::SIGHUP) };
                if read_before_drop {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    while signals.wait(Duration::from_millis(100)) != Some(libc::SIGHUP) {
                        anyhow::ensure!(Instant::now() < deadline, "wait never handed SIGHUP over");
                    }
                } else {
                    // Time for the waiting thread to take SIGHUP and hand it over.
                    std::thread::sleep(Duration::from_millis(300));
                }
                drop(signals);
                seen.push((before, pending()));
                take();
            }
            Ok(seen)
        })
        .join()
        .map_err(|_| anyhow::anyhow!("the test thread panicked"))??;
        // (taken after the last wait, handed over by wait): (pending before, pending after drop)
        anyhow::ensure!(seen == [(false, true), (false, false)], "{seen:?}");
        Ok(())
    }

    #[test]
    fn stopping_the_supervisor_restores_the_callers_signal_mask() -> Result<()> {
        let mut initial: libc::sigset_t = unsafe { std::mem::zeroed() };
        let result =
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &raw mut initial) };
        assert_eq!(result, 0, "reading this thread's initial signal mask");
        let mut unblocked = initial;
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            unsafe { libc::sigdelset(&raw mut unblocked, signal) };
        }
        let result = unsafe {
            libc::pthread_sigmask(
                libc::SIG_SETMASK,
                &raw const unblocked,
                std::ptr::null_mut(),
            )
        };
        assert_eq!(result, 0, "unblocking the supervised signals for this test");
        let blocking = Signals::block()?;
        let mut blocked: libc::sigset_t = unsafe { std::mem::zeroed() };
        let observing =
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &raw mut blocked) };
        drop(blocking);
        let mut after: libc::sigset_t = unsafe { std::mem::zeroed() };
        let observed =
            unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, std::ptr::null(), &raw mut after) };
        let restored = unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &raw const initial, std::ptr::null_mut())
        };

        assert_eq!(observing, 0, "reading the mask while the supervisor ran");
        assert_eq!(observed, 0, "reading the mask left by the supervisor");
        assert_eq!(restored, 0, "restoring this thread's original mask");
        for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
            assert_eq!(
                unsafe { libc::sigismember(&raw const blocked, signal) },
                1,
                "control: signal {signal} was not blocked"
            );
            assert_eq!(
                unsafe { libc::sigismember(&raw const after, signal) },
                0,
                "the supervisor left signal {signal} blocked"
            );
        }
        Ok(())
    }

    /// A lease last renewed 88 s ago leaves the program its 30 s grace and two polling intervals
    /// inside the 120 s takeover, so supervision stops it at once, with SIGTERM: the program's TERM
    /// handler says so and exits. The lease's clock stands still, so the renewal age is 88 s
    /// however long a loaded machine takes to start the supervisor, and a supervisor that would
    /// wait for a later age never stops it. A supervisor that sent no SIGTERM would kill the
    /// program only when its grace ran out, and the handler would never speak. The 60 s waits only
    /// keep a broken supervisor from hanging the test.
    #[test]
    fn the_local_stop_deadline_fits_the_grace_inside_takeover() -> Result<()> {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};
        use std::sync::{mpsc, Arc};
        use std::time::{Duration, Instant};

        use anyhow::Context as _;

        use crate::lease::{Clock, Held, Lease, State};

        let now = chrono::Utc::now();
        let held = Arc::new(Held::new(
            "test-leases",
            "ingest",
            "holder",
            Clock::from_fn(move || now),
        )?);
        held.set(State {
            generation: 1,
            renewed_at: now - chrono::Duration::seconds(88),
            lost: None,
            released: false,
        })?;
        let mut child = Command::new("sh")
            .args([
                "-c",
                "trap 'printf \"term\\n\"; exit 0' TERM; printf 'ready\\n'; while :; do sleep 0.1; done",
            ])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = super::child_pid(&child);
        let stdout = child
            .stdout
            .take()
            .context("the child's stdout is absent")?;
        let (observed, observations) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let _ = observed.send(line);
            }
        });
        let ready = observations.recv_timeout(Duration::from_secs(60));
        if !matches!(&ready, Ok(Ok(line)) if line == "ready") {
            super::kill_group(pid);
            let _ = child.wait();
            let _ = reader.join();
            anyhow::bail!("the child was not ready: {ready:?}");
        }
        let (send, receive) = mpsc::channel();
        let started = Instant::now();
        let supervisor = std::thread::spawn(move || -> Result<()> {
            let signals = Signals::block()?;
            let lease = Lease {
                held,
                renewal: None,
            };
            let ended = super::supervise(child, Some(&lease), &signals);
            lease.forsake();
            send.send(matches!(ended, super::Ended::Lost(_)))?;
            Ok(())
        });
        let terminated = observations.recv_timeout(Duration::from_secs(60));
        let ended = receive.recv_timeout(Duration::from_secs(60));
        if ended.is_err() {
            super::kill_group(pid);
        }
        supervisor
            .join()
            .map_err(|_| anyhow::anyhow!("the supervisor panicked"))??;
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("the child observer panicked"))?;
        assert!(
            matches!(&terminated, Ok(Ok(line)) if line == "term"),
            "the program was not sent SIGTERM at renewal age 88 s: {terminated:?} after {:?}",
            started.elapsed()
        );
        assert!(
            ended == Ok(true),
            "the program was not stopped at renewal age 88 s, leaving its 30 s grace and two polling intervals inside the 120 s takeover: {ended:?} after {:?}",
            started.elapsed()
        );
        Ok(())
    }

    /// A poll that finds the renewal age past the stop deadline sends SIGTERM to a program that
    /// ignores it, and a later poll that finds one second left before takeover ends the grace at
    /// once and kills it. The lease's clock is the test's own, an age it sets. Each wait for an
    /// event (the child ready, the first poll, the SIGTERM) only keeps a broken supervisor from
    /// hanging the test. The one bound that decides the test is the 10 s for the kill after the
    /// age reaches 119 s. The SIGTERM comes at age 89 s, past the stop deadline (88 s), so a
    /// grace that is not shortened by the later age still has at least the 29 s that age 89 s
    /// left it (31 s to takeover, less two polls), and the full 30 s if it is never shortened.
    #[test]
    fn a_slow_poll_shortens_the_stop_grace_before_takeover() -> Result<()> {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};
        use std::sync::atomic::{AtomicI64, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        use anyhow::{ensure, Context as _};

        use crate::lease::{Clock, Held, Lease, State};

        let now = chrono::Utc::now();
        let age = Arc::new(AtomicI64::new(87));
        let ticking = Arc::clone(&age);
        let (sampled, readings) = mpsc::channel();
        let mut held = Held::new("test-leases", "ingest", "holder", Clock::system())?;
        held.set(State {
            generation: 1,
            renewed_at: now,
            lost: None,
            released: false,
        })?;
        held.clock = Clock::from_fn(move || {
            let age = ticking.load(Ordering::SeqCst);
            let _ = sampled.send(age);
            now + chrono::Duration::seconds(age)
        });
        let mut child = Command::new("sh")
            .args([
                "-c",
                "trap 'printf \"term\\n\"' TERM; printf 'ready\\n'; while :; do sleep 0.1; done",
            ])
            .stdout(Stdio::piped())
            .process_group(0)
            .spawn()?;
        let pid = super::child_pid(&child);
        let stdout = child
            .stdout
            .take()
            .context("the child's stdout is absent")?;
        let (observed, observations) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().take(2) {
                let _ = observed.send(line);
            }
        });
        let ready = observations.recv_timeout(Duration::from_secs(60));
        if !matches!(&ready, Ok(Ok(line)) if line == "ready") {
            super::kill_group(pid);
            let _ = child.wait();
            let _ = reader.join();
            anyhow::bail!("the TERM-resistant child was not ready: {ready:?}");
        }
        let (send, receive) = mpsc::channel();
        let supervisor = std::thread::spawn(move || -> Result<()> {
            let signals = Signals::block()?;
            let lease = Lease {
                held: Arc::new(held),
                renewal: None,
            };
            let ended = super::supervise(child, Some(&lease), &signals);
            lease.forsake();
            send.send(matches!(ended, super::Ended::Lost(_)))?;
            Ok(())
        });
        let first = readings.recv_timeout(Duration::from_secs(60));
        age.store(89, Ordering::SeqCst);
        let terminated = observations.recv_timeout(Duration::from_secs(60));
        age.store(119, Ordering::SeqCst);
        let ended = receive.recv_timeout(Duration::from_secs(10));
        if ended.is_err() {
            super::kill_group(pid);
        }
        supervisor
            .join()
            .map_err(|_| anyhow::anyhow!("the supervisor panicked"))??;
        reader
            .join()
            .map_err(|_| anyhow::anyhow!("the child observer panicked"))?;
        ensure!(
            first == Ok(87),
            "the initial lease poll was not seen: {first:?}"
        );
        ensure!(
            matches!(&terminated, Ok(Ok(line)) if line == "term"),
            "the overdue poll did not send SIGTERM: {terminated:?}"
        );
        ensure!(
            ended == Ok(true),
            "the grace was not shortened when a slow poll left one second before takeover: {ended:?}"
        );
        Ok(())
    }

    /// A program sent SIGTERM because its lease went unrenewed gets the shutdown grace, which a
    /// TERM handler like run-cycle.sh's uses to write the ledger and move the marker. A renewal
    /// that another copy's takeover refuses during that grace means the role is already the other
    /// copy's, so the grace ends and the program is killed before its handler writes. Control:
    /// with the lease still this copy's, the handler finishes its write.
    ///
    /// The lease's clock stands still at renewal age 88 s, and the handler writes only once the
    /// test lets it (a `go` file), so no wall-time race decides either case: held, the test lets
    /// it and waits for its write; taken over, the test never lets it, and the program's output
    /// must close within 15 s of the takeover, where a grace that ran its course would last 30 s.
    /// The other waits only keep a broken supervisor from hanging the test.
    #[test]
    fn a_takeover_found_during_the_grace_ends_it() -> Result<()> {
        use std::io::{BufRead as _, BufReader};
        use std::os::unix::process::CommandExt as _;
        use std::process::{Command, Stdio};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;

        use anyhow::Context as _;

        use crate::lease::{Clock, Held, Lease, State};

        let mut outcomes = Vec::new();
        for taken_over in [false, true] {
            let now = chrono::Utc::now();
            let held = Arc::new(Held::new(
                "test-leases",
                "ingest",
                "holder",
                Clock::from_fn(move || now),
            )?);
            held.set(State {
                generation: 1,
                renewed_at: now - chrono::Duration::seconds(88),
                lost: None,
                released: false,
            })?;
            let go = std::env::temp_dir().join(format!(
                "ctx-takeover-go-{}-{taken_over}",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&go);
            let mut child = Command::new("sh")
                .args([
                    "-c",
                    "trap 'echo term; while [ ! -e \"$GO\" ]; do sleep 0.1; done; echo ledger-write; exit 0' TERM; echo ready; while :; do sleep 0.1; done",
                ])
                .env("GO", &go)
                .stdout(Stdio::piped())
                .process_group(0)
                .spawn()?;
            let pid = super::child_pid(&child);
            let stdout = child
                .stdout
                .take()
                .context("the child's stdout is absent")?;
            let (observed, observations) = mpsc::channel();
            let reader = std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let _ = observed.send(line);
                }
            });
            let ready = observations.recv_timeout(Duration::from_secs(60));
            let supervised = Arc::clone(&held);
            let supervisor = std::thread::spawn(move || -> Result<()> {
                let signals = Signals::block()?;
                let lease = Lease {
                    held: supervised,
                    renewal: None,
                };
                let _ = super::supervise(child, Some(&lease), &signals);
                lease.forsake();
                Ok(())
            });
            let terminated = observations.recv_timeout(Duration::from_secs(60));
            let outcome = if taken_over {
                held.state()?.lost = Some("it was taken over (test)".to_owned());
                match observations.recv_timeout(Duration::from_secs(15)) {
                    Err(mpsc::RecvTimeoutError::Disconnected) => "killed".to_owned(),
                    other => format!("not killed within 15 s: {other:?}"),
                }
            } else {
                std::fs::write(&go, "")?;
                match observations.recv_timeout(Duration::from_secs(60)) {
                    Ok(Ok(line)) if line == "ledger-write" => "wrote".to_owned(),
                    other => format!("no write: {other:?}"),
                }
            };
            super::kill_group(pid);
            supervisor
                .join()
                .map_err(|_| anyhow::anyhow!("the supervisor panicked"))??;
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("the child observer panicked"))?;
            let _ = std::fs::remove_file(&go);
            anyhow::ensure!(
                matches!(&ready, Ok(Ok(line)) if line == "ready"),
                "the child was not ready: {ready:?}"
            );
            anyhow::ensure!(
                matches!(&terminated, Ok(Ok(line)) if line == "term"),
                "the child was not sent SIGTERM at renewal age 88 s: {terminated:?}"
            );
            outcomes.push(outcome);
        }
        anyhow::ensure!(
            outcomes == ["wrote", "killed"],
            "(held, taken over during the grace): {outcomes:?}, not [\"wrote\", \"killed\"]"
        );
        Ok(())
    }
}
