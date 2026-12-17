//! The sweep of a finished run's or judging's session (scripts/eval, `sweep_session`): what it left
//! behind ends before the run is concluded and before the eval exits, whatever its processes are
//! named, while the session's sentinel keeps the session's number, though a signal ends the eval
//! meanwhile.

use std::fs;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::Value;

use super::judge::{agreeing_set, asserting, ModelStandIn, CLAIM};
use super::rig::{judge_rig, kill_all, Rig, CASE, RECORD};
use super::{eval, free_ports, printed_line_holds, real_command, support, text};

/// `path` as the string an environment variable takes.
fn utf8(path: &Path) -> Result<&str> {
    path.to_str().context("a UTF-8 scratch path")
}

/// Whether process `pid` runs: it is listed and is no zombie.
fn alive(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
        stat.rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z'))
    })
}

/// Puts on the rig's PATH an `xargs`, which the eval's reading of every process's session calls:
/// with `STUB_SCAN_LOG` it adds a line to that file, `with` when a sentinel of this rig runs and
/// `without` when none does; with `STUB_SCAN_STARTED` it makes that file; with `STUB_SCAN_DELAY` it
/// waits that many seconds; then it runs the real xargs. Its pattern holds a bracket, so that the
/// grep reading every command line does not find its own.
fn watch_scans(rig: &Rig) -> Result<()> {
    support::write_executable(
        &rig.bin.join("xargs"),
        &format!(
            "#!/bin/sh\n\
             if [ -n \"${{STUB_SCAN_LOG:-}}\" ]; then\n\
             \x20   if grep -qzE 'ctx-eval-sentine[l] {root}' /proc/[0-9]*/cmdline 2>/dev/null; then echo with; else echo without; fi >>\"$STUB_SCAN_LOG\"\n\
             fi\n\
             [ -z \"${{STUB_SCAN_STARTED:-}}\" ] || : >\"$STUB_SCAN_STARTED\"\n\
             [ -z \"${{STUB_SCAN_DELAY:-}}\" ] || sleep \"$STUB_SCAN_DELAY\"\n\
             exec '{xargs}' \"$@\"\n",
            root = rig.root.display(),
            xargs = real_command("xargs")?.display()
        ),
    )
}

