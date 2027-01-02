//! Tests of bounded subprocesses.
use super::*;

/// Every test runs with standard input closed.
fn run(program: &str, args: &[&str], timeout: Duration) -> Result<Output> {
    run_with_stdin(program, args, &[], timeout)
}

#[test]
fn captures_stdout_and_exit_code() -> Result<()> {
    let output = run(
        "sh",
        &["-c", "printf hello; exit 0"],
        Duration::from_secs(5),
    )?;
    assert_eq!(output.stdout, "hello");
    assert!(output.success());
    Ok(())
}

#[test]
fn non_zero_exit_is_data_not_an_error() -> Result<()> {
    let output = run(
        "sh",
        &["-c", "echo nope >&2; exit 3"],
        Duration::from_secs(5),
    )?;
    assert_eq!(output.code, Some(3));
    assert_eq!(output.stderr.trim(), "nope");
    assert!(!output.success());
    Ok(())
}

#[test]
fn missing_binary_is_named() {
    let error = run("ctx-no-such-binary-7f3a", &[], Duration::from_secs(5)).err();
    assert_eq!(
        error.map(|value| value.to_string()),
        Some("ctx-no-such-binary-7f3a: not found".to_owned())
    );
}

#[test]
fn hung_process_is_killed_and_reported() {
    let started = Instant::now();
    let error = run("sleep", &["30"], Duration::from_secs(1)).err();
    assert_eq!(
        error.map(|value| value.to_string()),
        Some("sleep: timed out after 1s".to_owned())
    );
    assert!(started.elapsed() < Duration::from_secs(10));
}

/// A run stopped at its deadline keeps what the program wrote on its standard error before
/// then, which is often the only sign of what it was waiting on.
///
/// The program writes its line, then the wall-clock time into a marker file named by its first
/// argument, and sleeps past the deadline. A try is evidence only when that time is before the
/// test's own start of the run plus the timeout, which is no later than the run's deadline: the
/// line was then written before the deadline, barring a step of the clock. On a loaded machine the
/// shell can start late, so a try that is no evidence tests nothing, and the test tries again with
/// the deadline doubled, for up to [`STDERR_TRIES`] tries. Every try is stopped at its deadline.
#[test]
fn a_run_stopped_at_its_deadline_keeps_what_it_wrote_on_stderr() -> Result<()> {
    let now = || -> Result<u128> {
        Ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos())
    };
    let marker = std::env::temp_dir().join(format!(
        "ctx-memory-proc-stderr-{}-{}",
        std::process::id(),
        now()?
    ));
    let marker_arg = marker
        .to_str()
        .ok_or_else(|| anyhow!("the marker path is not UTF-8"))?;
    let script = "echo 'waiting on the tracker' >&2; date +%s%N > \"$1\"; exec sleep 120";
    let mut timeout = Duration::from_secs(1);
    for _ in 0..STDERR_TRIES {
        let _ = std::fs::remove_file(&marker);
        let started = now()?;
        let error = run("sh", &["-c", script, "sh", marker_arg], timeout)
            .err()
            .ok_or_else(|| anyhow!("a run past its deadline succeeded"))?;
        let stopped = error
            .downcast_ref::<TimedOut>()
            .ok_or_else(|| anyhow!("not a timeout: {error:#}"))?;
        let written = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|text| text.trim().parse::<u128>().ok());
        if written.is_some_and(|written| written < started + timeout.as_nanos()) {
            std::fs::remove_file(&marker)?;
            assert_eq!(
                stopped.stderr(),
                "waiting on the tracker\n",
                "a run stopped {timeout:?} in, after the program wrote its line before the deadline"
            );
            return Ok(());
        }
        timeout = timeout.saturating_mul(2);
    }
    let _ = std::fs::remove_file(&marker);
    Err(anyhow!(
        "in {STDERR_TRIES} tries, the last with a deadline of {:?}, the program never wrote its \
             line before the deadline, so this test checks nothing",
        timeout / 2
    ))
}

/// How many runs [`a_run_stopped_at_its_deadline_keeps_what_it_wrote_on_stderr`] tries, each
/// with twice the deadline of the one before, from one second: up to 16 s.
const STDERR_TRIES: u32 = 5;

