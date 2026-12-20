//! Windows mode's recovery release must leave what main's runner left. The baseline is main's own
//! output, captured once from its runner at commit 3976c6ad by
//! `tests/fixtures/release-baseline/capture.sh`, whose header says how to capture it again. That
//! script and this test run the release through the same fixture and stand-ins, the fixture's
//! `release.sh`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{ensure, Context as _, Result};

use crate::fixtures::{remove_scratch, repo, runner_lib, scratch};

/// The release as this runner's run-cycle.sh runs it in windows mode: `release_thread` alone,
/// which makes the disposition ledger and reads the thread state itself. Its arguments are the
/// fixture directory, the runner directory and the directory to run in.
const RELEASE: &str = r#"RELEASE_FIXTURE="$1"
. "$RELEASE_FIXTURE/release.sh"
release_run "$2" 'CTX_INGEST_MODE=windows
release_thread "$RELEASE_KEY" "$RELEASE_REASON"' "$3"
"#;

/// The runner the test releases with: this checkout's, or the one whose library
/// `CTX_TEST_THREAD_RUNNER_LIB` names, with its `run-cycle.sh` beside that library, so that the
/// test can run against another runner, such as a deliberately broken copy.
fn release_runner() -> Result<PathBuf> {
    let lib = std::env::var_os("CTX_TEST_THREAD_RUNNER_LIB").map_or_else(runner_lib, PathBuf::from);
    lib.parent()
        .map(Path::to_path_buf)
        .with_context(|| format!("{} has no parent directory", lib.display()))
}

/// The files under `dir`, by their paths relative to it, sorted.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut directories = vec![PathBuf::new()];
    while let Some(relative) = directories.pop() {
        let listed = dir.join(&relative);
        for entry in
            std::fs::read_dir(&listed).with_context(|| format!("reading {}", listed.display()))?
        {
            let entry = entry?;
            let path = relative.join(entry.file_name());
            if entry.file_type()?.is_dir() {
                directories.push(path);
            } else {
                found.push(path);
            }
        }
    }
    found.sort();
    Ok(found)
}

/// This runner's windows-mode `release_thread`, run on the fixture that main's runner released at
/// the same clock, leaves main's bytes: the exit status, standard output and standard error, the
/// ctx calls (the pending read, and no `ctx extract release`), the window's ledger file, the
/// thread state, and every path of the data directory with main's mode, including the ledger
/// directory, which main closed.
#[test]
fn windows_release_leaves_what_mains_runner_left() -> Result<()> {
    let fixture = repo().join("tests/fixtures/release-baseline");
    let root = scratch("release-baseline")?;
    let compared = release_and_compare(&fixture, &root);
    remove_scratch(&root)?;
    compared
}

fn release_and_compare(fixture: &Path, root: &Path) -> Result<()> {
    let run = Command::new("sh")
        .args(["-eu", "-c", RELEASE, "release"])
        .arg(fixture)
        .arg(release_runner()?)
        .arg(root)
        .output()
        .context("running the release")?;
    ensure!(
        run.status.success(),
        "release.sh: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let expected = fixture.join("captured");
    let observed = root.join("out");
    let read = |dir: &Path, name: &Path| {
        let path = dir.join(name);
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    };
    let status = Path::new("status");
    assert_eq!(
        read(&observed, status)?,
        read(&expected, status)?,
        "the release's exit status; its standard error:\n{}",
        read(&observed, Path::new("stderr"))?
    );
    let names = files_under(&expected)?;
    assert_eq!(files_under(&observed)?, names, "the files the release left");
    for name in names {
        assert_eq!(
            read(&observed, &name)?,
            read(&expected, &name)?,
            "{}",
            name.display()
        );
    }
    Ok(())
}
