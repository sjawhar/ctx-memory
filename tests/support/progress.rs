//! Waits on a run a test started by the run's own progress, not by a deadline from its start.
//!
//! A fixed deadline cannot tell a hung run from a slow one: on a loaded machine a run that works
//! normally can take several times as long, and the deadline fails it. So a wait here fails only
//! when the run has made no progress for [`IDLE_LIMIT`]: no new output, and no file under its
//! root created, removed, grown or touched. A run that keeps making progress gets up to
//! [`RUN_CAP`] in all.

#![allow(dead_code)]

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};

/// How long a run may go without progress before a wait takes it for hung.
pub(super) const IDLE_LIMIT: Duration = Duration::from_secs(120);

/// The most a wait gives a run, however much progress it makes.
pub(super) const RUN_CAP: Duration = Duration::from_secs(600);

/// How often a wait looks at the run.
const POLL: Duration = Duration::from_millis(50);

/// What a test can see of a run's progress: the files under its root and the bytes of output it
/// has written, and when either last changed.
pub(super) struct Progress {
    root: PathBuf,
    files: u64,
    output: usize,
    moved: Instant,
    started: Instant,
    idle_limit: Duration,
    cap: Duration,
}

impl Progress {
    /// Starts watching the run whose files are under `root`, with [`IDLE_LIMIT`] and [`RUN_CAP`].
    pub(super) fn new(root: &Path) -> Self {
        Self::with_limits(root, IDLE_LIMIT, RUN_CAP)
    }

    /// Starts watching the run whose files are under `root`: it may go `idle_limit` without
    /// progress, and run for `cap` in all.
    pub(super) fn with_limits(root: &Path, idle_limit: Duration, cap: Duration) -> Self {
        let now = Instant::now();
        Self {
            root: root.to_owned(),
            files: fingerprint(root),
            output: 0,
            moved: now,
            started: now,
            idle_limit,
            cap,
        }
    }

    /// Notes the run's state now, with `output` bytes of output written so far. Fails when the
    /// run has made no progress for its idle limit, or has run for its cap.
    pub(super) fn check(&mut self, output: usize) -> Result<()> {
        let files = fingerprint(&self.root);
        if files != self.files || output != self.output {
            self.files = files;
            self.output = output;
            self.moved = Instant::now();
        }
        let idle = self.moved.elapsed();
        if idle >= self.idle_limit {
            return Err(anyhow!(
                "the run made no progress for {idle:?}: no new output, and no file under {} changed",
                self.root.display()
            ));
        }
        let ran = self.started.elapsed();
        if ran >= self.cap {
            return Err(anyhow!("the run was still going after {ran:?}"));
        }
        Ok(())
    }
}

/// A hash of every path under `root`, with each file's length and modification time. An entry
/// that cannot be read, as one removed while the walk runs, counts as absent.
fn fingerprint(root: &Path) -> u64 {
    let mut hasher = DefaultHasher::new();
    let mut pending = vec![root.to_owned()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        paths.sort();
        for path in paths {
            let Ok(metadata) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            path.hash(&mut hasher);
            metadata.len().hash(&mut hasher);
            if let Ok(modified) = metadata.modified() {
                modified.hash(&mut hasher);
            }
            if metadata.is_dir() {
                pending.push(path);
            }
        }
    }
    hasher.finish()
}

/// Waits until `done` holds, while `child`, the run whose files are under `root`, makes progress.
/// A run that ends first fails the wait at once. The caller stops the run when the wait fails.
pub(super) fn wait_until(
    child: &mut Child,
    root: &Path,
    what: &str,
    mut done: impl FnMut() -> bool,
) -> Result<()> {
    let mut progress = Progress::new(root);
    while !done() {
        if let Some(status) = child.try_wait()? {
            if done() {
                break;
            }
            return Err(anyhow!("the run ended ({status}) before {what}"));
        }
        progress
            .check(0)
            .map_err(|stall| stall.context(format!("waiting for {what}")))?;
        std::thread::sleep(POLL);
    }
    Ok(())
}

/// Kills `child`, with every process of its group when it leads one, and returns what it wrote to
/// its piped standard error: how a test stops a run whose wait failed.
pub(super) fn stop(mut child: Child, root: &Path) -> String {
    kill_group(child.id());
    let _ = child.kill();
    match wait_for_child(child, root) {
        Ok(output) => String::from_utf8_lossy(&output.stderr).into_owned(),
        Err(failure) => format!("{failure:#}"),
    }
}

