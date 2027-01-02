//! Bounded subprocesses.
//!
//! A command that is missing or hangs returns an error rather than blocking its caller. A
//! process that calls [`stop_runs_with_this_process`] also stops the runs under way when it is
//! itself stopped or killed.

use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

/// How many runs a stop reaches at once. A fetch runs different source kinds concurrently; a
/// run past this many is not tracked, and only its parent-death signal stops it.
const TRACKED_RUNS: usize = 32;

/// The process group of each run under way, 0 for a free slot. The signal handler reads them, so
/// they are atomics, which a handler may read, not a lock, which it may not take.
static RUNNING: [AtomicI32; TRACKED_RUNS] = [const { AtomicI32::new(0) }; TRACKED_RUNS];

/// Whether runs end with this process: set once by [`stop_runs_with_this_process`].
static BOUND: AtomicBool = AtomicBool::new(false);

/// A run's slot in [`RUNNING`], freed once the run is over.
///
/// A run is tracked just after it is spawned, so a stop that lands in between misses it. On
/// Linux its parent-death signal still stops it as this process ends; elsewhere it runs on.
struct Tracked(Option<&'static AtomicI32>);

impl Tracked {
    fn start(group: i32) -> Self {
        Self(RUNNING.iter().find(|slot| {
            slot.compare_exchange(0, group, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        }))
    }
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(slot) = self.0 {
            slot.store(0, Ordering::SeqCst);
        }
    }
}

/// Kills the process group of every run under way, then ends this process by `signal`, as it
/// would have ended without a handler.
extern "C" fn stop_runs(signal: libc::c_int) {
    for slot in &RUNNING {
        let group = slot.load(Ordering::SeqCst);
        if group > 0 {
            // `kill` is async-signal-safe. A negative PID names the whole group, so what the
            // program started stops with it; a group already gone answers ESRCH.
            unsafe { libc::kill(-group, libc::SIGKILL) };
        }
    }
    // SA_RESETHAND gave `signal` its default action back and SA_NODEFER left it unblocked, so
    // `raise` ends the process at once. The first process of a PID namespace, as `ctx` is in a
    // container whose entry point it is, is not ended by a default action it asks for itself, so
    // it exits as a shell reports a process that signal ended. `raise` and `_exit` are
    // async-signal-safe.
    unsafe {
        libc::raise(signal);
        libc::_exit(128 + signal);
    }
}

/// Makes the runs of this process stop when it does, for a command such as `ctx fetch` whose
/// runs (its sources) are of no use once it is gone.
///
/// SIGTERM, SIGINT and SIGHUP kill the process group of every run under way and then end this
/// process by the same signal, or, as the first process of a PID namespace, exit with 128 plus
/// its number. A run gets its own process group, so a terminal's interrupt does not reach it, and
/// without this a stopped fetch would leave its sources running. A signal this process started
/// out ignoring, as a background job ignores SIGINT, stays ignored. On Linux each later run is
/// also killed by the kernel when this process ends any other way, SIGKILL included; that
/// reaches only the program itself, not what it started.
///
/// # Errors
///
/// Returns an error when a signal's action cannot be read or set.
pub fn stop_runs_with_this_process() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        // A zeroed `sigaction` is a valid value: no handler, an empty mask, no flags.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // `current` is a valid `sigaction` this call fills.
        if unsafe { libc::sigaction(signal, std::ptr::null(), &raw mut current) } == -1 {
            return Err(anyhow!(
                "reading the action of signal {signal}: {}",
                std::io::Error::last_os_error()
            ));
        }
        if current.sa_sigaction == libc::SIG_IGN {
            continue;
        }
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = stop_runs as extern "C" fn(libc::c_int) as libc::sighandler_t;
        action.sa_flags = libc::SA_RESETHAND | libc::SA_NODEFER;
        // `action` is a valid `sigaction` that outlives both calls.
        unsafe { libc::sigemptyset(&raw mut action.sa_mask) };
        if unsafe { libc::sigaction(signal, &raw const action, std::ptr::null_mut()) } == -1 {
            return Err(anyhow!(
                "handling signal {signal}: {}",
                std::io::Error::last_os_error()
            ));
        }
    }
    BOUND.store(true, Ordering::SeqCst);
    Ok(())
}

