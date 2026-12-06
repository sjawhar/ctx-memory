//! `ctx lease run`: a program that runs only while this copy holds its role's lease.
//!
//! A scheduled job that a platform can start twice at once, such as the ingest cycle, runs its
//! program under the lease of its role, so two copies never run beside each other. The program
//! is started once the lease is taken, the lease is checked every 30 seconds while it runs, and
//! it is given up once the program has exited. A program whose lease is lost is stopped: SIGTERM,
//! then, 30 seconds later, SIGKILL to every process it started.
//!
//! The signals that stop a job (SIGTERM, SIGINT, SIGHUP) are passed on to the program, which
//! decides how it stops. They are blocked in every thread of this process and taken with
//! `sigtimedwait` in the one thread that waits for the program, so none of them can arrive
//! between two steps and be lost. The kernel sends the first process of a container no signal
//! that process has no handler for, and a blocked signal it waits for reaches it all the same.

use std::ffi::OsString;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};

use super::{bucket, holder_name, ChangedWhileTaken, HeldElsewhere, Lease, RENEW};
use crate::redact::one_line;

/// How long a program whose lease is lost has to stop after SIGTERM before it is killed.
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
    let lease = match bucket() {
        None => None,
        Some(bucket) => match take(&bucket, role) {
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
                // The program is stopped, but what it started may not be: the lease is left to
                // run out rather than freed, as a copy whose check failed leaves it.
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
fn take(bucket: &str, role: &str) -> Taken {
    let holder = holder_name(role);
    let mut tries = 0;
    loop {
        tries += 1;
        match Lease::acquire(bucket, role, &holder) {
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

/// Waits for `child`, passing on each signal that stops a job and checking `lease` every 30
/// seconds. A lease that fails its check stops the program.
fn supervise(mut child: Child, lease: Option<&Lease>, signals: &Signals) -> Ended {
    let pid = child_pid(&child);
    let interval = Duration::from_secs(RENEW.unsigned_abs());
    let mut next_check = Instant::now() + interval;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ended::Exited(status),
            Ok(None) => {}
            Err(error) => {
                return stop(&mut child, pid, signals, format!("waiting for it: {error}"))
            }
        }
        let now = Instant::now();
        if let Some(lease) = lease.filter(|_| now >= next_check) {
            next_check = now + interval;
            if let Err(error) = lease.check() {
                return stop(&mut child, pid, signals, one_line(&format!("{error:#}")));
            }
        }
        let wait = next_check.saturating_duration_since(now).min(POLL);
        if let Some(signal) = signals.wait(wait) {
            if signal != libc::SIGCHLD {
                send(pid, signal);
            }
        }
    }
}

/// Stops the program whose lease is lost: SIGTERM, and SIGKILL to its whole process group once
/// it has exited or [`STOP_GRACE`] has passed, so nothing it started runs on beside the copy
/// that holds the lease now. Signals that arrive meanwhile are still passed on.
fn stop(child: &mut Child, pid: libc::pid_t, signals: &Signals, why: String) -> Ended {
    send(pid, libc::SIGTERM);
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        if let Some(signal) = signals.wait(POLL) {
            if signal != libc::SIGCHLD {
                send(pid, signal);
            }
        }
    }
    if pid > 0 {
        // The program leads its own process group (`process_group(0)`), so -pid names it and
        // everything it started that is still in it. A group already gone answers ESRCH.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.wait();
    Ended::Lost(why)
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
/// from now on, and awaited with `sigtimedwait`. A child starts with an empty signal mask,
/// because the standard library clears the mask before it runs the program.
struct Signals {
    set: libc::sigset_t,
}

impl Signals {
    fn block() -> Result<Self> {
        // A zeroed `sigset_t` is a valid value for `sigemptyset` to fill.
        let mut set: libc::sigset_t = unsafe { std::mem::zeroed() };
        // `set` is a valid `sigset_t` these calls fill.
        unsafe {
            libc::sigemptyset(&raw mut set);
            for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGCHLD] {
                libc::sigaddset(&raw mut set, signal);
            }
        }
        // `set` outlives the call, and the previous mask is not asked for.
        let failed =
            unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, std::ptr::null_mut()) };
        if failed != 0 {
            bail!(
                "blocking the signals passed on to the program: {}",
                std::io::Error::from_raw_os_error(failed)
            );
        }
        Ok(Self { set })
    }

    /// The next of the blocked signals to arrive within `wait`, or `None` when none did.
    fn wait(&self, wait: Duration) -> Option<libc::c_int> {
        let timeout = libc::timespec {
            tv_sec: libc::time_t::try_from(wait.as_secs()).unwrap_or(libc::time_t::MAX),
            tv_nsec: libc::c_long::from(wait.subsec_nanos()),
        };
        // `self.set` is the blocked set, and no signal information is asked for.
        let signal = unsafe {
            libc::sigtimedwait(
                &raw const self.set,
                std::ptr::null_mut(),
                &raw const timeout,
            )
        };
        (signal > 0).then_some(signal)
    }
}