/// Each reading of a finished run's session is made while the session's sentinel holds its number
/// (scripts/eval, `start_session`): a number the kernel had freed could be another session's by the
/// time it is read. The lease child the run left is ended, and the sentinel after it.
#[test]
fn a_sweep_reads_a_session_only_while_its_sentinel_holds_it() -> Result<()> {
    let rig = Rig::new("eval-sweep-sentinel")?;
    watch_scans(&rig)?;
    let log = rig.root.join("scans.log");
    let child = rig.root.join("lease-child");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_LEASE_CHILD", utf8(&child)?),
            ("STUB_SCAN_LOG", utf8(&log)?),
        ],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let scans = fs::read_to_string(&log).unwrap_or_default();
    anyhow::ensure!(!scans.is_empty(), "the session was never read: {printed}");
    assert!(
        scans.lines().all(|line| line == "with"),
        "a reading of the session with no sentinel: {scans:?}"
    );
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A process of the run's session that names itself `z<line break><other pid> (q` is ended with
/// the run, and the other process, which is in another session, runs on: each /proc/<pid>/stat is
/// read whole, its process id taken from the file's name, so the name cannot pass for a line of
/// the other process's.
#[test]
fn a_member_named_like_another_process_ends_and_the_other_runs_on() -> Result<()> {
    let rig = Rig::new("eval-sweep-name")?;
    let mut other = Command::new("sleep").arg("600").spawn()?;
    let named = rig.root.join("named-child");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_NAMED_CHILD", utf8(&named)?),
            ("STUB_OTHER_PID", &other.id().to_string()),
        ],
    )?;
    let other_ended = other.try_wait()?;
    if other_ended.is_none() {
        other.kill()?;
    }
    let _ = other.wait();
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let pid: u32 = fs::read_to_string(&named)?.trim().parse()?;
    assert!(
        other_ended.is_none(),
        "the sweep ended process {}, of another session: {other_ended:?}",
        other.id()
    );
    assert!(
        !alive(pid),
        "the child named like another process outlived its run"
    );
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A sweep still going when a signal ends the eval still ends what its run left behind, and the
/// eval waits for it before it exits: a HUP to the eval's whole process group, as a hangup sends,
/// reaches the sweep too, which ignores it; a TERM to the eval alone leaves the sweep running, and
/// the eval's cleanup waits for it. With no signal the run passes. The sweep's reading of the
/// session is slowed so the signal lands during it. The eval prints into a file, not a pipe: the
/// sweep holds the eval's output, so a pipe would close only once the sweep ended, and the test
/// reads the processes left as soon as the eval itself exits.
#[test]
fn a_sweep_in_flight_ends_what_its_run_left_though_a_signal_ends_the_eval() -> Result<()> {
    for (label, signal, group, code) in [
        ("eval-sweep-no-signal", None, false, 0),
        ("eval-sweep-hup-group", Some("-HUP"), true, 1),
        ("eval-sweep-term-eval", Some("-TERM"), false, 1),
    ] {
        let rig = Rig::new(label)?;
        watch_scans(&rig)?;
        let started = rig.root.join("scan-started");
        let child = rig.root.join("lease-child");
        let printed_to = rig.root.join("eval.out");
        let mut eval = rig
            .command("out", "1", "1", free_ports(1)?)
            .args(["--installed", "--max-cost", "5"])
            .env("STUB_WRITE", "1")
            .env("STUB_LEASE_CHILD", &child)
            .env("STUB_SCAN_STARTED", &started)
            .env("STUB_SCAN_DELAY", "5")
            .process_group(0)
            .stdout(fs::File::create(&printed_to)?)
            .stderr(Stdio::from(fs::File::create(rig.root.join("eval.err"))?))
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(600);
        while !started.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(100));
        }
        let reached = started.exists();
        if let Some(signal) = signal {
            let target = if group {
                format!("-{}", eval.id())
            } else {
                eval.id().to_string()
            };
            Command::new("kill")
                .args([signal, "--", &target])
                .status()?;
        }
        let status = eval.wait()?;
        let survivors = rig.survivors()?;
        kill_all(&survivors);
        let printed = format!(
            "{}{}",
            fs::read_to_string(&printed_to)?,
            fs::read_to_string(rig.root.join("eval.err"))?
        );
        anyhow::ensure!(reached, "{label}: no sweep started: {printed}");
        assert_eq!(status.code(), Some(code), "{label}: {printed}");
        assert!(
            survivors.is_empty(),
            "{label}: what the run left outlived the eval: {survivors:#?}"
        );
    }
    Ok(())
}

/// A left-over that keeps forking is ended with all it forked: a process forked while the session
/// was read is in the next reading, and the session is read again until a reading finds none, both
/// after the run ends and at a stop. The left-over forks a `sleep 600` every 0.2 s and each reading
/// is slowed by 3 s, so one reading alone misses some; one that forked 3 times, all before the run
/// ended, is the control.
#[test]
fn a_left_over_that_keeps_forking_leaves_nothing_behind() -> Result<()> {
    for (label, forks, stop) in [
        ("eval-fork-during-sweep", "", false),
        ("eval-fork-before-sweep", "3", false),
        ("eval-fork-during-stop", "", true),
    ] {
        let rig = Rig::new(label)?;
        watch_scans(&rig)?;
        let forker = rig.root.join("forker");
        let mut env = vec![
            ("STUB_FORKER", utf8(&forker)?),
            ("STUB_FORKS", forks),
            ("STUB_SCAN_DELAY", "3"),
        ];
        let max_cost = if stop {
            env.extend([("STUB_COST", "1.5"), ("STUB_SLEEP", "600")]);
            "1"
        } else {
            env.push(("STUB_WRITE", "1"));
            "5"
        };
        let output = rig.run("out", "1", &["--max-cost", max_cost], &env)?;
        let survivors = rig.survivors()?;
        kill_all(&survivors);
        let printed = text(&output);
        assert_eq!(
            output.status.code(),
            Some(i32::from(stop)),
            "{label}: {printed}"
        );
        assert!(
            survivors.is_empty(),
            "{label}: {} processes outlived the eval: {survivors:#?}",
            survivors.len()
        );
    }
    Ok(())
}