/// A run whose child ended after a reader stopped at the deadline went past its deadline,
/// and answers [`TimedOut`] with the standard error read so far, not the reader's deadline
/// as a read failure. On a loaded machine a shell whose stopped reader dropped its pipe dies
/// of `SIGPIPE` when it writes, and the run sees that exit before it sees the deadline.
#[test]
fn a_child_that_ends_after_its_readers_stopped_at_the_deadline_is_a_timeout() -> Result<()> {
    for (stdout_read, stderr_read) in [
        (Err(deadline_error()), Err(deadline_error())),
        (Err(deadline_error()), Ok(())),
        (Ok(()), Err(deadline_error())),
    ] {
        let error = answered(
            "sh",
            Duration::from_secs(1),
            None,
            (Vec::new(), stdout_read),
            (b"waiting on the tracker\n".to_vec(), stderr_read),
        )
        .err()
        .ok_or_else(|| anyhow!("a run whose reader stopped at the deadline answered"))?;
        let stopped = error
            .downcast_ref::<TimedOut>()
            .ok_or_else(|| anyhow!("not a timeout: {error:#}"))?;
        assert_eq!(stopped.stderr(), "waiting on the tracker\n");
    }
    // Control: readers that read to the end answer the child's output.
    let output = answered(
        "sh",
        Duration::from_secs(1),
        Some(0),
        (b"out\n".to_vec(), Ok(())),
        (Vec::new(), Ok(())),
    )?;
    assert_eq!((output.code, output.stdout.as_str()), (Some(0), "out\n"));
    Ok(())
}

/// A reader that looks only after its deadline still keeps what the pipe held by then: a
/// line the program wrote before the deadline is not lost when the reader thread runs late.
#[test]
fn a_reader_late_to_its_deadline_keeps_what_the_pipe_already_holds() -> Result<()> {
    let (read_end, mut write_end) = std::io::pipe()?;
    write_end.write_all(b"waiting on the tracker\n")?;
    let (bytes, read) = read_pipe_until(read_end, Instant::now(), 1024, Past::KeepEnd);
    drop(write_end);
    assert_eq!(String::from_utf8_lossy(&bytes), "waiting on the tracker\n");
    assert!(
        read.is_err_and(|error| error.kind() == std::io::ErrorKind::TimedOut),
        "the read did not end on its deadline"
    );
    Ok(())
}

