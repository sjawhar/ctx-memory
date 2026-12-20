//! A termination signal while a pass's chunk sessions run, through the runner's own
//! `start_session`, `wait_session`, `wait_sessions`, termination trap and seal, with a stand-in
//! omp: each chunk still running is stopped and marked terminated, each chunk is sealed once it
//! has exited, and a chunk that had ended keeps its own end.

use std::ffi::OsString;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use anyhow::{bail, ensure, Context as _, Result};
use serde_json::json;

use crate::fixtures::{script_function, write_executable};
use crate::pass_fixtures::{separate_records, PassRig, EXECUTION};

/// The pass these tests run, one that reads no context.
const PASS: &str = "waiting-on";

/// The runner's session functions, which take the place of the harness's stand-ins.
const SESSION_FUNCTIONS: &[&str] = &[
    "start_session",
    "wait_session_process",
    "wait_session",
    "wait_sessions",
    "terminate_sessions",
    "seal_opened_sessions",
    "summarize_events",
];

/// `setpriv` runs the command it is handed as it is.
const SETPRIV: &str = "#!/bin/sh\nwhile [ \"${1#--}\" != \"$1\" ]; do shift; done\nexec \"$@\"\n";

/// The omp of chunk session `<run>.<key>`: it writes its process id to `<session>.live` and runs
/// until `release-<key>` is in the rig's root, then ends with the pass's report as its final
/// answer. A termination signal ends it at once, with status 143. Either way it leaves
/// `<session>.exited` as it ends.
const OMP: &str = r#"#!/bin/sh
dir="$TEST_ROOT/data/agent-sessions/$CTX_SESSION"
trap 'touch "$dir.exited"; exit 143' TERM INT HUP
echo "$$" > "$dir.live"
while [ ! -f "$TEST_ROOT/release-${CTX_SESSION##*.}" ]; do sleep 0.02; done
cat "$TEST_ROOT/events-done"
touch "$dir.exited"
"#;

/// A run of [`PASS`] over `rig`'s records, one record a chunk, through the runner's own session
/// functions with [`OMP`] as each chunk's omp; the harness runs two chunk sessions at once, so two
/// records start as two chunks in one round. Its output is piped, and it leads a process group of
/// its own, so [`crate::progress::wait_for_child`] can stop every process it started.
fn live_pass(rig: &PassRig) -> Result<Command> {
    let bin = rig.root.join("bin");
    std::fs::create_dir(&bin)?;
    write_executable(&bin.join("setpriv"), SETPRIV)?;
    write_executable(&bin.join("omp"), OMP)?;
    let functions = SESSION_FUNCTIONS
        .iter()
        .map(|name| script_function(name))
        .collect::<Result<Vec<_>>>()?
        .join("\n");
    let mut command = rig.command(
        PASS,
        Some(1),
        &format!("{functions}\nagent_group=0\nrunner_root=\"$TEST_ROOT\"\nCTX_MODEL=example/model"),
    )?;
    command
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH")?),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    Ok(command)
}

/// Sends run `child` a termination signal once `ready` holds, and waits for the run to end. A run
/// that ends or stalls before `ready` holds is stopped, with every process it started, and the
/// wait fails.
fn terminate_when(
    rig: &PassRig,
    mut child: Child,
    what: &str,
    ready: impl FnMut() -> bool,
) -> Result<Output> {
    if let Err(stall) = crate::progress::wait_until(&mut child, &rig.root, what, ready) {
        let stderr = crate::progress::stop(child, &rig.root);
        bail!("{stall:#}: {stderr}");
    }
    let signalled = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()?
        .success();
    if !signalled {
        let stderr = crate::progress::stop(child, &rig.root);
        bail!("the run could not be sent a termination signal: {stderr}");
    }
    crate::progress::wait_for_child(child, &rig.root)
}

/// Chunk session `key`'s transcript directory.
fn session_dir(rig: &PassRig, key: &str) -> PathBuf {
    rig.root
        .join("data/agent-sessions")
        .join(format!("{EXECUTION}.{key}"))
}

/// The file beside transcript directory `dir` named the directory's name followed by `suffix`.
fn beside(dir: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(dir.as_os_str());
    name.push(suffix);
    PathBuf::from(name)
}

/// Whether the omp whose process id it wrote beside `dir` still lives.
fn still_lives(dir: &Path) -> Result<bool> {
    let path = beside(dir, ".live");
    let pid =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(Command::new("kill")
        .args(["-0", pid.trim()])
        .stderr(Stdio::null())
        .status()?
        .success())
}

/// How many `run-cycle:` lines `out` wrote that hold `needle`.
fn said(out: &Output, needle: &str) -> usize {
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    stdout
        .lines()
        .chain(stderr.lines())
        .filter(|line| line.starts_with("run-cycle: ") && line.contains(needle))
        .count()
}