/// The rig's sentinels still running.
fn sentinels(rig: &Rig) -> Result<Vec<String>> {
    Ok(rig
        .survivors()?
        .into_iter()
        .filter(|line| line.contains("ctx-eval-sentinel"))
        .collect())
}

/// A sentinel ends with the eval, however the eval ends: a KILL leaves the eval no cleanup, and the
/// sentinel of the run then in flight, which watches the eval's process, ends within about a
/// second. The control is an eval that exits as it should. The test ends the run the KILL leaves.
#[test]
fn a_killed_eval_leaves_no_sentinel() -> Result<()> {
    for (label, kill) in [
        ("eval-sentinel-killed", true),
        ("eval-sentinel-exit", false),
    ] {
        let rig = Rig::new(label)?;
        let turned = rig.root.join("turned");
        let mut command = rig.command("out", "1", "1", free_ports(1)?);
        command
            .args(["--installed", "--max-cost", "5"])
            .stdout(fs::File::create(rig.root.join("eval.out"))?)
            .stderr(Stdio::from(fs::File::create(rig.root.join("eval.err"))?));
        if kill {
            command.env("STUB_TOUCH", &turned).env("STUB_SLEEP", "600");
        } else {
            command.env("STUB_WRITE", "1");
        }
        let mut eval = command.spawn()?;
        let mut before = Vec::new();
        if kill {
            let deadline = Instant::now() + Duration::from_secs(600);
            while !turned.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            before = sentinels(&rig)?;
            Command::new("kill")
                .args(["-KILL", &eval.id().to_string()])
                .status()?;
        }
        let status = eval.wait()?;
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut left = sentinels(&rig)?;
        while !left.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(200));
            left = sentinels(&rig)?;
        }
        // The run a KILLed eval leaves runs on, its runner asleep: end its whole session.
        let survivors = rig.survivors()?;
        for line in survivors.iter().filter(|line| line.contains("run-case.sh")) {
            if let Some((leader, _)) = line.split_once(':') {
                let _ = Command::new("pkill").args(["-KILL", "-s", leader]).status();
            }
        }
        kill_all(&rig.survivors()?);
        let printed = format!(
            "{}{}",
            fs::read_to_string(rig.root.join("eval.out"))?,
            fs::read_to_string(rig.root.join("eval.err"))?
        );
        if kill {
            anyhow::ensure!(
                !before.is_empty(),
                "{label}: no sentinel before the KILL: {printed}"
            );
        } else {
            assert_eq!(status.code(), Some(0), "{label}: {printed}");
        }
        assert!(left.is_empty(), "{label}: sentinels left: {left:#?}");
    }
    Ok(())
}

/// A sweep that outlives an eval ended by a KILL reads the session no more once the session's
/// sentinel has ended with the eval, since its number may then be another session's: the eval gets
/// the KILL as the sweep's first, slowed, reading starts, while a left-over that keeps forking would
/// call for a second. Every reading the sweep made found the sentinel running.
#[test]
fn a_sweep_stops_reading_once_its_sentinel_ends() -> Result<()> {
    let rig = Rig::new("eval-sweep-orphaned")?;
    watch_scans(&rig)?;
    let log = rig.root.join("scans.log");
    let started = rig.root.join("scan-started");
    let forker = rig.root.join("forker");
    let mut eval = rig
        .command("out", "1", "1", free_ports(1)?)
        .args(["--installed", "--max-cost", "5"])
        .env("STUB_WRITE", "1")
        .env("STUB_FORKER", &forker)
        .env("STUB_SCAN_LOG", &log)
        .env("STUB_SCAN_STARTED", &started)
        .env("STUB_SCAN_DELAY", "6")
        .stdout(fs::File::create(rig.root.join("eval.out"))?)
        .stderr(Stdio::from(fs::File::create(rig.root.join("eval.err"))?))
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(600);
    while !started.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
    }
    let reached = started.exists();
    Command::new("kill")
        .args(["-KILL", &eval.id().to_string()])
        .status()?;
    eval.wait()?;
    // The sweep, a subshell of the eval's, runs on; wait for it to end.
    let deadline = Instant::now() + Duration::from_secs(120);
    while rig
        .survivors()?
        .iter()
        .any(|line| line.contains("scripts/eval"))
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(500));
    }
    let sweeping = rig
        .survivors()?
        .into_iter()
        .filter(|line| line.contains("scripts/eval"))
        .collect::<Vec<_>>();
    // The left-over the stopped sweep leaves forks on: end it first, then all it started.
    if let Ok(pid) = fs::read_to_string(&forker) {
        let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
    }
    kill_all(&rig.survivors()?);
    let scans = fs::read_to_string(&log).unwrap_or_default();
    anyhow::ensure!(reached, "no sweep started: {scans:?}");
    assert!(sweeping.is_empty(), "the sweep never ended: {sweeping:#?}");
    assert!(
        !scans.is_empty() && scans.lines().all(|line| line == "with"),
        "a reading of the session with no sentinel: {scans:?}"
    );
    Ok(())
}