/// Kills every process of the group `leader` leads.
fn kill_group(leader: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", "--", &format!("-{leader}")])
        .stderr(Stdio::null())
        .status();
}

/// Reads one of a child's output pipes as it comes, into a buffer a wait can measure.
fn drain(
    pipe: Option<impl std::io::Read + Send + 'static>,
) -> (Arc<Mutex<Vec<u8>>>, Option<std::thread::JoinHandle<()>>) {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let reader = pipe.map(|mut pipe| {
        let buffer = Arc::clone(&buffer);
        std::thread::spawn(move || {
            let mut chunk = [0_u8; 4096];
            while let Ok(read) = pipe.read(&mut chunk) {
                if read == 0 {
                    break;
                }
                if let (Ok(mut buffer), Some(read)) = (buffer.lock(), chunk.get(..read)) {
                    buffer.extend_from_slice(read);
                }
            }
        })
    });
    (buffer, reader)
}

fn taken(buffer: &Arc<Mutex<Vec<u8>>>) -> Vec<u8> {
    buffer
        .lock()
        .map(|mut buffer| std::mem::take(&mut *buffer))
        .unwrap_or_default()
}

fn length(buffer: &Arc<Mutex<Vec<u8>>>) -> usize {
    buffer.lock().map_or(0, |buffer| buffer.len())
}

/// Waits for `child`, whose files are under `root`, to end, reading its piped output as it comes,
/// with [`IDLE_LIMIT`] and [`RUN_CAP`]. A child that stalls is killed, with every process of its
/// group when it leads one, and the wait fails with what it wrote to standard error.
pub(super) fn wait_for_child(child: Child, root: &Path) -> Result<Output> {
    wait_for_child_within(child, root, IDLE_LIMIT, RUN_CAP)
}

/// [`wait_for_child`], with a run that may go `idle_limit` without progress and run for `cap`.
pub(super) fn wait_for_child_within(
    mut child: Child,
    root: &Path,
    idle_limit: Duration,
    cap: Duration,
) -> Result<Output> {
    let (stdout, stdout_reader) = drain(child.stdout.take());
    let (stderr, stderr_reader) = drain(child.stderr.take());
    let mut progress = Progress::with_limits(root, idle_limit, cap);
    // The run is over only once it has exited and its output pipes have closed: a process it
    // started can outlive it and hold them, and must not hold the test.
    let mut status = None;
    let outcome = loop {
        if status.is_none() {
            status = child.try_wait()?;
        }
        let drained = [&stdout_reader, &stderr_reader]
            .into_iter()
            .flatten()
            .all(std::thread::JoinHandle::is_finished);
        if let (Some(status), true) = (status, drained) {
            break Ok(status);
        }
        if let Err(stall) = progress.check(length(&stdout) + length(&stderr)) {
            kill_group(child.id());
            if status.is_none() {
                let _ = child.kill();
                let _ = child.wait();
            }
            break Err(match status {
                Some(status) => stall.context(format!(
                    "the run ended ({status}), but processes it started still held its output"
                )),
                None => stall,
            });
        }
        std::thread::sleep(POLL);
    };
    let stderr = taken(&stderr);
    match outcome {
        Ok(status) => {
            for reader in [stdout_reader, stderr_reader].into_iter().flatten() {
                let _ = reader.join();
            }
            Ok(Output {
                status,
                stdout: taken(&stdout),
                stderr,
            })
        }
        // A reader still blocked on a pipe a process outside the group holds is left to end with
        // that process.
        Err(stall) => Err(anyhow!(
            "{stall:#}; its standard error: {}",
            String::from_utf8_lossy(&stderr)
        )),
    }
}

/// A run that ends before what a wait waits for fails the wait as having ended, not as having
/// stalled, and [`stop`] still reads what it wrote to standard error.
#[test]
fn a_wait_fails_as_ended_when_the_run_has_ended() -> Result<()> {
    use std::os::unix::process::CommandExt as _;
    let root = std::env::temp_dir().join(format!("ctx-progress-ended-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir(&root)?;
    let mut child = Command::new("sh")
        .args(["-c", "echo the run gave up >&2; exit 3"])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()?;
    let waited = wait_until(&mut child, &root, "a file that never appears", || false);
    let stderr = stop(child, &root);
    let _ = std::fs::remove_dir_all(&root);
    let failure = format!(
        "{:#}",
        waited.err().ok_or_else(|| anyhow!("the wait passed"))?
    );
    assert!(failure.contains("the run ended"), "{failure}");
    assert!(stderr.contains("the run gave up"), "{stderr}");
    Ok(())
}