/// Each chunk session `dir` of a run that ended has exited, its transcript is sealed, its capture
/// moved into its directory, and its omp no longer lives.
fn ensure_exited_and_sealed(dir: &Path, out: &Output) -> Result<()> {
    let name = dir.display();
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(
        beside(dir, ".exited").exists(),
        "{name}'s omp did not end: {stderr}"
    );
    ensure!(
        dir.join("events.jsonl").exists() && !beside(dir, ".events.json").exists(),
        "{name} was not sealed after it exited: {stderr}"
    );
    ensure!(
        !still_lives(dir)?,
        "{name}'s omp still lives after the pass ended: {stderr}"
    );
    Ok(())
}

/// A termination signal while both chunks of a round run stops both: the runner passes the signal
/// to each, marks each terminated, waits for each to exit, and seals each, so no session process
/// is left alive; the pass fails and says so once. Run again, the pass starts both chunks afresh
/// and completes them, and each one's sealed transcript of the terminated run stays beside the new
/// one.
#[test]
fn a_termination_stops_both_running_chunks_and_seals_them_once_they_exit() -> Result<()> {
    let rig = PassRig::new("pass-terminate-running", PASS, &separate_records(2))?;
    let mut command = live_pass(&rig)?;
    let dirs = [session_dir(&rig, "c1"), session_dir(&rig, "c2")];
    let out = terminate_when(
        &rig,
        command.spawn()?,
        "both chunk sessions to start",
        || dirs.iter().all(|dir| beside(dir, ".live").exists()),
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(
        !out.status.success() && said(&out, "termination signal") == 1,
        "the pass did not fail on the termination signal and say so once ({}): {stderr}",
        out.status
    );
    for dir in &dirs {
        ensure!(
            beside(dir, ".terminated").exists(),
            "{} was running and was not marked terminated: {stderr}",
            dir.display()
        );
        ensure_exited_and_sealed(dir, &out)?;
    }

    for key in ["c1", "c2"] {
        std::fs::write(rig.root.join(format!("release-{key}")), "")?;
    }
    let again = crate::progress::wait_for_child(command.spawn()?, &rig.root)?;
    ensure!(
        again.status.success() && said(&again, "2 of 2 chunk(s) complete") == 1,
        "the pass run again after a termination did not complete both chunks ({}): {}",
        again.status,
        String::from_utf8_lossy(&again.stderr)
    );
    for dir in &dirs {
        ensure!(
            dir.join("events.jsonl").exists() && dir.join("events.1.jsonl").exists(),
            "{} does not keep the terminated run's transcript beside the new one",
            dir.display()
        );
    }
    Ok(())
}

/// A termination signal marks only the chunk sessions still running. A chunk whose session ended
/// with its report before the signal keeps that end: it is not marked terminated, it is judged
/// finished with status 0, and the chunk is complete. The chunk still running is marked
/// terminated, judged on that, and fails. Both are sealed, and no session process is left alive.
#[test]
fn a_termination_marks_only_the_chunks_still_running() -> Result<()> {
    let rig = PassRig::new("pass-terminate-one", PASS, &separate_records(2))?;
    // The runner waits for its chunks in start order, so while it waits for chunk 1, chunk 2,
    // ended, is still among the sessions it holds as running, and the signal finds both.
    std::fs::write(rig.root.join("release-c2"), "")?;
    let (running, ended) = (session_dir(&rig, "c1"), session_dir(&rig, "c2"));
    let out = terminate_when(
        &rig,
        live_pass(&rig)?.spawn()?,
        "chunk 2 to end while chunk 1 runs",
        || beside(&ended, ".ended").exists() && beside(&running, ".live").exists(),
    )?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    ensure!(
        !out.status.success() && said(&out, "termination signal") == 1,
        "the pass did not fail on the termination signal and say so once ({}): {stderr}",
        out.status
    );
    ensure!(
        !beside(&ended, ".terminated").exists(),
        "the chunk that had ended was marked terminated: {stderr}"
    );
    ensure!(
        beside(&running, ".terminated").exists(),
        "the running chunk was not marked terminated: {stderr}"
    );
    let ended_result = rig.session_file(&format!("{EXECUTION}.c2.result.json"))?;
    ensure!(
        ended_result.pointer("/status") == Some(&json!(0)) && said(&out, "chunk 2 complete") == 1,
        "the chunk that had ended was not judged on its own end: {ended_result}: {stderr}"
    );
    let running_result = rig.session_file(&format!("{EXECUTION}.c1.result.json"))?;
    ensure!(
        running_result.pointer("/status") != Some(&json!(0)) && said(&out, "chunk 1 failed") == 1,
        "the terminated chunk was not judged failed: {running_result}: {stderr}"
    );
    ensure_exited_and_sealed(&running, &out)?;
    ensure_exited_and_sealed(&ended, &out)
}