/// Asks the kernel to kill the child when this process ends, which reaches it however this
/// process ends, SIGKILL included. Linux sends the signal when the thread that started the child
/// ends; a run's thread waits for its child, so that is when the process does.
#[cfg(target_os = "linux")]
fn die_with_this_process(command: &mut Command) -> Result<()> {
    let parent = libc::pid_t::try_from(std::process::id())
        .map_err(|error| anyhow!("converting this process id: {error}"))?;
    let signal = libc::c_ulong::try_from(libc::SIGKILL)
        .map_err(|error| anyhow!("converting SIGKILL: {error}"))?;
    // The closure runs in the child between fork and exec, so it may only call what is
    // async-signal-safe: `prctl` and `getppid` are, and an error from a raw code allocates nothing.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, signal) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            // This process may have ended before the request was made; the child then has
            // another parent already, and nothing would ever stop it.
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    Ok(())
}

/// What a bounded run produced. A non-zero exit is data for the caller to handle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// `None` when the process was killed by a signal.
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}
impl Output {
    #[must_use]
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }
}

fn checked_reader_output(
    program: &str,
    stream: &str,
    output: std::io::Result<Vec<u8>>,
) -> Result<Vec<u8>> {
    output.map_err(|error| anyhow!("{program}: reading {stream}: {error}"))
}

fn deadline_error() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::TimedOut, "deadline exceeded")
}

/// The instant a run that began at `start` with `timeout` must finish by. `None` when `timeout`
/// is so large the sum overflows. This is the one place a run's deadline is computed, so a test
/// can hold it to `start + timeout` exactly, without waiting. A run that looks late answers a
/// child that has already ended from its output; the deadline stops waiting, it does not judge
/// when the child ended ([`answered`]).
fn run_deadline(start: Instant, timeout: Duration) -> Option<Instant> {
    start.checked_add(timeout)
}

