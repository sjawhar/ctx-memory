//! The supervisor must outlive a stopped test runner's process group.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result};

use crate::fixtures::within;
use crate::support;

struct Scratch(support::ScratchDir);

impl Scratch {
    fn new() -> Result<Self> {
        Ok(Self(support::scratch("supervisor-group")?))
    }
}

struct Runner(Child);

impl Drop for Runner {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
        }
        let _ = self.0.wait();
    }
}

/// Continues the test-owned supervisor before its owner drops it, even if an assertion unwinds.
struct ContinueOnDrop(i32);

impl Drop for ContinueOnDrop {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0, libc::SIGCONT) };
    }
}

/// Whether the named test process is stopped, rather than merely alive.
fn stopped(pid: i32) -> Result<bool> {
    let state = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
    Ok(state
        .lines()
        .any(|line| line.starts_with("State:") && line.contains("T (stopped)")))
}

struct Descendant {
    pid: u32,
    fd: OwnedFd,
}

impl Descendant {
    fn open(pid: u32) -> Result<Self> {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        anyhow::ensure!(
            raw >= 0,
            "opening pidfd for {pid}: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self {
            pid,
            fd: unsafe { OwnedFd::from_raw_fd(i32::try_from(raw)?) },
        })
    }

    fn running(&self) -> Result<bool> {
        let sent =
            unsafe { libc::syscall(libc::SYS_pidfd_send_signal, self.fd.as_raw_fd(), 0, 0, 0) };
        if sent != 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return Ok(false);
            }
            return Err(error).context("probing the test descendant");
        }
        match std::fs::read_to_string(format!("/proc/{}/status", self.pid)) {
            Ok(status) => Ok(!status
                .lines()
                .any(|line| line.starts_with("State:") && line.contains("Z (zombie)"))),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error).context("reading the test descendant state"),
        }
    }
}

impl Drop for Descendant {
    fn drop(&mut self) {
        // This pidfd identifies only the descendant created for this control.
        unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                libc::SIGKILL,
                0,
                0,
            )
        };
        let mut descriptor = libc::pollfd {
            fd: self.fd.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        if unsafe { libc::poll(&raw mut descriptor, 1, 5000) } <= 0 {
            eprintln!("test descendant {} did not exit after SIGKILL", self.pid);
        }
    }
}

fn read_pid(path: &Path) -> Result<u32> {
    within(30, || {
        Ok(std::fs::read_to_string(path)
            .ok()
            .and_then(|value| value.trim().parse().ok()))
    })
}