/// The turns a finished run's left-over logs before its sweep ends it count in the run's cost: the
/// run is concluded once the sweep ends, so runs.tsv, which the summary's cost reads, holds the
/// cost the job log holds. The left-over logs a turn of $0.001 every 0.25 s, and the sweep is
/// slowed by 2 s, so a conclusion made before the sweep ended would miss some.
#[test]
fn a_left_over_turn_counts_in_its_runs_cost() -> Result<()> {
    let rig = Rig::new("eval-sweep-spender")?;
    watch_scans(&rig)?;
    let spender = rig.root.join("spender");
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5"],
        &[
            ("STUB_WRITE", "1"),
            ("STUB_SPENDER", utf8(&spender)?),
            ("STUB_SCAN_DELAY", "2"),
        ],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    let job_log = fs::read_to_string(rig.root.join("out/runs").join(CASE).join("1/run.log"))?;
    let turns: Vec<f64> = job_log
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|turn| turn.get("type").and_then(Value::as_str) == Some("message_end"))
        .filter_map(|turn| turn.get("cost").and_then(Value::as_f64))
        .collect();
    let logged: f64 = turns.iter().sum();
    let runs = fs::read_to_string(rig.root.join("out/runs.tsv"))?;
    let line = runs.lines().next().context("a run line")?;
    let counted: f64 = line.split('\t').nth(3).context("a cost column")?.parse()?;
    anyhow::ensure!(turns.len() > 2, "the left-over logged no turn: {job_log}");
    assert!(
        (counted - logged).abs() < 1e-9,
        "runs.tsv counts {counted} where the job log holds {logged} in {} turns: {line:?}",
        turns.len()
    );
    assert!(survivors.is_empty(), "{survivors:#?}");
    Ok(())
}

/// A judging's left-over ends before its run is concluded: a `curl` that starts a child, in the
/// judging's session and a process group of its own, on the call about the run's claim leaves it
/// behind once judge.sh has its verdict, and the judging's sweep ends it. The run passes.
#[test]
fn a_judgings_left_over_ends_with_it() -> Result<()> {
    let claimed = format!("{RECORD}\texists\tyes\t{CLAIM}\n");
    let rig = judge_rig(
        "eval-sweep-judging",
        &[("judge-left-over", &claimed, &asserting(CLAIM), None)],
    )?;
    let model = ModelStandIn::start()?;
    let set = agreeing_set(&rig.root)?;
    let left = rig.root.join("judge-left-over");
    support::write_executable(
        &rig.bin.join("curl"),
        &format!(
            "#!/bin/sh\n\
             for arg in \"$@\"; do case \"$arg\" in @-) ;; @*) request=\"${{arg#@}}\" ;; esac; done\n\
             if [ ! -e '{left}' ] && grep -qF 'scheduler proofs' \"${{request:-/dev/null}}\" 2>/dev/null; then\n\
             \x20   python3 -c 'import os, sys, time\n\
             os.setpgid(0, 0)\n\
             open(sys.argv[1], \"w\").write(\"%d\\n\" % os.getpid())\n\
             time.sleep(600)' '{left}' </dev/null >/dev/null 2>&1 &\n\
             \x20   while [ ! -e '{left}' ]; do sleep 0.1; done\n\
             fi\n\
             exec '{curl}' \"$@\"\n",
            left = left.display(),
            curl = real_command("curl")?.display()
        ),
    )?;
    let output = rig.run(
        "out",
        "1",
        &["--max-cost", "5", "--judge-calibration", utf8(&set)?],
        &[("CTX_MODEL_BASE_URL", &model.url)],
    )?;
    let survivors = rig.survivors()?;
    kill_all(&survivors);
    let printed = text(&output);
    assert_eq!(output.status.code(), Some(0), "{printed}");
    printed_line_holds(
        &printed,
        "eval: case judge-left-over run 1: pass ",
        &[],
        &["1", "1"],
    )?;
    anyhow::ensure!(
        left.exists(),
        "the judge's curl left nothing behind: {printed}"
    );
    assert!(
        survivors.is_empty(),
        "the judging's left-over outlived it: {survivors:#?}"
    );
    Ok(())
}