fn poll_until_ready(
    descriptor: std::os::fd::RawFd,
    events: libc::c_short,
    deadline: Instant,
) -> std::io::Result<()> {
    loop {
        if Instant::now() >= deadline {
            return Err(deadline_error());
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let timeout_millis = i32::try_from(
            remaining
                .as_millis()
                .saturating_add(1)
                .min(u128::from(i32::MAX.unsigned_abs())),
        )
        .map_err(std::io::Error::other)?;
        let mut poll_fd = libc::pollfd {
            fd: descriptor,
            events,
            revents: 0,
        };
        // `poll_fd` points to a valid descriptor owned by its caller for this system call.
        let poll_result = unsafe { libc::poll(&raw mut poll_fd, 1, timeout_millis) };
        if poll_result > 0 {
            return Ok(());
        }
        if poll_result == -1 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }
}

/// What a reader does with a stream that runs past its limit.
#[derive(Clone, Copy)]
enum Past {
    /// Fail, and drop the pipe: a standard output past its limit is no answer to read.
    Fail,
    /// Keep reading, and keep only the whole lines of the last `limit` bytes: the end of a
    /// standard error is where a failing program says why.
    KeepEnd,
}

/// Reads `pipe` to its end, or fails once the deadline passes or, for [`Past::Fail`], once it
/// has held more than `limit` bytes; [`Past::KeepEnd`] keeps reading and holds only the last
/// `limit` bytes, and drops what it keeps of the line the cut fell in, since part of a line can be
/// the end of a credential that no redaction knows by its end alone. A failure drops the pipe, so
/// a writer that goes on writing gets `EPIPE` rather than filling this process's memory. What it
/// read comes back beside how the read ended, also when it failed, so a run stopped at its
/// deadline still shows what the program wrote before then.
///
/// When this thread looks only after the deadline, as on a loaded machine, a pipe whose every
/// writer has closed ([`writers_closed`]) is read to its end, which takes no waiting: the program
/// finished writing before the read ended, so the read ends as at the end. Otherwise a
/// [`Past::KeepEnd`] reader first reads the bytes the pipe holds at that moment
/// ([`read_what_is_held`]), so a line written before the deadline is kept, and the read ends on
/// the deadline; a [`Past::Fail`] reader does not, since a stopped run's standard output is never
/// read.
fn read_pipe_until<R>(mut pipe: R, deadline: Instant, limit: usize, past: Past) -> PipeRead
where
    R: Read + AsRawFd,
{
    let descriptor = pipe.as_raw_fd();
    let mut kept = Kept::new(limit, past);
    let mut chunk = [0_u8; CHUNK];
    let read = loop {
        let ready = poll_until_ready(descriptor, libc::POLLIN | libc::POLLHUP, deadline);
        let expired = match &ready {
            Ok(()) => Instant::now() >= deadline,
            Err(error) => error.kind() == std::io::ErrorKind::TimedOut,
        };
        if expired {
            if writers_closed(descriptor) {
                break read_to_end(&mut pipe, &mut chunk, &mut kept);
            }
            if matches!(past, Past::KeepEnd) {
                // The read ends on the deadline whatever this meets: a drain that fails part way
                // changes only how much of what the pipe held is kept.
                let _ = read_what_is_held(&mut pipe, &mut chunk, &mut kept);
            }
            break Err(deadline_error());
        }
        if let Err(error) = ready {
            break Err(error);
        }
        match read_into(&mut pipe, &mut chunk, usize::MAX, &mut kept) {
            Ok(0) => break Ok(()),
            Ok(_) => {}
            Err(error) => break Err(error),
        }
    };
    (kept.finish(), read)
}

/// Whether every writer of the pipe behind `descriptor` has closed it: a poll that does not wait
/// reports `POLLHUP`. Such a pipe holds no more than its capacity and gets nothing more, so it
/// reads to its end without waiting.
fn writers_closed(descriptor: std::os::fd::RawFd) -> bool {
    let mut poll_fd = libc::pollfd {
        fd: descriptor,
        events: libc::POLLIN,
        revents: 0,
    };
    // `poll_fd` points to a valid descriptor owned by its caller for this system call.
    let polled = unsafe { libc::poll(&raw mut poll_fd, 1, 0) };
    polled > 0 && poll_fd.revents & libc::POLLHUP != 0
}

/// Reads `pipe` into `kept` until its end.
fn read_to_end<R: Read>(
    pipe: &mut R,
    chunk: &mut [u8; CHUNK],
    kept: &mut Kept,
) -> std::io::Result<()> {
    while read_into(pipe, chunk, usize::MAX, kept)? > 0 {}
    Ok(())
}

/// The most one read of a pipe takes, and the size of the buffer each reader reads into.
const CHUNK: usize = 8_192;

/// Reads once from `pipe` into `chunk`, at most `most` bytes, and hands them to `kept`. Answers
/// how many bytes it read: 0 at the pipe's end. `chunk` is the reader's own buffer, made once.
fn read_into<R: Read>(
    pipe: &mut R,
    chunk: &mut [u8; CHUNK],
    most: usize,
    kept: &mut Kept,
) -> std::io::Result<usize> {
    let room_len = most.min(chunk.len());
    let room = chunk
        .get_mut(..room_len)
        .ok_or_else(|| std::io::Error::other("the read buffer is smaller than asked"))?;
    let count = pipe.read(room)?;
    let bytes = room.get(..count).ok_or_else(|| {
        std::io::Error::other("pipe returned more bytes than the read buffer can hold")
    })?;
    kept.take(bytes)?;
    Ok(count)
}

/// What a pipe reader holds of what it read: all of it, or for [`Past::KeepEnd`] past `limit`,
/// the last `limit` bytes.
struct Kept {
    buffer: Vec<u8>,
    cut_in_a_line: bool,
    limit: usize,
    past: Past,
}

impl Kept {
    fn new(limit: usize, past: Past) -> Self {
        Self {
            buffer: Vec::new(),
            cut_in_a_line: false,
            limit,
            past,
        }
    }

    /// Keeps `bytes`, or fails for [`Past::Fail`] once they take it past its limit.
    fn take(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        let past_limit = self.buffer.len().saturating_add(bytes.len()) > self.limit;
        if past_limit && matches!(self.past, Past::Fail) {
            return Err(std::io::Error::other(format!(
                "output exceeds {} bytes",
                self.limit
            )));
        }
        self.buffer.extend_from_slice(bytes);
        if past_limit {
            let excess = self.buffer.len().saturating_sub(self.limit);
            self.cut_in_a_line = excess
                .checked_sub(1)
                .and_then(|last| self.buffer.get(last))
                .is_some_and(|&byte| byte != b'\n');
            self.buffer.drain(..excess);
        }
        Ok(())
    }

    /// What it kept, less the part of the line a cut fell in.
    fn finish(mut self) -> Vec<u8> {
        if self.cut_in_a_line {
            let first_line_end = self
                .buffer
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(self.buffer.len(), |newline| newline.saturating_add(1));
            self.buffer.drain(..first_line_end);
        }
        self.buffer
    }
}

/// Reads the bytes `pipe` holds at this moment (`FIONREAD`), without waiting for more. Called
/// past a deadline, those are the bytes written before this thread looked, which include every
/// byte written before the deadline but can include later ones, as late as the thread looks: on
/// a stopped run, what the program wrote once asked to stop. It reads only that many, so a
/// writer that goes on writing cannot extend it.
fn read_what_is_held<R>(
    pipe: &mut R,
    chunk: &mut [u8; CHUNK],
    kept: &mut Kept,
) -> std::io::Result<()>
where
    R: Read + AsRawFd,
{
    let mut held: libc::c_int = 0;
    // `held` is a valid int for `FIONREAD` to fill, and the descriptor is the open pipe.
    if unsafe { libc::ioctl(pipe.as_raw_fd(), libc::FIONREAD, &raw mut held) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    let mut left = usize::try_from(held).unwrap_or(0);
    while left > 0 {
        let count = read_into(pipe, chunk, left, kept)?;
        if count == 0 {
            break;
        }
        left = left.saturating_sub(count);
    }
    Ok(())
}

/// What a pipe reader read, and how its read ended.
type PipeRead = (Vec<u8>, std::io::Result<()>);

/// Writes `input` to `pipe` by the deadline. The pipe is made nonblocking first: a write of more
/// than the pipe holds to a child that never reads would otherwise block past the deadline,
/// since `POLLOUT` promises room for one byte, not for the whole write.
fn write_pipe_until<W>(mut pipe: W, input: &[u8], deadline: Instant) -> std::io::Result<()>
where
    W: Write + AsRawFd,
{
    let descriptor = pipe.as_raw_fd();
    // `descriptor` is the open pipe `pipe` owns for this whole call.
    let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFL) };
    if flags == -1
        || unsafe { libc::fcntl(descriptor, libc::F_SETFL, flags | libc::O_NONBLOCK) } == -1
    {
        return Err(std::io::Error::last_os_error());
    }
    let mut written = 0;
    while written < input.len() {
        poll_until_ready(descriptor, libc::POLLOUT, deadline)?;
        if Instant::now() >= deadline {
            return Err(deadline_error());
        }
        let remaining = input
            .get(written..)
            .ok_or_else(|| std::io::Error::other("stdin write offset exceeds input length"))?;
        let just_written = match pipe.write(remaining) {
            Ok(count) => count,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) =>
            {
                continue
            }
            Err(error) => return Err(error),
        };
        if just_written == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::WriteZero,
                "stdin write made no progress",
            ));
        }
        written = written
            .checked_add(just_written)
            .ok_or_else(|| std::io::Error::other("stdin write offset overflowed"))?;
    }
    Ok(())
}

