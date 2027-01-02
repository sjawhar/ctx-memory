//! `scripts/test-pg` with a stand-in `docker` that records each call: the container it starts
//! is stopped when a later step fails or the script is interrupted, and the script hashes its
//! Dockerfile with `shasum` where `sha256sum` is missing.

mod support;

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, ensure, Context as _, Result};

use support::{scratch, write_executable, ScratchDir};

/// A `docker` that writes each call's arguments to `$FAKE_DOCKER_LOG` and answers as a running
/// test Postgres would, but for the step an environment variable makes fail.
const FAKE_DOCKER: &str = r#"#!/bin/sh
printf '%s\n' "$*" >> "$FAKE_DOCKER_LOG"
case "$1" in
port) echo 127.0.0.1:54321 ;;
exec) [ -z "${FAKE_DOCKER_NEVER_READY:-}" ] ;;
cp)
	[ -z "${FAKE_DOCKER_CP_FAILS:-}" ] || exit 1
	printf 'a certificate\n' > "$3"
	;;
esac
"#;

/// A scratch directory with a `bin` holding the stand-in `docker`, and a `tmp` the script
/// makes its directory in.
struct Rig {
    root: ScratchDir,
}

impl Rig {
    fn new(label: &str) -> Result<Self> {
        let root = scratch(label)?;
        std::fs::create_dir(root.join("bin"))?;
        std::fs::create_dir(root.join("tmp"))?;
        write_executable(&root.join("bin/docker"), FAKE_DOCKER)?;
        Ok(Self { root })
    }

    fn log(&self) -> PathBuf {
        self.root.join("docker.log")
    }

    fn calls(&self) -> Result<String> {
        std::fs::read_to_string(self.log()).context("reading the stand-in docker's log")
    }

    /// The directories the script left in its temporary directory.
    fn left(&self) -> Result<Vec<String>> {
        std::fs::read_dir(self.root.join("tmp"))?
            .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
            .collect()
    }

    /// The script, with `path` as its `PATH` and `environment` beside the rig's own settings.
    fn command(&self, path: &str, environment: &[(&str, &str)]) -> Command {
        let mut command = Command::new(concat!(env!("CARGO_MANIFEST_DIR"), "/scripts/test-pg"));
        command
            .env("PATH", path)
            .env("TMPDIR", self.root.join("tmp"))
            .env("FAKE_DOCKER_LOG", self.log())
            .envs(environment.iter().copied())
            .stdin(Stdio::null());
        command
    }

    /// The rig's `bin`, then the caller's own `PATH`.
    fn path(&self) -> Result<String> {
        Ok(format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").context("PATH is unset")?
        ))
    }
}

/// Waits for `child` to end, or fails after `limit`.
fn wait(mut child: Child, limit: Duration) -> Result<Output> {
    let start = Instant::now();
    while child.try_wait()?.is_none() {
        if start.elapsed() > limit {
            child.kill()?;
            bail!("scripts/test-pg did not end within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn test_pg_stops_its_container_when_a_later_step_fails() -> Result<()> {
    let rig = Rig::new("test-pg-cp-fails")?;
    let output = rig
        .command(&rig.path()?, &[("FAKE_DOCKER_CP_FAILS", "1")])
        .output()?;
    ensure!(
        !output.status.success(),
        "the script passed though its copy failed"
    );
    let calls = rig.calls()?;
    ensure!(
        calls
            .lines()
            .any(|call| call.starts_with("stop ctx-test-pg-")),
        "the container was left running:\n{calls}"
    );
    ensure!(
        rig.left()?.is_empty(),
        "the script left {:?} behind",
        rig.left()?
    );
    Ok(())
}

#[test]
fn test_pg_stops_its_container_when_interrupted() -> Result<()> {
    let rig = Rig::new("test-pg-interrupted")?;
    let child = rig
        .command(&rig.path()?, &[("FAKE_DOCKER_NEVER_READY", "1")])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let pid = libc::pid_t::try_from(child.id())?;
    let start = Instant::now();
    while !rig.calls().unwrap_or_default().contains("exec ") {
        ensure!(
            start.elapsed() < Duration::from_secs(60),
            "the script never asked whether Postgres answers"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // SAFETY: kill sends a signal to the script this test started, and touches no memory.
    ensure!(
        unsafe { libc::kill(pid, libc::SIGTERM) } == 0,
        "the script could not be signalled"
    );
    let output = wait(child, Duration::from_secs(30))?;
    ensure!(!output.status.success(), "the interrupted script passed");
    let calls = rig.calls()?;
    ensure!(
        calls
            .lines()
            .any(|call| call.starts_with("stop ctx-test-pg-")),
        "the container was left running:\n{calls}"
    );
    Ok(())
}

/// A directory holding links to the programs the script runs, but not `sha256sum`, and a
/// stand-in `shasum` that prints a known hash.
fn path_without_sha256sum(rig: &Rig) -> Result<String> {
    let bin = rig.root.join("bin");
    for program in ["dirname", "od", "tr", "mktemp", "rm", "sleep"] {
        let found = Command::new("sh")
            .args(["-c", &format!("command -v {program}")])
            .output()?;
        ensure!(found.status.success(), "{program} is not installed");
        let path = String::from_utf8(found.stdout)?;
        std::os::unix::fs::symlink(Path::new(path.trim()), bin.join(program))?;
    }
    write_executable(
        &bin.join("shasum"),
        "#!/bin/sh\n[ \"$1 $2\" = '-a 256' ] && echo 'abcdef0123456789abcdef  -'\n",
    )?;
    Ok(bin.display().to_string())
}

#[test]
fn test_pg_hashes_with_shasum_where_sha256sum_is_missing() -> Result<()> {
    let rig = Rig::new("test-pg-shasum")?;
    let output = rig.command(&path_without_sha256sum(&rig)?, &[]).output()?;
    ensure!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let calls = rig.calls()?;
    ensure!(
        calls
            .lines()
            .any(|call| call.starts_with("build --quiet --tag ctx-test-pg:abcdef012345 ")),
        "the image was not tagged with the shasum hash:\n{calls}"
    );
    let printed = String::from_utf8(output.stdout)?;
    let lines: Vec<&str> = printed.lines().collect();
    let [url, ca] = lines.as_slice() else {
        bail!("the script printed {lines:?}");
    };
    ensure!(
        url.starts_with("CTX_TEST_DATABASE_URL=postgres://postgres:")
            && url.ends_with("@127.0.0.1:54321/postgres"),
        "{url}"
    );
    let ca = ca
        .strip_prefix("CTX_TEST_DATABASE_CA_FILE=")
        .context("no certificate authority line")?;
    ensure!(std::fs::read_to_string(ca)? == "a certificate\n");
    Ok(())
}
