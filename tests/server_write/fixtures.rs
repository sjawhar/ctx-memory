//! Helpers that more than one child of the server write suite uses.

use std::path::Path;

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::support;
use crate::support::{commit, git, remote_of};

#[test]
fn fixture_guard_removes_scratch_on_error_and_unwind() -> Result<()> {
    let normal = {
        let root = support::scratch("fixture-normal")?;
        let path = root.to_path_buf();
        std::fs::write(root.join("file"), "owned")?;
        assert!(path.exists());
        path
    };
    assert!(!normal.exists(), "scratch remained at {}", normal.display());
    for unwind in [false, true] {
        let root = support::scratch("fixture-guard")?;
        let path = root.to_path_buf();
        let result = std::panic::catch_unwind(|| -> Result<()> {
            let _tree = support::FixtureTree::new(root);
            if unwind {
                std::panic::resume_unwind(Box::new("fixture failure"));
            }
            anyhow::bail!("fixture failure");
        });
        assert!(if unwind {
            result.is_err()
        } else {
            matches!(result, Ok(Err(_)))
        });
        assert!(!path.exists(), "fixture remained at {}", path.display());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn forced_server_stop_kills_a_live_grandchild() -> Result<()> {
    let root = support::scratch("server-child-guard")?;
    let pid_file = root.join("pid");
    let mut command = std::process::Command::new("sh");
    command
        .args([
            "-c",
            "trap '' TERM; sh -c 'sleep 300 & echo $! > \"$1\"; wait' sh \"$1\" & wait",
            "sh",
        ])
        .arg(&pid_file);
    let mut child = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    let pid: u32 = within(10, || {
        Ok(std::fs::read_to_string(&pid_file)
            .ok()
            .and_then(|text| text.trim().parse().ok()))
    })?;
    let status = || std::fs::read_to_string(format!("/proc/{pid}/status")).ok();
    assert!(status().is_some(), "the control grandchild was not running");
    child.stop_after(std::time::Duration::ZERO);
    within(10, || {
        let live = status().is_some_and(|text| {
            text.lines()
                .find(|line| line.starts_with("State:"))
                .is_some_and(|line| !line.contains("Z (zombie)"))
        });
        Ok((!live).then_some(()))
    })?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn supervised_server_stops_on_error_and_unwind() -> Result<()> {
    let root = support::scratch("server-error-and-unwind")?;
    for unwind in [false, true] {
        let pid_file = root.join(if unwind { "panic-pid" } else { "error-pid" });
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args(["-c", "sleep 300 & echo $! > \"$1\"; wait", "sh"])
            .arg(&pid_file);
        let server = support::ServerChild::spawn(
            &mut command,
            support::supervisor::Output::Inherit,
            support::supervisor::Output::Inherit,
        )?;
        let server_pid = server.id();
        let descendant: u32 = within(10, || {
            Ok(std::fs::read_to_string(&pid_file)
                .ok()
                .and_then(|text| text.trim().parse().ok()))
        })?;
        assert!(Path::new(&format!("/proc/{descendant}")).exists());
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
            let _server = server;
            if unwind {
                std::panic::resume_unwind(Box::new("expected unwind"));
            }
            anyhow::bail!("expected early return");
        }));
        assert!(if unwind {
            outcome.is_err()
        } else {
            matches!(outcome, Ok(Err(_)))
        });
        for pid in [server_pid, descendant] {
            assert!(
                !Path::new(&format!("/proc/{pid}")).exists(),
                "process {pid} was not reaped"
            );
        }
    }
    Ok(())
}

