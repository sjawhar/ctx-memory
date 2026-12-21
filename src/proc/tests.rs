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
/// The program writes its line and then a marker file, and sleeps past the deadline. A run
/// whose deadline struck before the program wrote the marker, as on a loaded machine where the
/// shell starts late, tests nothing, so the test tries again with the deadline doubled, for up
/// to [`STDERR_TRIES`] tries. The first try whose program wrote the marker wrote its line
/// before the deadline, and must keep it. Every try is stopped at its deadline.
#[test]
fn a_run_stopped_at_its_deadline_keeps_what_it_wrote_on_stderr() -> Result<()> {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos();
    let marker = std::env::temp_dir().join(format!(
        "ctx-memory-proc-stderr-{}-{unique}",
        std::process::id()
    ));
    let script = format!(
        "echo 'waiting on the tracker' >&2; : > '{}'; exec sleep 120",
        marker.display()
    );
    let mut timeout = Duration::from_secs(1);
    for _ in 0..STDERR_TRIES {
        let error = run("sh", &["-c", &script], timeout)
            .err()
            .ok_or_else(|| anyhow!("a run past its deadline succeeded"))?;
        let stopped = error
            .downcast_ref::<TimedOut>()
            .ok_or_else(|| anyhow!("not a timeout: {error:#}"))?;
        if marker.exists() {
            std::fs::remove_file(&marker)?;
            assert_eq!(
                stopped.stderr(),
                "waiting on the tracker\n",
                "a run stopped {timeout:?} in, after the program wrote its line"
            );
            return Ok(());
        }
        timeout = timeout.saturating_mul(2);
    }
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