/// How a stand-in `tail` answers a call given `--pid`; it runs the real one for every other call.
#[derive(Clone, Copy)]
enum TailOnPid {
    /// Fails as the `tail` of `BusyBox` does, its usage on the lines after the error.
    Refuse,
    /// Runs the real one from a shell script, whose interpreter drops the name the eval gives it,
    /// so the sentinel's command line never names the sentinel.
    Unnamed,
}

/// Puts on the rig's PATH a stand-in `tail` that answers a call given `--pid` as `on_pid` says.
fn tail_stand_in(rig: &Rig, on_pid: TailOnPid) -> Result<()> {
    let answer = match on_pid {
        TailOnPid::Refuse => {
            "printf '%s\\n' \"tail: unrecognized option '$1'\" \
             'BusyBox v1.36.1 (2024-06-10 07:11:47 UTC) multi-call binary.' '' \
             'Usage: tail [OPTIONS] [FILE]...' >&2; exit 1"
        }
        TailOnPid::Unnamed => ":",
    };
    support::write_executable(
        &rig.bin.join("tail"),
        &format!(
            "#!/bin/sh\ncase \"${{1:-}}\" in --pid=*) {answer} ;; esac\nexec '{}' \"$@\"\n",
            real_command("tail")?.display()
        ),
    )
}

/// A stand-in `sleep` that ends a session's sentinel right after the session's leader has seen
/// it running. The sentinel is the real `tail`, a compiled program, so it keeps the name the eval
/// gives it and the leader's first check finds it. The leader then pauses with `sleep 0.2` before
/// it checks again (scripts/eval, `start_session`). This `sleep`, called so by a leader, whose
/// command line is `bash -c <script> bash <sentinel file> <eval pid> <command>…`, KILLs the
/// sentinel the file names and waits until it has ended before it sleeps, so the second check
/// finds it gone whatever the load. Every other call is the real `sleep`'s.
const SENTINEL_ENDER: &str = r#"#!/usr/bin/env python3
import os, sys, time
real = '@REAL@'
def ended(pid):
    try:
        with open(f"/proc/{pid}/stat") as stat:
            return stat.read().rsplit(") ", 1)[1].startswith("Z")
    except OSError:
        return True
if sys.argv[1:] == ["0.2"]:
    try:
        with open(f"/proc/{os.getppid()}/cmdline", "rb") as cmdline:
            leader = cmdline.read().split(b"\0")
    except OSError:
        leader = []
    if leader[:2] == [b"bash", b"-c"] and len(leader) > 4 and leader[4].endswith(b"sentinel"):
        file = leader[4].decode()
        with open(file) as named:
            pid = int(named.read().strip())
        os.kill(pid, 9)
        while not ended(pid):
            time.sleep(0.01)
os.execv(real, [real] + sys.argv[1:])
"#;