/// The read a reader thread ended with.
fn joined(program: &str, stream: &str, reader: JoinHandle<PipeRead>) -> Result<PipeRead> {
    reader
        .join()
        .map_err(|_| anyhow!("{program}: {stream} reader failed"))
}

/// What a run whose child has ended answers once both readers have finished: its output, or
/// [`TimedOut`] with the standard error read so far when either reader stopped at the deadline.
/// A reader stops at the deadline only once it has passed with a writer still holding its pipe
/// open, so such a run went past it however the child then ended: a process the child left
/// behind still held the pipe, or a shell left writing to a pipe its stopped reader dropped died
/// of `SIGPIPE`, and the run saw that exit before it looked at the deadline itself.
///
/// A run that looks late answers a child that has already ended from its output; the deadline
/// stops waiting, it does not judge when the child ended. Neither a pipe's close nor a child's
/// exit carries a time, so a run that looks late cannot tell a child that ended before the
/// deadline from one that ended after it, before the look. Answering the output that is already
/// there costs no wait, and a [`TimedOut`] would make a caller retry or fail work that finished.
fn answered(
    program: &str,
    timeout: Duration,
    code: Option<i32>,
    stdout: PipeRead,
    stderr: PipeRead,
) -> Result<Output> {
    let at_deadline = |read: &std::io::Result<()>| {
        read.as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut)
    };
    let ((stdout, stdout_read), (stderr, stderr_read)) = (stdout, stderr);
    if at_deadline(&stdout_read) || at_deadline(&stderr_read) {
        return Err(timeout_error(
            program,
            timeout,
            String::from_utf8_lossy(&stderr).into_owned(),
        ));
    }
    let stdout = checked_reader_output(program, "stdout", stdout_read.map(|()| stdout))?;
    let stderr = checked_reader_output(program, "stderr", stderr_read.map(|()| stderr))?;
    Ok(Output {
        code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
    })
}