/// A real process which leaves one zombie and one environment-cleared child behind.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "entry point for the supervisor orphan regression"]
fn supervisor_fixture_process() -> Result<()> {
    let Some(root) = std::env::var_os("CTX_SUPERVISOR_FIXTURE_DIR") else {
        return Ok(());
    };
    let root = std::path::PathBuf::from(root);
    let live = std::process::Command::new("/bin/sh")
        .args(["-c", "exec sleep 300"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .spawn()?;
    // The fork child only calls _exit, which is safe after forking the test harness.
    let zombie = unsafe { libc::fork() };
    if zombie == 0 {
        unsafe { libc::_exit(0) };
    }
    anyhow::ensure!(
        zombie > 0,
        "forking the zombie: {}",
        std::io::Error::last_os_error()
    );
    within(10, || {
        let status = std::fs::read_to_string(format!("/proc/{zombie}/status"))?;
        Ok(status
            .lines()
            .any(|line| line.starts_with("State:") && line.contains("Z (zombie)"))
            .then_some(()))
    })?;
    std::fs::write(root.join("pids"), format!("{zombie} {}\n", live.id()))?;
    within(30, || Ok(root.join("exit").exists().then_some(())))?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn assert_adopted_children(server_pid: u32, zombie: u32, live: u32) -> Result<()> {
    let mut adopted_by = Vec::new();
    for pid in [zombie, live] {
        let status = std::fs::read_to_string(format!("/proc/{pid}/status"))?;
        if pid == zombie {
            assert!(status
                .lines()
                .any(|line| line.starts_with("State:") && line.contains("Z (zombie)")));
        }
        let parent: u32 = status
            .lines()
            .find_map(|line| line.strip_prefix("PPid:"))
            .context("missing adopted parent")?
            .trim()
            .parse()?;
        assert_ne!(parent, server_pid);
        assert_ne!(
            parent,
            std::process::id(),
            "the test process adopted a server child"
        );
        adopted_by.push(parent);
    }
    assert_eq!(
        adopted_by.first(),
        adopted_by.get(1),
        "children reached different supervisors"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_reaps_already_zombie_and_live_reparented_children() -> Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let root = support::scratch("server-reparented")?;
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command
        .args([
            "--ignored",
            "--exact",
            "fixtures::supervisor_fixture_process",
            "--nocapture",
        ])
        .env("CTX_SUPERVISOR_FIXTURE_DIR", &root)
        .env("CTX_TEST_SERVER_OWNER", "positive-control");
    let mut server = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Piped,
        support::supervisor::Output::Piped,
    )?;
    let server_pid = server.id();
    within(10, || {
        let parent_env = std::fs::read(format!("/proc/{server_pid}/environ"))?;
        Ok(parent_env
            .split(|byte| *byte == 0)
            .any(|entry| entry == b"CTX_TEST_SERVER_OWNER=positive-control")
            .then_some(()))
    })?;
    let (zombie, live) = within(10, || {
        let Some(text) = std::fs::read_to_string(root.join("pids")).ok() else {
            return Ok(None);
        };
        let mut pids = text
            .split_whitespace()
            .filter_map(|value| value.parse::<u32>().ok());
        Ok(pids.next().zip(pids.next()))
    })?;
    let mut pinned = Vec::new();
    for pid in [zombie, live] {
        let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        anyhow::ensure!(
            raw >= 0,
            "opening pidfd for {pid}: {}",
            std::io::Error::last_os_error()
        );
        pinned.push(unsafe { OwnedFd::from_raw_fd(i32::try_from(raw)?) });
    }
    let before = std::fs::read_to_string(format!("/proc/{zombie}/status"))?;
    assert!(before
        .lines()
        .any(|line| line.starts_with("State:") && line.contains("Z (zombie)")));
    let live_env = std::fs::read(format!("/proc/{live}/environ"))?;
    assert!(!live_env
        .split(|byte| *byte == 0)
        .any(|entry| entry.starts_with(b"CTX_TEST_SERVER_OWNER=")));

    let mut other = std::process::Command::new("/bin/sh");
    other.args(["-c", "exec sleep 300"]);
    let mut other = support::ServerChild::spawn(
        &mut other,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    assert!(other.try_wait()?.is_none());
    std::fs::write(root.join("exit"), "")?;
    let ended = within(30, || {
        Ok(server.probe()?.filter(std::process::ExitStatus::success))
    })?;
    assert!(ended.success());
    assert_adopted_children(server_pid, zombie, live)?;
    drop(server);
    for (fd, pid) in pinned.iter().zip([zombie, live]) {
        let alive = unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), 0, 0, 0) };
        assert_eq!(alive, -1, "the exact child was not reaped");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH)
        );
        assert!(
            !std::path::Path::new(&format!("/proc/{pid}")).exists(),
            "child {pid} was not reaped"
        );
    }
    assert!(
        other.try_wait()?.is_none(),
        "cleanup stopped another server"
    );
    drop(other);
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn supervisor_preserves_server_streams_and_exit_status() -> Result<()> {
    use std::io::Read as _;
    use std::os::unix::process::ExitStatusExt as _;

    let root = support::scratch("supervisor-streams")?;
    let log = root.join("stderr");
    let mut command = std::process::Command::new("/bin/sh");
    command.args(["-c", "printf stdout; printf stderr >&2; exit 23"]);
    let mut child = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Piped,
        support::supervisor::Output::File(std::fs::File::create(&log)?),
    )?;
    let status = child.wait()?;
    let mut stdout = String::new();
    child
        .stdout
        .take()
        .context("missing server stdout")?
        .read_to_string(&mut stdout)?;
    assert_eq!(status.code(), Some(23));
    assert_eq!(stdout, "stdout");
    assert_eq!(std::fs::read_to_string(log)?, "stderr");

    let mut sleeper = std::process::Command::new("/bin/sh");
    sleeper.args(["-c", "exec sleep 300"]);
    let mut sleeper = support::ServerChild::spawn(
        &mut sleeper,
        support::supervisor::Output::Inherit,
        support::supervisor::Output::Inherit,
    )?;
    sleeper.terminate()?;
    assert_eq!(sleeper.wait()?.signal(), Some(libc::SIGTERM));
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn forced_stop_does_not_run_the_graceful_shutdown_handler() -> Result<()> {
    use std::os::unix::process::ExitStatusExt as _;

    let root = support::scratch("server-force-versus-term")?;
    for force in [false, true] {
        let label = if force { "force" } else { "graceful" };
        let ready = root.join(format!("{label}-ready"));
        let terminated = root.join(format!("{label}-term"));
        let mut command = std::process::Command::new("/bin/sh");
        command
            .args([
                "-c",
                "trap 'printf term > \"$1\"; exit 0' TERM; printf ready > \"$2\"; while :; do sleep 0.1; done",
                "sh",
            ])
            .arg(&terminated)
            .arg(&ready);
        let mut server = support::ServerChild::spawn(
            &mut command,
            support::supervisor::Output::Inherit,
            support::supervisor::Output::Inherit,
        )?;
        support::wait_for_path(&ready, "the shutdown handler starting")?;
        if force {
            server.force_stop()?;
            assert_eq!(server.wait()?.signal(), Some(libc::SIGKILL));
            assert!(!terminated.exists(), "force-stop ran the shutdown handler");
        } else {
            server.terminate()?;
            assert!(server.wait()?.success());
            assert_eq!(std::fs::read_to_string(&terminated)?, "term");
        }
    }
    Ok(())
}