/// Puts [`SENTINEL_ENDER`] on the rig's PATH as `sleep`.
fn sentinel_ender(rig: &Rig) -> Result<()> {
    support::write_executable(
        &rig.bin.join("sleep"),
        &SENTINEL_ENDER.replace("@REAL@", &real_command("sleep")?.to_string_lossy()),
    )
}

/// The eval stops at start when `tail --pid` does not work, as with the `tail` of `BusyBox`, which
/// refuses the option: each local session's sentinel is GNU `tail --pid`, and without one no
/// session could be read safely. The eval prints one line why, which names the first line of the
/// error `tail` printed and none of the usage after it, and starts nothing. With the real `tail`
/// the run passes.
#[test]
fn a_tail_without_pid_stops_the_eval_at_start() -> Result<()> {
    for (label, refuse) in [("eval-tail-refuses", true), ("eval-tail-gnu", false)] {
        let rig = Rig::new(label)?;
        if refuse {
            tail_stand_in(&rig, TailOnPid::Refuse)?;
        }
        let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
        let printed = text(&output);
        if refuse {
            assert_eq!(output.status.code(), Some(2), "{label}: {printed}");
            assert!(output.stdout.is_empty(), "{label}: {printed}");
            assert!(
                printed.starts_with("eval: tail --pid=")
                    && printed.lines().count() == 1
                    && printed.contains("unrecognized option '--pid=")
                    && !printed.contains("BusyBox v")
                    && !printed.contains("Usage:"),
                "{label}: {printed:?}"
            );
            assert_eq!(rig.calls(), "", "{label}: no runner started: {printed}");
        } else {
            assert_eq!(output.status.code(), Some(0), "{label}: {printed}");
            printed_line_holds(
                &printed,
                &format!("eval: case {CASE} run 1: pass "),
                &[],
                &["2", "2"],
            )?;
        }
    }
    Ok(())
}

/// What a test puts on the rig's PATH so a session's sentinel fails one of the leader's checks.
#[derive(Clone, Copy)]
enum FailedCheck {
    /// The real `tail` as the sentinel, ended right after the leader's first check finds it
    /// ([`SENTINEL_ENDER`]), so the second one, 0.2 s after, finds it gone.
    Second,
    /// A `tail` whose command line never takes the sentinel's name, so the first check never
    /// finds it.
    First,
}

/// Nothing runs in a session whose sentinel is not running, and a session where nothing ran is
/// no unswept one. A sentinel ended right after the session's leader has seen it is caught by the
/// leader's second look ("ended at once"), and one whose command line never takes the sentinel's
/// name by its first ("did not start"); each leaves the run with no verdict before its runner
/// starts, with no warning, no unswept line and no unswept.tsv, since nothing in the session is
/// left to end. With neither stand-in the run passes.
#[test]
fn a_sentinel_that_ends_at_once_lets_nothing_run() -> Result<()> {
    for (label, failed, why) in [
        (
            "eval-sentinel-ends",
            Some(FailedCheck::Second),
            "ended at once",
        ),
        (
            "eval-sentinel-unnamed",
            Some(FailedCheck::First),
            "did not start",
        ),
        ("eval-sentinel-lasts", None, ""),
    ] {
        let rig = Rig::new(label)?;
        match failed {
            Some(FailedCheck::Second) => sentinel_ender(&rig)?,
            Some(FailedCheck::First) => tail_stand_in(&rig, TailOnPid::Unnamed)?,
            None => {}
        }
        let output = rig.run("out", "1", &["--max-cost", "5"], &[("STUB_WRITE", "1")])?;
        let survivors = rig.survivors()?;
        kill_all(&survivors);
        let printed = text(&output);
        if failed.is_some() {
            assert_eq!(output.status.code(), Some(1), "{label}: {printed}");
            let line = printed
                .lines()
                .find(|line| line.starts_with(&format!("eval: case {CASE} run 1: error: ")))
                .with_context(|| format!("{label}: no error line: {printed}"))?;
            assert!(
                line.contains("could not be set up twice")
                    && line.contains(&format!("the sentinel of the session, tail --pid, {why}")),
                "{label}: {line}"
            );
            assert_eq!(rig.calls(), "", "{label}: no runner started: {printed}");
            let unswept: Vec<&str> = printed
                .lines()
                .filter(|line| {
                    line.starts_with("eval: WARNING: ") || line.starts_with("eval: unswept: ")
                })
                .collect();
            assert!(
                unswept.is_empty(),
                "{label}: a session where nothing ran is reported unswept: {unswept:#?}"
            );
            assert!(
                !rig.root.join("out/unswept.tsv").exists(),
                "{label}: unswept.tsv was written"
            );
        } else {
            assert_eq!(output.status.code(), Some(0), "{label}: {printed}");
        }
        assert!(survivors.is_empty(), "{label}: {survivors:#?}");
    }
    Ok(())
}

