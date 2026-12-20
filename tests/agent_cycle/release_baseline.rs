//! Windows mode's recovery release must leave what main's runner left. The baseline is main's own
//! output, captured once from its runner at commit 3976c6ad by
//! `tests/fixtures/release-baseline/capture.sh`, whose header says how to capture it again. That
//! script and this test run the release through the same fixture and stand-ins, the fixture's
//! `release.sh`. A second test runs that script again into a scratch directory, to show that the
//! baseline is still what main's runner leaves.

use std::io::Write as _;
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
    compare_outputs(&fixture.join("captured"), &root.join("out"))
}

/// Fails unless the directory `observed` holds the files the directory `expected` holds, each with
/// the same bytes; its message starts with the name of the first file that differs. It compares
/// `status` first, so that a release that failed shows its standard error, and it requires `tree`,
/// the listing of every path of the data directory with its mode, among the files.
fn compare_outputs(expected: &Path, observed: &Path) -> Result<()> {
    let read = |dir: &Path, name: &Path| {
        let path = dir.join(name);
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    };
    let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
    let status = Path::new("status");
    let (seen, wanted) = (read(observed, status)?, read(expected, status)?);
    ensure!(
        seen == wanted,
        "status: {} has {:?}, where {} has {:?}; its standard error:\n{}",
        observed.display(),
        text(&seen),
        expected.display(),
        text(&wanted),
        text(&read(observed, Path::new("stderr"))?)
    );
    let names = files_under(expected)?;
    ensure!(
        names.iter().any(|name| name == Path::new("tree")),
        "{} holds no tree, the listing of the data directory's paths and modes",
        expected.display()
    );
    let found = files_under(observed)?;
    ensure!(
        found == names,
        "the files: {} holds {found:?}, where {} holds {names:?}",
        observed.display(),
        expected.display()
    );
    for name in &names {
        let (seen, wanted) = (read(observed, name)?, read(expected, name)?);
        ensure!(
            seen == wanted,
            "{}: {} has {:?}, where {} has {:?}",
            name.display(),
            observed.display(),
            text(&seen),
            expected.display(),
            text(&wanted)
        );
    }
    Ok(())
}

/// `captured/` is still what main's runner leaves: capture.sh, run again into a scratch directory,
/// writes the files of `captured/` with the same bytes, `tree` among them. The test above shows
/// that this runner leaves `captured/`, and this one that `captured/` is still main's, so a change
/// to both fails here. capture.sh takes main's runner from git. In a clone without the commit it
/// names, such as a shallow one, this test says so and passes, unless `CI` is `true`: CI fetches
/// that commit, so there a clone without it fails. Its control changes one byte of each file of a
/// copy of `captured/` in turn, and the comparison must fail on that file.
#[test]
fn captured_is_what_mains_runner_leaves() -> Result<()> {
    let fixture = repo().join("tests/fixtures/release-baseline");
    let commit = capture_commit(&fixture)?;
    let probe = Command::new("git")
        .arg("-C")
        .arg(repo())
        .args(["cat-file", "-e"])
        .arg(format!("{commit}^{{commit}}"))
        .output()
        .context("running git cat-file")?;
    if !probe.status.success() {
        let absent = format!(
            "commit {commit}, whose runner capture.sh runs, is not in this clone ({}; git cat-file \
             -e: {})",
            probe.status,
            String::from_utf8_lossy(&probe.stderr).trim()
        );
        ensure!(
            std::env::var_os("CI").is_none_or(|ci| ci != "true"),
            "CI is true and {absent}, so captured/ is not checked against main's runner"
        );
        // The process's own standard error, which the test harness does not capture, so that a
        // run that skips says so in its log.
        writeln!(
            std::io::stderr(),
            "captured_is_what_mains_runner_leaves skipped: {absent}"
        )?;
        return Ok(());
    }
    let root = scratch("release-baseline-recapture")?;
    let recaptured = recapture_and_compare(&fixture, &root);
    remove_scratch(&root)?;
    recaptured
}

/// The commit whose runner capture.sh runs: the value of its `MAIN_COMMIT=` line.
fn capture_commit(fixture: &Path) -> Result<String> {
    let path = fixture.join("capture.sh");
    let script =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    script
        .lines()
        .find_map(|line| line.strip_prefix("MAIN_COMMIT="))
        .filter(|commit| !commit.is_empty() && commit.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .map(str::to_owned)
        .with_context(|| {
            format!(
                "{} has no MAIN_COMMIT= line naming a commit",
                path.display()
            )
        })
}

/// Runs capture.sh into `root/captured`, with its own scratch under `root`, and compares what it
/// wrote with the fixture's `captured/`. The control then copies `captured/` to `root/changed`,
/// changes one byte of each file there in turn, and requires the comparison to fail on that file.
fn recapture_and_compare(fixture: &Path, root: &Path) -> Result<()> {
    let recaptured = root.join("captured");
    let run = Command::new("sh")
        .arg(fixture.join("capture.sh"))
        .arg(&recaptured)
        .env("TMPDIR", root)
        .output()
        .context("running capture.sh")?;
    ensure!(
        run.status.success(),
        "capture.sh: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    let captured = fixture.join("captured");
    compare_outputs(&captured, &recaptured)?;
    let changed = root.join("changed");
    let names = files_under(&captured)?;
    for name in &names {
        let path = changed.join(name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::copy(captured.join(name), &path)
            .with_context(|| format!("copying {}", name.display()))?;
    }
    for name in &names {
        let path = changed.join(name);
        let original =
            std::fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut bytes = original.clone();
        let last = bytes
            .last_mut()
            .with_context(|| format!("{} is empty", path.display()))?;
        *last ^= 1;
        std::fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        let compared = compare_outputs(&changed, &recaptured);
        std::fs::write(&path, &original).with_context(|| format!("writing {}", path.display()))?;
        let error = compared.err().with_context(|| {
            format!("a changed byte in {} passed the comparison", name.display())
        })?;
        ensure!(
            error
                .to_string()
                .starts_with(&format!("{}:", name.display())),
            "a changed byte in {} failed the comparison on another file: {error:#}",
            name.display()
        );
        eprintln!("control, {}: {error:#}", name.display());
    }
    Ok(())
}