/// A pipe holding `bytes` whose every writer has closed. A child that another test's thread
/// forks holds a copy of the write end until it execs, which on a loaded machine can take a
/// while, so this waits until the pipe reports no writer left ([`writers_closed`]); once it does,
/// no writer can come back, since nothing holds the write end to copy.
fn closed_pipe(bytes: &[u8]) -> Result<std::io::PipeReader> {
    let (read_end, mut write_end) = std::io::pipe()?;
    write_end.write_all(bytes)?;
    drop(write_end);
    let waited = Instant::now();
    while !writers_closed(read_end.as_raw_fd()) {
        if waited.elapsed() > Duration::from_secs(10) {
            return Err(anyhow!(
                "a copy of the pipe's write end stayed open for 10 s"
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(read_end)
}

/// A reader that looks only after its deadline at a pipe whose every writer has closed reads it
/// to its end and ends as at the end, not on the deadline: the program finished writing, and a
/// run whose child also ended answers what it wrote rather than a timeout.
#[test]
fn a_reader_late_to_its_deadline_reads_a_closed_pipe_to_its_end() -> Result<()> {
    for past in [Past::KeepEnd, Past::Fail] {
        let (bytes, read) = read_pipe_until(closed_pipe(b"out\n")?, Instant::now(), 1024, past);
        assert_eq!(String::from_utf8_lossy(&bytes), "out\n");
        assert!(
            read.is_ok(),
            "the read of a closed pipe ended with {read:?}"
        );
    }
    Ok(())
}

/// A run whose child has ended waits for its readers, also past the deadline, and answers from
/// them: each reader ends on its own once the deadline has passed, and a child that has ended is
/// not stopped as a timeout only because a reader thread ran late. A run whose child still runs
/// stops at the deadline.
#[test]
fn a_run_whose_child_has_ended_waits_for_its_readers_past_the_deadline() {
    for (exited, read, past, expected) in [
        (true, true, false, Next::Answer),
        (true, true, true, Next::Answer),
        (true, false, false, Next::Wait),
        (true, false, true, Next::Wait),
        (false, false, false, Next::Wait),
        (false, true, false, Next::Wait),
        (false, false, true, Next::Stop),
        (false, true, true, Next::Stop),
    ] {
        assert_eq!(
            next(exited, read, past),
            expected,
            "exited {exited}, readers done {read}, past the deadline {past}"
        );
    }
}

/// A child that finished and closed its pipes before the deadline is answered with what it
/// wrote, also when both its readers look only after the deadline: the readers read the closed
/// pipes to their ends, so [`answered`] holds the child's whole output and its exit code.
#[test]
fn a_finished_child_whose_readers_look_after_the_deadline_is_answered() -> Result<()> {
    let stdout_end = closed_pipe(b"{\"answer\":1}\n")?;
    let stderr_end = closed_pipe(b"")?;
    let deadline = Instant::now();
    let output = answered(
        "src",
        Duration::from_secs(1),
        Some(0),
        read_pipe_until(stdout_end, deadline, 1024, Past::Fail),
        read_pipe_until(stderr_end, deadline, 1024, Past::KeepEnd),
    )?;
    assert_eq!(
        (output.code, output.stdout.as_str(), output.stderr.as_str()),
        (Some(0), "{\"answer\":1}\n", "")
    );
    Ok(())
}

/// A run whose child exits at once but leaves a process holding its pipes is a timeout, and no
/// member of its process group is left running after it answers: the run waits for its readers,
/// which end on the deadline, and stops the group before it answers [`TimedOut`]. With no
/// contention the shell exits well before the deadline, so the run reaches that stop on its answer
/// path. A try whose shell had not written the background process's id by the deadline tests
/// nothing, so the test tries again with the deadline doubled, for up to [`STDERR_TRIES`] tries.
#[test]
fn a_child_that_exits_leaving_its_pipes_held_is_stopped_with_its_group() -> Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "ctx-memory-proc-group-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir)?;
    let pidfile = dir.join("pid");
    let pidfile_arg = pidfile
        .to_str()
        .ok_or_else(|| anyhow!("the pid file path is not UTF-8"))?;
    // A live control: this test's own process reads as running, so a check that sees nothing is
    // not read as the background process gone.
    assert!(
        process_runs(std::process::id())?,
        "this test's own process does not read as running, so this test checks nothing"
    );
    let mut timeout = Duration::from_secs(1);
    for _ in 0..STDERR_TRIES {
        let ran = run(
            "sh",
            &[
                "-c",
                "sleep 120 & echo $! > \"$1.new\" && mv \"$1.new\" \"$1\"; exit 0",
                "sh",
                pidfile_arg,
            ],
            timeout,
        );
        let error = ran
            .err()
            .ok_or_else(|| anyhow!("a run whose pipes were held past its deadline answered"))?;
        assert!(error.is::<TimedOut>(), "not a timeout: {error:#}");
        let Ok(text) = std::fs::read_to_string(&pidfile) else {
            timeout = timeout.saturating_mul(2);
            continue;
        };
        std::fs::remove_dir_all(&dir)?;
        let pid = text.trim().parse::<libc::pid_t>()?;
        // The stopped process can take a moment to take its signal; once it has, it is gone or
        // a zombie its adopter has not reaped yet, and neither runs.
        let waited = Instant::now();
        while process_runs(pid)? && waited.elapsed() < Duration::from_secs(10) {
            thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !process_runs(pid)?,
            "the process group's sleep {pid} still runs"
        );
        return Ok(());
    }
    std::fs::remove_dir_all(&dir)?;
    Err(anyhow!(
        "in {STDERR_TRIES} tries, the last with a deadline of {:?}, the shell never wrote the \
             background process's id, so this test checks nothing",
        timeout / 2
    ))
}

/// Whether process `pid` still runs: `/proc/<pid>/stat` exists and its state is not a zombie
/// (`Z`) or dead (`X`). A process that was killed stays listed, as a zombie, until whoever adopted
/// it reaps it, and `kill(pid, 0)` still finds it then. A process reaped between the open and the
/// read fails the read with `ESRCH`, not `ENOENT`, and is gone as well. `/proc` is read directly,
/// not through `ps`, which reads every process on the machine and took minutes under a CPU quota.
fn process_runs(pid: impl std::fmt::Display) -> Result<bool> {
    let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                || error.raw_os_error() == Some(libc::ESRCH) =>
        {
            return Ok(false)
        }
        Err(error) => return Err(anyhow!("reading /proc/{pid}/stat: {error}")),
    };
    let state = stat
        .rsplit_once(')')
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .and_then(|field| field.chars().next())
        .ok_or_else(|| anyhow!("/proc/{pid}/stat has no state: {stat}"))?;
    Ok(!matches!(state, 'Z' | 'X'))
}

/// The control for a run that looks late ([`a_finished_child_whose_readers_look_after_the_deadline_is_answered`]):
/// a child still running when the run looks on time is stopped at the deadline and answered
/// [`TimedOut`], not waited for. The child would end, writing its output, 20 s past a 1 s
/// deadline. A run that first looked more than 20 s late would find it ended and answer its
/// output, as a run that looks late does; the failure then says how late.
#[test]
fn a_child_still_running_at_the_deadline_is_a_timeout() -> Result<()> {
    let started = Instant::now();
    let ran = run("sh", &["-c", "sleep 21; echo done"], Duration::from_secs(1));
    let elapsed = started.elapsed();
    let error = ran.err().ok_or_else(|| {
        anyhow!("a child that ends 20 s past its deadline was answered after {elapsed:?}")
    })?;
    assert!(error.is::<TimedOut>(), "not a timeout: {error:#}");
    assert!(
        elapsed < Duration::from_secs(21),
        "the run waited for the child: {elapsed:?}"
    );
    Ok(())
}

/// A standard error past its limit is no failure: the run keeps its last `stderr_limit`
/// bytes, where a failing program says why, less the part of the line the cut fell in, and
/// the program runs to its end. A kept end that holds no whole line is nothing.
#[test]
fn a_run_keeps_the_whole_lines_at_the_end_of_a_standard_error_past_its_limit() -> Result<()> {
    let mut command = Command::new("sh");
    command.args([
            "-c",
            "head -c 65536 /dev/zero | tr '\\0' x >&2; printf '\\nthe last line\\n' >&2; echo out; exit 3",
        ]);
    let output = run_command_limited(command, "sh", &[], Duration::from_secs(10), 1024, 64)?;
    assert_eq!(output.code, Some(3));
    assert_eq!(output.stdout, "out\n");
    assert_eq!(output.stderr, "the last line\n");

    let mut command = Command::new("sh");
    command.args(["-c", "head -c 65536 /dev/zero | tr '\\0' x >&2; exit 3"]);
    let output = run_command_limited(command, "sh", &[], Duration::from_secs(10), 1024, 64)?;
    assert_eq!(output.stderr, "");

    let mut command = Command::new("sh");
    command.args([
            "-c",
            "head -c 65536 /dev/zero | tr '\\0' x >&2; printf '\\n' >&2; head -c 63 /dev/zero | tr '\\0' y >&2; printf '\\n' >&2; exit 3",
        ]);
    let output = run_command_limited(command, "sh", &[], Duration::from_secs(10), 1024, 64)?;
    assert_eq!(
        output.stderr,
        format!("{}\n", "y".repeat(63)),
        "a cut that falls at a line's start keeps that whole line"
    );
    Ok(())
}

#[test]
fn injected_reader_error_rejects_partial_stdout() -> Result<()> {
    let error = checked_reader_output(
        "ctx-source-example",
        "stdout",
        Err(std::io::Error::other("injected pipe failure")),
    )
    .err()
    .ok_or_else(|| anyhow!("injected reader error unexpectedly succeeded"))?;
    assert!(
        format!("{error:#}").contains("ctx-source-example: reading stdout: injected pipe failure")
    );
    Ok(())
}

#[test]
fn timeout_is_enforced_when_a_descendant_holds_the_pipes() {
    let started = Instant::now();
    let output = run("sh", &["-c", "sleep 30 & wait"], Duration::from_secs(1));
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "took {:?}",
        started.elapsed()
    );
    assert!(output.is_err() || output.is_ok_and(|value| !value.success()));
}

#[test]
fn timeout_is_not_extended_by_a_pipe_holder_outside_the_process_group() -> Result<()> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let pid_file = std::env::temp_dir().join(format!(
        "ctx-memory-proc-{}-{unique}.pid",
        std::process::id()
    ));
    std::fs::File::create_new(&pid_file)?;
    // The holder sleeps far longer than the one-second timeout, so the two outcomes are
    // unmistakable: a timeout that fires returns in about a second, and one a pipe holder
    // extended would wait the whole sleep. The bound sits between them with wide margin on
    // each side, so neither a slow machine under load nor a longer kill path can confuse them.
    let holder = Duration::from_secs(120);
    let script = format!(
        "setsid sh -c 'sleep {}' & echo $! > {}",
        holder.as_secs(),
        pid_file.display()
    );

    let started = Instant::now();
    let output = run("sh", &["-c", &script], Duration::from_secs(1));
    let elapsed = started.elapsed();
    let pid = std::fs::read_to_string(&pid_file)?;
    // Deterministic, not timing: the holder is still sleeping when `run` returns. A run that
    // waited for the pipe to close would return only after the holder had exited, so finding
    // it alive proves the timeout fired without waiting for the holder, whatever the load.
    let holder_alive = std::process::Command::new("kill")
        .args(["-0", pid.trim()])
        .status()?
        .success();
    let process_group = format!("-{}", pid.trim());
    let cleanup = std::process::Command::new("kill")
        .args(["-KILL", "--", process_group.as_str()])
        .status()?;
    std::fs::remove_file(&pid_file)?;

    assert!(cleanup.success());
    assert!(output.is_err());
    assert!(
        holder_alive,
        "the run returned only after the pipe holder had exited, so it waited for it"
    );
    assert!(
        elapsed < Duration::from_secs(1) + holder / 4,
        "a pipe holder outside the process group extended the one-second timeout to {elapsed:?}"
    );
    Ok(())
}