/// What a run does after one look at its child and its readers.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// Answer from the readers ([`answered`]).
    Answer,
    /// Stop the process group, past the deadline.
    Stop,
    /// Look again shortly.
    Wait,
}

/// What a run does when its child has `exited` or not, its readers have both finished (`read`)
/// or not, and its deadline has passed (`past`) or not. A run whose child has ended waits for
/// its readers also past the deadline: each ends on its own once the deadline has passed, since
/// its poll waits no longer than that and what it reads after it takes no waiting, so a child that
/// has ended is not stopped as a timeout only because a reader thread ran late.
fn next(exited: bool, read: bool, past: bool) -> Next {
    if exited && read {
        Next::Answer
    } else if past && !exited {
        Next::Stop
    } else {
        Next::Wait
    }
}

/// How long a run past its limit has, once asked to stop (SIGTERM), before it is killed. git
/// removes its lock files when it is asked to stop and leaves them when it is killed, after
/// which every later git call that takes the same lock fails until a person removes it.
const STOP_GRACE: Duration = Duration::from_secs(1);

fn kill_process_group(child: &std::process::Child, program: &str, timeout: Duration) -> Result<()> {
    signal_process_group(child, libc::SIGKILL, program, timeout)
}

/// Stops a run's process group: asks it to stop (SIGTERM), gives it up to [`STOP_GRACE`] to
/// end, then kills what is left (SIGKILL) and reaps the child. `status` is the child's exit
/// status when it is already known, and holds it afterwards.
fn stop_process_group(
    child: &mut std::process::Child,
    status: &mut Option<std::process::ExitStatus>,
    program: &str,
    timeout: Duration,
) -> Result<()> {
    // Asked to stop first, git removes the lock files it holds; killed, it leaves them.
    signal_process_group(child, libc::SIGTERM, program, timeout)?;
    let grace = Instant::now() + STOP_GRACE;
    while Instant::now() < grace {
        if status.is_none() {
            *status = child
                .try_wait()
                .map_err(|error| anyhow!("{program}: waiting: {error}"))?;
        }
        if status.is_some() && !group_alive(child) {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    kill_process_group(child, program, timeout)?;
    if status.is_none() {
        *status = Some(
            child
                .wait()
                .map_err(|error| anyhow!("{program}: waiting after it was stopped: {error}"))?,
        );
    }
    Ok(())
}

/// Sends `signal` to the child's process group: the child and every descendant that kept it.
fn signal_process_group(
    child: &std::process::Child,
    signal: libc::c_int,
    program: &str,
    timeout: Duration,
) -> Result<()> {
    let process_group = i32::try_from(child.id())
        .map_err(|error| anyhow!("{program}: converting process group: {error}"))?;
    // `process_group(0)` assigns the child PID as its process-group ID. A negative PID tells
    // `kill` to signal every process in that group, including descendants that inherited pipes.
    let result = unsafe { libc::kill(-process_group, signal) };
    if result == -1 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(anyhow!(
                "{program}: timed out after {}s: signalling process group: {error}",
                timeout.as_secs()
            ));
        }
    }
    Ok(())
}