/// A sentinel that ends early, killed from inside its session, leaves the eval unable to read the
/// session safely: it ends nothing there, since a KILL could reach another session's process,
/// prints a warning naming the run and the session, and its summary's unswept line names the run.
/// The eval exits 1 after its summary, and so does `summarize` of its out directory, so the exit
/// status alone does not read it as a clean one. A bystander in another session runs on
/// throughout. The lease child the run left outlives the eval, as the warning says, and the test
/// ends it; with the sentinel left alone there is no warning, the lease child is ended, and both
/// exit 0.
#[test]
fn a_sentinel_killed_early_is_warned_of_and_ends_nothing_outside() -> Result<()> {
    for (label, kill) in [
        ("eval-sentinel-killed-early", true),
        ("eval-sentinel-kept", false),
    ] {
        let rig = Rig::new(label)?;
        let mut bystander = Command::new("sleep").arg("600").spawn()?;
        let child = rig.root.join("lease-child");
        let output = rig.run(
            "out",
            "1",
            &["--max-cost", "5"],
            &[
                ("STUB_WRITE", "1"),
                ("STUB_LEASE_CHILD", utf8(&child)?),
                ("STUB_KILL_SENTINEL", if kill { "1" } else { "0" }),
            ],
        )?;
        let bystander_ended = bystander.try_wait()?;
        if bystander_ended.is_none() {
            bystander.kill()?;
        }
        let _ = bystander.wait();
        let survivors = rig.survivors()?;
        kill_all(&survivors);
        let printed = text(&output);
        assert_eq!(
            output.status.code(),
            Some(i32::from(kill)),
            "{label}: {printed}"
        );
        let summarized = eval(&rig.root, &rig.bin)
            .arg("summarize")
            .arg(rig.root.join("out"))
            .output()?;
        let summarized_text = text(&summarized);
        assert_eq!(
            summarized.status.code(),
            Some(i32::from(kill)),
            "{label}: summarize: {summarized_text}"
        );
        assert_eq!(
            summarized_text.contains("eval: unswept: "),
            kill,
            "{label}: summarize: {summarized_text}"
        );
        assert!(
            bystander_ended.is_none(),
            "{label}: the bystander in another session was ended: {bystander_ended:?}"
        );
        let lease_left = survivors.iter().any(|line| line.contains("lease-child"));
        let warned = printed.lines().find(|line| {
            line.starts_with(&format!("eval: WARNING: case {CASE} run 1: its session "))
        });
        let unswept = printed
            .lines()
            .find(|line| line.starts_with("eval: unswept: "));
        if kill {
            let line = warned.with_context(|| format!("{label}: no warning: {printed}"))?;
            assert!(
                line.contains("cannot be read") && line.contains("may survive"),
                "{line}"
            );
            let line = unswept.with_context(|| format!("{label}: no unswept line: {printed}"))?;
            assert!(
                line.starts_with("eval: unswept: 1 session(s) ")
                    && line.ends_with(&format!(": case {CASE} run 1")),
                "{label}: {line}"
            );
            let summary = fs::read_to_string(rig.root.join("out/summary.txt"))?;
            assert!(summary.contains(line), "{label}: {summary}");
            assert!(
                lease_left,
                "{label}: the eval ended a process of the unread session"
            );
        } else {
            assert!(warned.is_none() && unswept.is_none(), "{label}: {printed}");
            assert!(!lease_left, "{label}: {survivors:#?}");
        }
    }
    Ok(())
}