/// The wall-time bounds above are generous on purpose, so they prove only that a timeout is
/// not extended, not the deadline itself. This reads the deadline straight from the poll the
/// bounded runs are built on: a pipe with its write end open and no data never becomes
/// readable, so the poll runs to its deadline and no further. The upper bound is close enough
/// to the short deadline to catch a deadline computed seconds late, and far enough above it to
/// absorb scheduling under load; the lower bound catches a poll that gives up early.
#[test]
fn poll_waits_for_its_deadline_and_no_longer() {
    let mut fds = [0 as std::os::fd::RawFd; 2];
    assert_eq!(
        unsafe { libc::pipe(fds.as_mut_ptr()) },
        0,
        "could not make a pipe"
    );
    let [read_end, write_end] = fds;
    let deadline_in = Duration::from_millis(300);
    let started = Instant::now();
    let result = poll_until_ready(read_end, libc::POLLIN, Instant::now() + deadline_in);
    let elapsed = started.elapsed();
    unsafe {
        libc::close(read_end);
        libc::close(write_end);
    }
    assert!(
        result.is_err(),
        "the poll reported ready on a pipe with no data"
    );
    assert!(
        elapsed >= deadline_in,
        "the poll gave up {elapsed:?} in, before its {deadline_in:?} deadline"
    );
    assert!(
        elapsed < deadline_in + Duration::from_secs(1),
        "the poll ran {elapsed:?}, well past its {deadline_in:?} deadline: a deadline computed \
             late would show here"
    );
}