/// Whether any process of the child's process group is still running.
fn group_alive(child: &std::process::Child) -> bool {
    i32::try_from(child.id()).is_ok_and(|group| unsafe { libc::kill(-group, 0) } == 0)
}

/// A run stopped because it went past its wall-clock limit.
///
/// Typed, so a caller can tell "the program was stopped part-way through" — after which what
/// it did is unknown — from "the program said no".
#[derive(Debug)]
pub struct TimedOut {
    program: String,
    timeout: Duration,
    stderr: String,
}

impl TimedOut {
    /// What the program wrote on its standard error before it was stopped, within the run's
    /// limit for standard error.
    #[must_use]
    pub fn stderr(&self) -> &str {
        &self.stderr
    }
}

impl std::fmt::Display for TimedOut {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}: timed out after {}s",
            self.program,
            self.timeout.as_secs()
        )
    }
}

impl std::error::Error for TimedOut {}

fn timeout_error(program: &str, timeout: Duration, stderr: String) -> anyhow::Error {
    anyhow::Error::new(TimedOut {
        program: program.to_owned(),
        timeout,
        stderr,
    })
}

/// Run `program args…` with `stdin` and a wall-clock limit.
///
/// An empty `stdin` closes the child's standard input. A missing binary errors as
/// `<program>: not found`. A run whose program still runs once `timeout` has passed, or whose
/// pipes have not reached their end by then because another process still holds them, stops its
/// process group, as [`run_command`] says, and errors as `<program>: timed out after <N>s`. A
/// program that ended by itself, and whose pipes reached their end, is answered with its output
/// and exit code, also when the run first sees that after the deadline.
///
/// # Errors
///
/// Returns an error when the program cannot start, stdin cannot be written, a pipe cannot be
/// read, or, once the deadline has passed, the program still runs or its pipes have not reached
/// their end.
pub fn run_with_stdin(
    program: &str,
    args: &[&str],
    stdin: &[u8],
    timeout: Duration,
) -> Result<Output> {
    let mut command = Command::new(program);
    command.args(args);
    run_command(command, program, stdin, timeout)
}

/// Run a prepared command with `stdin` and a wall-clock limit, as [`run_with_stdin`] does.
///
/// The caller sets the program, arguments, environment and directory; this sets the three
/// standard streams and puts the child in a process group of its own, so a run whose program
/// still runs once `timeout` has passed, or whose pipes have not reached their end by then,
/// stops every process it started. Once the run sees that the deadline has passed, it asks the
/// group to stop (SIGTERM) and kills it a second later (`STOP_GRACE`), so a git that was asked to
/// stop has removed its lock files; the grace counts from when the run looks, which a loaded
/// machine can make later than the deadline. A program that ended by itself, and whose pipes
/// reached their end, is answered with its output and exit code, also when the run first sees
/// that after the deadline. `program` names it in errors.
///
/// # Errors
///
/// Returns an error when the program cannot start, stdin cannot be written, a pipe cannot be
/// read, or, once the deadline has passed, the program still runs or its pipes have not reached
/// their end.
pub fn run_command(
    command: Command,
    program: &str,
    stdin: &[u8],
    timeout: Duration,
) -> Result<Output> {
    run_command_limited(command, program, stdin, timeout, usize::MAX, usize::MAX)
}