/// Launched as the server; its child starts in a different group, as git does.
#[test]
#[ignore = "entry point for the supervisor process-group regression"]
fn group_server_fixture() -> Result<()> {
    let Some(root) = std::env::var_os("CTX_GROUP_FIXTURE") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let child = Command::new("/bin/sh")
        .args(["-c", "exec sleep 300"])
        .process_group(0)
        .spawn()?;
    std::fs::write(root.join("descendant"), child.id().to_string())?;
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// A separate test runner, so the regression never signals its own process group.
#[test]
#[ignore = "entry point for the supervisor process-group regression"]
fn group_runner_fixture() -> Result<()> {
    let Some(root) = std::env::var_os("CTX_GROUP_FIXTURE") else {
        return Ok(());
    };
    let root = PathBuf::from(root);
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--ignored",
            "--exact",
            "group_cleanup::group_server_fixture",
            "--nocapture",
        ])
        .env("CTX_GROUP_FIXTURE", &root);
    let stdout = support::supervisor::Output::File(std::fs::File::create(root.join("stdout"))?);
    let stderr = support::supervisor::Output::File(std::fs::File::create(root.join("stderr"))?);
    let server = if std::env::var_os("CTX_GROUP_SEPARATE").is_some() {
        support::ServerChild::spawn(&mut command, stdout, stderr)?
    } else {
        support::ServerChild::spawn_without_group(&mut command, stdout, stderr)?
    };
    let supervisor = server
        .supervisor_id()
        .context("the supervisor has no PID")?;
    std::fs::write(root.join("supervisor"), supervisor.to_string())?;
    support::wait_for_path(&root.join("descendant"), "the process-group descendant")?;
    std::fs::write(root.join("ready"), "")?;
    // Hold the server guard until this runner is killed by the regression.
    loop {
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn exercise_runner_signal(root: &Path, separate: bool, signal: i32) -> Result<bool> {
    std::fs::create_dir(root)?;
    let mut command = Command::new(std::env::current_exe()?);
    command
        .args([
            "--ignored",
            "--exact",
            "group_cleanup::group_runner_fixture",
            "--nocapture",
        ])
        .env("CTX_GROUP_FIXTURE", root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
    if separate {
        command.env("CTX_GROUP_SEPARATE", "1");
    } else {
        command.env_remove("CTX_GROUP_SEPARATE");
    }
    let mut runner = Runner(
        command
            .spawn()
            .context("starting the controlled test runner")?,
    );
    support::wait_for_path(&root.join("ready"), "the controlled runner starting")?;
    let supervisor = read_pid(&root.join("supervisor"))?;
    let descendant = Descendant::open(read_pid(&root.join("descendant"))?)?;
    let runner_pid = i32::try_from(runner.0.id())?;
    let supervisor_pid = i32::try_from(supervisor)?;
    let descendant_pid = i32::try_from(descendant.pid)?;
    assert_eq!(unsafe { libc::getpgid(runner_pid) }, runner_pid);
    assert_eq!(
        unsafe { libc::getpgid(supervisor_pid) },
        if separate { supervisor_pid } else { runner_pid }
    );
    assert_eq!(unsafe { libc::getpgid(descendant_pid) }, descendant_pid);
    assert!(
        descendant.running()?,
        "the positive-control descendant was not running"
    );

    // The negative PGID is exactly the group created for this controlled runner.
    anyhow::ensure!(
        unsafe { libc::kill(-runner_pid, signal) } == 0,
        "signalling the controlled runner group: {}",
        std::io::Error::last_os_error()
    );
    let status = runner.0.wait()?;
    assert_eq!(status.signal(), Some(signal));
    if separate {
        within(30, || {
            let gone =
                !descendant.running()? && !Path::new(&format!("/proc/{}", descendant.pid)).exists();
            Ok(gone.then_some(()))
        })?;
        Ok(true)
    } else {
        std::thread::sleep(Duration::from_secs(1));
        Ok(!descendant.running()?)
    }
}

#[test]
fn supervisor_survives_a_runner_group_signal_and_cleans_its_descendant() -> Result<()> {
    let scratch = Scratch::new()?;
    assert!(exercise_runner_signal(
        &scratch.0.join("term"),
        true,
        libc::SIGTERM
    )?);
    assert!(exercise_runner_signal(
        &scratch.0.join("kill"),
        true,
        libc::SIGKILL
    )?);
    assert!(
        !exercise_runner_signal(&scratch.0.join("unseparated"), false, libc::SIGKILL)?,
        "the control did not expose a helper killed with the runner group"
    );
    Ok(())
}

#[test]
fn supervisor_handles_shutdown_signals_without_ignoring_them_in_the_server() -> Result<()> {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exec sleep 300"]);
    let mut server = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    // If a regressed signal handler lets the helper die, this test still owns the server PID.
    let _server_process = Descendant::open(server.id())?;
    let helper = i32::try_from(
        server
            .supervisor_id()
            .context("the supervisor has no PID")?,
    )?;
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        anyhow::ensure!(
            unsafe { libc::kill(helper, signal) } == 0,
            "signalling the owned supervisor: {}",
            std::io::Error::last_os_error()
        );
        assert!(
            server.try_wait()?.is_none(),
            "the supervisor or server stopped"
        );
    }
    server.terminate()?;
    assert_eq!(server.wait()?.signal(), Some(libc::SIGTERM));
    Ok(())
}

#[test]
fn supervisor_ignores_terminal_output_stop_with_a_stoppable_control() -> Result<()> {
    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exec sleep 300"]).process_group(0);
    // Establish the default disposition and unblock SIGTTOU in the control before exec.
    unsafe {
        command.pre_exec(|| {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&raw mut action.sa_mask);
            if libc::sigaction(libc::SIGTTOU, &raw const action, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut set: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGTTOU);
            if libc::sigprocmask(libc::SIG_UNBLOCK, &raw const set, std::ptr::null_mut()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let control = Runner(command.spawn()?);
    let pid = i32::try_from(control.0.id())?;
    anyhow::ensure!(
        unsafe { libc::kill(pid, libc::SIGTTOU) } == 0,
        "signalling the control"
    );
    within(10, || Ok(stopped(pid)?.then_some(())))?;
    anyhow::ensure!(
        unsafe { libc::kill(pid, libc::SIGCONT) } == 0,
        "resuming the control"
    );

    let mut command = Command::new("/bin/sh");
    command.args(["-c", "exec sleep 300"]);
    let server = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    let helper = server
        .supervisor_id()
        .context("the supervisor has no PID")?;
    let status = std::fs::read_to_string(format!("/proc/{helper}/status"))?;
    let ignored = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .context("the supervisor has no SigIgn field")?
        .trim();
    let ignored = u64::from_str_radix(ignored, 16)?;
    assert_ne!(
        ignored & (1_u64 << (libc::SIGTTOU - 1)),
        0,
        "SIGTTOU was not ignored"
    );
    let status = std::fs::read_to_string(format!("/proc/{}/status", server.id()))?;
    let ignored = status
        .lines()
        .find_map(|line| line.strip_prefix("SigIgn:"))
        .context("the server has no SigIgn field")?
        .trim();
    let ignored = u64::from_str_radix(ignored, 16)?;
    assert_ne!(
        ignored & (1_u64 << (libc::SIGTTOU - 1)),
        0,
        "the server did not inherit SIGTTOU ignore"
    );
    let helper = i32::try_from(helper)?;
    // If it stopped despite its disposition, continue it before its owner is dropped; waiting
    // for a reply from a stopped helper would itself hang the test.
    let _resume = ContinueOnDrop(helper);
    anyhow::ensure!(
        unsafe { libc::kill(helper, libc::SIGTTOU) } == 0,
        "signalling the owned supervisor"
    );
    assert!(!stopped(helper)?, "the supervisor stopped on SIGTTOU");
    Ok(())
}

/// A setup error drops its server rather than waiting for graceful shutdown. The pidfd guard
/// releases the control if that drop regresses to waiting on a server that ignores SIGTERM.
#[test]
fn dropping_a_server_that_ignores_term_force_stops_it() -> Result<()> {
    let scratch = Scratch::new()?;
    let marker = scratch.0.join("ignores-term");
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", "trap '' TERM; : > \"$1\"; exec sleep 300", "sh"])
        .arg(&marker);
    let server = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    let process = Descendant::open(server.id())?;
    within(30, || Ok(marker.exists().then_some(())))?;
    let (sent, received) = std::sync::mpsc::sync_channel(1);
    let dropper = std::thread::spawn(move || {
        drop(server);
        sent.send(())
    });
    let completion = received.recv_timeout(Duration::from_secs(120));
    // On the failing path this releases the blocked drop before joining its thread.
    drop(process);
    dropper
        .join()
        .map_err(|_| anyhow::anyhow!("the drop thread panicked"))??;
    anyhow::ensure!(
        completion.is_ok(),
        "server drop waited for graceful shutdown"
    );
    Ok(())
}
