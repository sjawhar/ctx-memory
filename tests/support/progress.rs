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
}

impl Progress {
    /// Starts watching the run whose files are under `root`.
    pub(super) fn new(root: &Path) -> Self {
        let now = Instant::now();
        Self {
            root: root.to_owned(),
            files: fingerprint(root),
            output: 0,
            moved: now,
            started: now,
        }
    }

    /// Notes the run's state now, with `output` bytes of output written so far. Fails when the
    /// run has made no progress for [`IDLE_LIMIT`], or has run for [`RUN_CAP`].
    pub(super) fn check(&mut self, output: usize) -> Result<()> {
        let files = fingerprint(&self.root);
        if files != self.files || output != self.output {
            self.files = files;
            self.output = output;
            self.moved = Instant::now();
        }
        let idle = self.moved.elapsed();
        if idle >= IDLE_LIMIT {
            return Err(anyhow!(
                "the run made no progress for {idle:?}: no new output, and no file under {} changed",
                self.root.display()
            ));
        }
        let ran = self.started.elapsed();
        if ran >= RUN_CAP {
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

/// Waits until `done` holds, while the run whose files are under `root` makes progress. The
/// caller stops the run when the wait fails.
pub(super) fn wait_until(root: &Path, what: &str, mut done: impl FnMut() -> bool) -> Result<()> {
    let mut progress = Progress::new(root);
    while !done() {
        progress
            .check(0)
            .map_err(|stall| stall.context(format!("waiting for {what}")))?;
        std::thread::sleep(POLL);
    }
    Ok(())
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

/// Waits for `child`, whose files are under `root`, to end, reading its piped output as it comes.
/// A child that stalls is killed, with every process of its group when it leads one, and the wait
/// fails with what it wrote to standard error.
pub(super) fn wait_for_child(mut child: Child, root: &Path) -> Result<Output> {
    let (stdout, stdout_reader) = drain(child.stdout.take());
    let (stderr, stderr_reader) = drain(child.stderr.take());
    let mut progress = Progress::new(root);
    let outcome = loop {
        if let Some(status) = child.try_wait()? {
            break Ok(status);
        }
        if let Err(stall) = progress.check(length(&stdout) + length(&stderr)) {
            let _ = Command::new("kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .stderr(Stdio::null())
                .status();
            let _ = child.kill();
            let _ = child.wait();
            break Err(stall);
        }
        std::thread::sleep(POLL);
    };
    for reader in [stdout_reader, stderr_reader].into_iter().flatten() {
        let _ = reader.join();
    }
    let stderr = taken(&stderr);
    match outcome {
        Ok(status) => Ok(Output {
            status,
            stdout: taken(&stdout),
            stderr,
        }),
        Err(stall) => Err(anyhow!(
            "{stall:#}; its standard error: {}",
            String::from_utf8_lossy(&stderr)
        )),
    }
}