/// Run a prepared command as [`run_command`] does, reading at most `stdout_limit` bytes of its
/// standard output and keeping the whole lines of the last `stderr_limit` bytes of its standard
/// error. A standard output past its limit is an error naming the limit: the pipe is closed, so
/// the program stops on its next write or runs into the deadline. A standard error past its limit
/// is read to its end, and only the whole lines of its last `stderr_limit` bytes are kept,
/// because the end is where a failing program says why, and the part of a line the cut fell in
/// may be the end of a credential no redaction knows.
///
/// # Errors
///
/// Returns an error when the program cannot start, stdin cannot be written, a pipe cannot be
/// read, standard output holds more than its limit, or, once the deadline has passed, the program
/// still runs or its pipes have not reached their end.
pub fn run_command_limited(
    mut command: Command,
    program: &str,
    stdin: &[u8],
    timeout: Duration,
    stdout_limit: usize,
    stderr_limit: usize,
) -> Result<Output> {
    let child_stdin = if stdin.is_empty() {
        Stdio::null()
    } else {
        Stdio::piped()
    };
    #[cfg(target_os = "linux")]
    if BOUND.load(Ordering::SeqCst) {
        die_with_this_process(&mut command)?;
    }
    let mut child = command
        .stdin(child_stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => anyhow!("{program}: not found"),
            _ => anyhow!("{program}: {error}"),
        })?;
    // The child leads its own process group, so its id names the group a stop kills.
    let _tracked = Tracked::start(
        i32::try_from(child.id())
            .map_err(|error| anyhow!("{program}: converting process group: {error}"))?,
    );
    let stdout_pipe = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("{program}: stdout not captured"))?;
    let stderr_pipe = child
        .stderr
        .take()
        .ok_or_else(|| anyhow!("{program}: stderr not captured"))?;
    let started = Instant::now();
    let deadline =
        run_deadline(started, timeout).ok_or_else(|| anyhow!("{program}: timeout is too large"))?;
    let stdout_reader =
        thread::spawn(move || read_pipe_until(stdout_pipe, deadline, stdout_limit, Past::Fail));
    let stderr_reader =
        thread::spawn(move || read_pipe_until(stderr_pipe, deadline, stderr_limit, Past::KeepEnd));
    if !stdin.is_empty() {
        let stdin_pipe = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("{program}: stdin not captured"))?;
        if let Err(error) = write_pipe_until(stdin_pipe, stdin, deadline) {
            let mut status = None;
            stop_process_group(&mut child, &mut status, program, timeout)?;
            return Err(anyhow!("{program}: writing stdin: {error}"));
        }
    }
    let mut status = None;

    loop {
        // The clock is read before the look at the child, so a run is stopped only when the
        // child still ran after the deadline had passed: read after it, a child that ended
        // between the two reads would be stopped as a timeout.
        let past = Instant::now() >= deadline;
        if status.is_none() {
            status = child
                .try_wait()
                .map_err(|error| anyhow!("{program}: waiting: {error}"))?;
        }
        let read = stdout_reader.is_finished() && stderr_reader.is_finished();
        match next(status.is_some(), read, past) {
            Next::Answer => {
                let stdout = joined(program, "stdout", stdout_reader)?;
                let stderr = joined(program, "stderr", stderr_reader)?;
                let code = status.and_then(|exit_status| exit_status.code());
                let answer = answered(program, timeout, code, stdout, stderr);
                if answer.as_ref().is_err_and(anyhow::Error::is::<TimedOut>) {
                    // Past the deadline: stop what is left of the process group, as below.
                    stop_process_group(&mut child, &mut status, program, timeout)?;
                }
                return answer;
            }
            Next::Stop => break,
            Next::Wait => thread::sleep(Duration::from_millis(10)),
        }
    }

    stop_process_group(&mut child, &mut status, program, timeout)?;
    // The deadline has passed, so the standard error reader ends at its next look, and what it
    // read is what the program wrote before then, which can include what it wrote once asked to
    // stop. The standard output reader is left to end on its own: a stopped run's answer is never
    // read.
    let stderr = stderr_reader.join().map_or_else(
        |_| String::new(),
        |(bytes, _)| String::from_utf8_lossy(&bytes).into_owned(),
    );
    Err(timeout_error(program, timeout, stderr))
}

#[cfg(test)]
mod tests;