pub(super) fn good_record() -> String {
    support::cited_record()
}

pub(super) fn put_body(path: &str, content: &str, session: &str) -> Value {
    json!({ "path": path, "content": content, "session": session })
}

/// Waits for something the server does on its own, or gives up after a few seconds.
pub(super) fn within<T>(seconds: u64, mut attempt: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    loop {
        if let Some(value) = attempt()? {
            return Ok(value);
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!("the server did not get there within {seconds}s");
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
}

/// Installs one executable hook script in the bare remote.
pub(super) fn install_hook(bare: &Path, name: &str, script: &str) -> Result<()> {
    let hooks = bare.join("hooks");
    std::fs::create_dir_all(&hooks)?;
    support::write_executable(&hooks.join(name), script)
}

/// Makes the bare remote refuse every push, the way a remote that is down or that refuses
/// this server's credential does. `main` does not move, so this is not the race the rebase
/// path handles.
pub(super) fn refuse_every_push(bare: &Path) -> Result<()> {
    install_hook(
        bare,
        "pre-receive",
        "#!/bin/sh\necho 'the remote refused this push' >&2\nexit 1\n",
    )
}

/// The bare remote's `proc-receive` hook, which takes over every push to `main` and answers it
/// as `outcomes` in the remote's git directory says, one line per push, in order:
///
/// - `fail`: `main` stays where it is, and the push is refused for a failure of the remote's
///   own, as a hosting service's backend refused pushes during an outage. git prints
///   `remote: fatal error in commit_refs` and ` ! [remote rejected] HEAD -> main (failure)`.
/// - `land-and-fail`: `main` moves to the pushed commit, and the push is refused all the same.
/// - a push past the last line lands.
///
/// Each push the hook answers appends the commit it was asked to put on `main` to `pushes`
/// there. The hook speaks git's proc-receive protocol (githooks(5)): a version line and a
/// flush, then one `ng <ref> <reason>` or `ok <ref>` packet per command and a flush, each
/// packet four hex digits of length and the text. Objects are already out of quarantine when
/// it runs.
const PROC_RECEIVE: &str = r#"#!/bin/sh
read_pkt() {
  len=$(dd bs=1 count=4 2>/dev/null)
  [ "$len" != 0000 ] || return 1
  pkt=$(dd bs=1 count=$((0x$len - 4)) 2>/dev/null)
}
write_pkt() { printf '%04x%s' $((${#1} + 4)) "$1"; }
while read_pkt; do :; done
write_pkt version=1
printf 0000
commands=
while read_pkt; do commands="$commands$pkt
"; done
unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES
printf '%s' "$commands" | while read -r old new ref; do
  outcome=$(head -n 1 "$GIT_DIR/outcomes")
  tail -n +2 "$GIT_DIR/outcomes" > "$GIT_DIR/outcomes.next"
  mv "$GIT_DIR/outcomes.next" "$GIT_DIR/outcomes"
  echo "$new" >> "$GIT_DIR/pushes"
  case "$outcome" in
    fail)
      echo 'fatal error in commit_refs' >&2
      write_pkt "ng $ref failure" ;;
    land-and-fail)
      git update-ref "$ref" "$new" "$old"
      echo 'fatal error in commit_refs' >&2
      write_pkt "ng $ref failure" ;;
    *)
      if git update-ref "$ref" "$new" "$old"; then write_pkt "ok $ref"
      else write_pkt "ng $ref failed to update ref"; fi ;;
  esac
done
printf 0000
"#;

/// Makes the bare remote answer its next pushes to `main` as `outcomes` says, one per push,
/// as [`PROC_RECEIVE`] describes; every push after them lands.
pub(super) fn fail_pushes_on_the_remotes_side(bare: &Path, outcomes: &[&str]) -> Result<()> {
    git(
        bare,
        &["config", "receive.procReceiveRefs", "refs/heads/main"],
    )?;
    let mut listed = outcomes.join("\n");
    listed.push('\n');
    std::fs::write(bare.join("outcomes"), listed)?;
    install_hook(bare, "proc-receive", PROC_RECEIVE)
}

/// The commits the remote [`fail_pushes_on_the_remotes_side`] set up was asked to put on
/// `main`, one per push, in order.
pub(super) fn pushed_commits(bare: &Path) -> Result<Vec<String>> {
    match std::fs::read_to_string(bare.join("pushes")) {
        Ok(pushes) => Ok(pushes.lines().map(str::to_owned).collect()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// Makes every commit the server makes in `tree` take `seconds` longer, as a slow disk or a
/// large tree would: a `post-commit` hook that sleeps.
pub(super) fn slow_commits(tree: &Path, seconds: u32) -> Result<()> {
    install_hook(
        &tree.join(".git"),
        "post-commit",
        &format!("#!/bin/sh\nsleep {seconds}\n"),
    )
}

/// Stages a person's merge that lands on `main` right after the server commits a write and
/// before it pushes, so git itself refuses the push, `! [rejected] HEAD -> main (fetch
/// first)`, without asking the remote to move anything. Returns the merge's commit.
pub(super) fn merge_before_the_servers_push(
    tree: &Path,
    path: &str,
    content: &str,
) -> Result<String> {
    let bare = remote_of(tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = tree.parent().context("the fixture has a root")?;
    let other = root.join("other");
    git(root, &["clone", "--quiet", bare_text, "other"])?;
    let file = other.join(path);
    std::fs::create_dir_all(file.parent().context("a record has a directory")?)?;
    std::fs::write(file, content)?;
    git(&other, &["add", "."])?;
    commit(&other, "a pull request someone merged")?;
    let merged = git(&other, &["rev-parse", "HEAD"])?;
    // The hook runs once: the rebase that follows commits again.
    install_hook(
        &tree.join(".git"),
        "post-commit",
        &format!(
            "#!/bin/sh\n\
             if [ -e '{raced}' ]; then exit 0; fi\n\
             touch '{raced}'\n\
             unset GIT_DIR GIT_INDEX_FILE GIT_WORK_TREE GIT_PREFIX\n\
             git -C '{other}' push --quiet origin HEAD:main\n",
            raced = root.join("raced").display(),
            other = other.display(),
        ),
    )?;
    Ok(merged)
}

/// A record that fails the sweep, under a title nothing else in the fixture carries, so a
/// search tells whether the server serves it.
pub(super) fn broken_zeppelin_record() -> String {
    good_record().replace("Keep the echo cadence", "Zeppelin budget")
        + "\nIt replaces [[a-record-that-does-not-exist]].\n"
}

/// Stages a person's merge that lands on `main` the moment the server first pushes: the
/// remote refuses that push, and the server has to rebase onto the merge and push again.
pub(super) fn merge_during_the_push(tree: &Path, path: &str, content: &str) -> Result<()> {
    let bare = remote_of(tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = tree.parent().context("the fixture has a root")?;
    let other = root.join("other");
    git(root, &["clone", "--quiet", bare_text, "other"])?;
    let file = other.join(path);
    std::fs::create_dir_all(file.parent().context("a record has a directory")?)?;
    std::fs::write(file, content)?;
    git(&other, &["add", "."])?;
    commit(&other, "a pull request someone merged")?;
    git(
        &other,
        &["push", "--quiet", "origin", "HEAD:refs/heads/incoming"],
    )?;
    install_hook(
        &bare,
        "pre-receive",
        "#!/bin/sh\n\
         if [ -f \"$GIT_DIR/raced\" ]; then exit 0; fi\n\
         touch \"$GIT_DIR/raced\"\n\
         unset GIT_QUARANTINE_PATH GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES\n\
         git update-ref refs/heads/main refs/heads/incoming\n\
         echo 'main moved on' >&2\n\
         exit 1\n",
    )
}
