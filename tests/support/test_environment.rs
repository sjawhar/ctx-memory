//! Run environment-mutating tests in a separate process from other tests.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::FileExt as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{bail, Context as _, Result};

const ISOLATED_TEST: &str = "CTX_TEST_ISOLATED_NAME";

pub fn isolate() -> Result<bool> {
    if isolated()? {
        return Ok(true);
    }
    let thread = std::thread::current();
    run_child(thread.name().context("test thread has no name")?, &[], &[])?;
    Ok(false)
}

/// Whether this process is the child [`run_child`] started for the test running on this
/// thread.
pub fn isolated() -> Result<bool> {
    let thread = std::thread::current();
    let name = thread.name().context("test thread has no name")?;
    Ok(std::env::var_os(ISOLATED_TEST).is_some_and(|value| value == name))
}

// Unlinked files retain child output without waiting for a descendant to close a pipe.
fn output_file() -> Result<File> {
    static NEXT_FILE: AtomicUsize = AtomicUsize::new(0);
    loop {
        let path = std::env::temp_dir().join(format!(
            "ctx-test-output-{}-{}",
            std::process::id(),
            NEXT_FILE.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(file) => {
                std::fs::remove_file(&path)?;
                return Ok(file);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", path.display()))
            }
        }
    }
}

fn captured(file: &File) -> Result<String> {
    let mut bytes = vec![0; usize::try_from(file.metadata()?.len())?];
    file.read_exact_at(&mut bytes, 0)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Runs the test `name` in a child process of this test binary, with `variables` set and the
/// variables `removed` names unset, and fails when the child fails or runs no test.
pub(crate) fn run_child(name: &str, variables: &[(&str, &str)], removed: &[&str]) -> Result<()> {
    run_child_with_stderr(name, variables, removed).map(|_| ())
}

/// Like [`run_child`], returning the child's standard error for log assertions.
pub(crate) fn run_child_with_stderr(
    name: &str,
    variables: &[(&str, &str)],
    removed: &[&str],
) -> Result<String> {
    let stdout = output_file()?;
    let stderr = output_file()?;
    let mut child = std::process::Command::new(std::env::current_exe()?);
    child
        .args(["--exact", "--include-ignored", "--nocapture", name])
        .env(ISOLATED_TEST, name)
        .envs(variables.iter().copied());
    for variable in removed {
        child.env_remove(variable);
    }
    let status = child
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .status()
        .with_context(|| format!("starting isolated test {name}"))?;
    let stdout = captured(&stdout)?;
    let stderr = captured(&stderr)?;
    if !status.success() {
        bail!("isolated test {name} failed: {status}\n{stdout}\n{stderr}");
    }
    if !stdout.lines().any(|line| line == "running 1 test") {
        bail!("isolated test {name} ran no tests:\n{stdout}\n{stderr}");
    }
    Ok(stderr)
}

#[cfg(test)]
mod tests {
    use anyhow::{anyhow, Context as _, Result};

    use super::run_child;

    #[test]
    fn isolation_runs_the_body_in_a_child_without_changing_the_parent_environment() -> Result<()> {
        let previous = std::env::var_os("CTX_TEST_ISOLATION_PROBE");
        let parent = if std::env::var_os(super::ISOLATED_TEST).is_some() {
            std::os::unix::process::parent_id()
        } else {
            std::process::id()
        };
        let ran = std::env::temp_dir().join(format!("ctx-test-isolation-ran-{parent}"));
        if super::isolate()? {
            assert!(std::env::var_os(super::ISOLATED_TEST).is_some());
            std::env::set_var("CTX_TEST_ISOLATION_PROBE", "child");
            std::fs::write(&ran, b"")?;
        } else {
            assert_eq!(std::env::var_os("CTX_TEST_ISOLATION_PROBE"), previous);
            std::fs::remove_file(&ran)
                .context("isolate() returned without running the body in a child")?;
        }
        Ok(())
    }

    #[test]
    fn a_child_failure_is_reported_to_the_parent() -> Result<()> {
        if std::env::var_os("CTX_TEST_ISOLATION_FAILURE").is_some() {
            return Err(anyhow!("deliberate child failure"));
        }
        let thread = std::thread::current();
        let name = thread.name().context("test thread has no name")?;
        let error = run_child(name, &[("CTX_TEST_ISOLATION_FAILURE", "1")], &[])
            .err()
            .context("a failing child was accepted")?;
        assert!(format!("{error:#}").contains("deliberate child failure"));
        Ok(())
    }

    #[test]
    fn a_missing_child_test_is_not_a_pass() -> Result<()> {
        let error = run_child("no::such::test", &[], &[])
            .err()
            .context("a child that ran no tests was accepted")?;
        assert!(format!("{error:#}").contains("no tests"));
        Ok(())
    }

    /// A variable the parent asks to remove is unset in the child, though the parent has it.
    #[test]
    fn a_variable_the_parent_removes_is_unset_in_the_child() -> Result<()> {
        if super::isolated()? {
            anyhow::ensure!(std::env::var_os("HOME").is_none(), "HOME reached the child");
            return Ok(());
        }
        anyhow::ensure!(
            std::env::var_os("HOME").is_some(),
            "HOME is unset here, so this test proves nothing"
        );
        let thread = std::thread::current();
        let name = thread.name().context("test thread has no name")?;
        run_child(name, &[], &["HOME"])
    }
}