/// The deadline the bounded runs enforce is exactly the start plus the timeout, computed in
/// one place so this holds it without waiting: a deadline set even a little early or late is
/// caught here, which a wall-time bound on a real run cannot do without flaking.
#[test]
fn the_run_deadline_is_the_start_plus_the_timeout() {
    let start = Instant::now();
    for seconds in [0, 1, 2, 7, 3600] {
        let timeout = Duration::from_secs(seconds);
        assert_eq!(
            run_deadline(start, timeout),
            Some(start + timeout),
            "the run deadline for a {timeout:?} timeout is not the start plus the timeout"
        );
    }
    assert_eq!(
        run_deadline(start, Duration::MAX),
        None,
        "a timeout too large to add to the start must have no deadline, not a wrapped one"
    );
}

/// A program that stops reading its standard input is asked to stop before it is killed,
/// as a program past its limit is: a git asked to stop removes its lock files.
#[test]
fn a_stdin_error_asks_the_program_to_stop_first() -> Result<()> {
    use anyhow::Context as _;

    let dir = std::env::temp_dir().join(format!("ctx-proc-stdin-stop-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let asked = dir.join("asked");
    let script = format!(
        "trap 'echo asked > \"{}\"; exit 0' TERM; exec 0<&-; sleep 30 & wait",
        asked.display()
    );
    let stdin = vec![b'x'; 1 << 20];
    let ran = run_with_stdin("sh", &["-c", &script], &stdin, Duration::from_secs(20));
    let said = std::fs::read_to_string(&asked).unwrap_or_default();
    std::fs::remove_dir_all(&dir)?;

    let error = ran
        .err()
        .context("a write into a closed standard input succeeded")?;
    assert!(format!("{error:#}").contains("writing stdin"), "{error:#}");
    assert_eq!(
        said.trim(),
        "asked",
        "the program was killed without being asked to stop"
    );
    Ok(())
}
