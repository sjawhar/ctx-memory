//! The server's clone, the follow loop, recovery after a failed write, and `/healthz`.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use ctx_memory::config::{DataDir, StateDir};
use ctx_memory::pointer::Pointer;
use ctx_memory::store::Store;

use crate::fixtures::{good_record, install_hook, put_body, within};
use crate::support;
use crate::support::{commit, fetch_window, fixture_clone, git, remote_of, remove_fixture, Server};

#[test]
fn merged_pull_request_is_searchable_within_a_minute() -> Result<()> {
    let tree = fixture_clone("follow-merge")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "1"])?;

    // A person merges a record straight into main, as a pull request does.
    let root = tree.parent().context("the fixture has a root")?;
    let bare = remote_of(&tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let other = root.join("merged");
    git(root, &["clone", "--quiet", bare_text, "merged"])?;
    std::fs::create_dir_all(other.join("decisions"))?;
    std::fs::write(
        other.join("decisions/merged.md"),
        "---\ntype: decision\nstatus: open\ntitle: Merged by a person\n---\nThe board approved the helium budget.\n",
    )?;
    git(&other, &["add", "."])?;
    commit(&other, "a record merged on GitHub")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;

    let found = within(10, || {
        let reply = server.command(&["search", "helium"])?;
        Ok(reply
            .text("stdout")
            .map(str::to_owned)
            .ok()
            .filter(|stdout| stdout.contains("Merged by a person")))
    });
    drop(server);
    remove_fixture(&tree)?;
    found?;
    Ok(())
}

#[test]
fn a_new_window_becomes_resolvable() -> Result<()> {
    let tree = fixture_clone("follow-window")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &["--pull-interval", "1"])?;
    // The window the fetch wrote is in the index the server built before it bound its port.
    let first = server.command(&["resolve", "echo:C0EXAMPLE01/record"])?;
    assert_eq!(first.field("exit_code")?, &json!(0));

    // The fetch job writes a later window on the share, which the server has not indexed.
    let root = tree.parent().context("the fixture has a root")?;
    write_window(root, "20260102T000000Z-0001", "C0EXAMPLE02")?;

    let resolved = within(10, || {
        let reply = server.command(&["resolve", "echo:C0EXAMPLE02/record"])?;
        Ok(reply
            .text("stdout")
            .map(str::to_owned)
            .ok()
            .filter(|stdout| stdout.contains("echo C0EXAMPLE02")))
    });
    drop(server);
    remove_fixture(&tree)?;
    resolved?;
    Ok(())
}

/// Writes one completed window on the share, as the fetch job leaves it: a record of the echo
/// source in `stream`, under the pointer `echo:<stream>/record`.
fn write_window(root: &Path, id: &str, stream: &str) -> Result<()> {
    let window = root.join("data/windows").join(id);
    std::fs::create_dir_all(&window)?;
    std::fs::write(
        window.join("manifest.json"),
        format!(
            "{{\"version\":1,\"window\":\"{id}\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{{}},\"warnings\":[],\"exit_status\":\"ok\"}}\n"
        ),
    )?;
    std::fs::write(
        window.join("records.jsonl"),
        format!(
            "{{\"source\":\"echo\",\"record\":{{\"pointer\":\"echo:{stream}/record\",\"stream\":\"{stream}\",\"ts\":\"2026-01-01T23:00:00Z\",\"text\":\"echo {stream}\"}}}}\n"
        ),
    )?;
    std::fs::write(window.join("rendered.md"), "# window\n")?;
    Ok(())
}

/// A copy builds its index before it binds a port. The index is in the state directory, which
/// a container's image does not carry, so a copy that left the build to the first caller that
/// needed one — or to its first follow pass, a pull interval later — answered that caller
/// minutes later. The pull interval here is long enough that no pass runs during the test, so
/// only the build this copy makes before it binds can have indexed the window.
#[test]
fn the_index_is_built_before_the_listeners_are_bound() -> Result<()> {
    let tree = fixture_clone("index-before-listen")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    write_window(root, "20260102T000000Z-0001", "C0EXAMPLE02")?;

    let server = Server::start(&tree, &["--pull-interval", "600"])?;
    let resolved = server
        .command(&["resolve", "echo:C0EXAMPLE02/record"])
        .and_then(|reply| reply.text("stdout").map(str::to_owned));
    drop(server);
    remove_fixture(&tree)?;
    let resolved = resolved?;
    assert!(
        resolved.contains("echo C0EXAMPLE02"),
        "the window was not indexed before the listeners were bound: {resolved}"
    );
    Ok(())
}

/// A copy whose state directory holds no index at all builds one before it binds, which is
/// every container start: the image carries no index, so it is replayed from every window on
/// the share. The index is read here as a file, with `Store::open`, which builds nothing; a
/// command would replay the share itself and so could not tell a copy that had built its
/// index from one that had not.
#[test]
fn a_copy_with_no_index_builds_one_before_it_binds() -> Result<()> {
    let tree = fixture_clone("index-cold-start")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    // The state directory a container starts with: the fetch's index and everything beside it
    // are gone, and only the share's windows are left.
    let data = DataDir::new(root.join("data"));
    let state = StateDir::new(root.join("state/server-write"));
    for entry in std::fs::read_dir(state.root())? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("store.sqlite3")
        {
            std::fs::remove_file(entry.path())?;
        }
    }
    // Nothing is opened before the server starts: opening the index would create it, and the
    // copy would then read the share into an index rather than build one.
    let cold = !state.store().exists();

    let server = Server::start(&tree, &["--pull-interval", "600"])?;
    let built = {
        let store = Store::open(&state.store(), &data.sources(), &state.resolved())
            .context("opening the index the server built")?;
        store
            .get(&Pointer {
                scheme: "echo".to_owned(),
                locator: "C0EXAMPLE01/record".to_owned(),
            })?
            .is_some()
    };
    drop(server);
    remove_fixture(&tree)?;

    assert!(
        cold,
        "the test did not start from a state directory with no index"
    );
    assert!(
        built,
        "the copy bound its listeners with no index, so the first caller that needed one \
         would have replayed the share itself"
    );
    Ok(())
}

/// A copy that starts reads only the windows its index has not indexed yet. Each one used to
/// re-read every window on the share at its first pass, because the loop kept that watermark
/// in memory: the deployment's copy of 2026-11-01 held the tree for 157 s doing it, and every
/// read waited behind it. The store keeps the watermark, so the window read here is the new
/// one; the old one cannot be read at all, and reading it would be the failure.
#[test]
fn a_restarted_copy_reads_only_the_windows_its_index_has_not_seen() -> Result<()> {
    let tree = fixture_clone("index-watermark")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let mut server = Server::start(&tree, &["--pull-interval", "1"])?;
    let indexed = within(10, || {
        let reply = server.command(&["resolve", "echo:C0EXAMPLE01/record"])?;
        Ok(reply
            .text("stdout")
            .map(str::to_owned)
            .ok()
            .filter(|stdout| stdout.contains("echo C0EXAMPLE01")))
    });
    server.terminate()?;
    drop(server);
    indexed?;

    // The copy that replaces it finds the window it already indexed unreadable, and a new one
    // beside it. A pass that read the share from the start would fail on the first and never
    // reach the second.
    let fetched = std::fs::read_dir(root.join("data/windows"))?
        .filter_map(std::result::Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| name.starts_with("2026"))
        .context("the fetch wrote no window")?;
    std::fs::write(
        root.join("data/windows")
            .join(&fetched)
            .join("records.jsonl"),
        "this window cannot be read\n",
    )?;
    write_window(root, "20260103T000000Z-0000", "C0EXAMPLE03")?;

    let server = Server::start(&tree, &["--pull-interval", "1"])?;
    let resolved = within(10, || {
        let reply = server.command(&["resolve", "echo:C0EXAMPLE03/record"])?;
        Ok(reply
            .text("stdout")
            .map(str::to_owned)
            .ok()
            .filter(|stdout| stdout.contains("echo C0EXAMPLE03")))
    });
    drop(server);
    remove_fixture(&tree)?;
    resolved?;
    Ok(())
}

/// Leaves what a copy stopped mid-write leaves: a half-written tracked file and an untracked
/// one.
fn leave_a_half_written_write(tree: &Path) -> Result<()> {
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\n---\n# Half-written\n",
    )?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/stray.md"), "a file nobody committed\n")?;
    Ok(())
}

/// How one `ctx serve` start ended.
enum Started {
    /// It stopped by itself, with this exit code and standard error.
    Refused(Option<i32>, String),
    /// It bound its listener and was serving; the test stopped it.
    Serving,
}

/// Starts `ctx serve` on a tree and reports whether it refused or began serving.
fn start_serve(tree: &Path, environment: &[(&str, &str)]) -> Result<Started> {
    start_serve_found(tree, environment, true)
}

/// [`start_serve`], with `named` saying whether the tree is given as `--memory` or left for
/// the start to find in the directory it runs in, as a person's shell leaves it.
fn start_serve_found(tree: &Path, environment: &[(&str, &str)], named: bool) -> Result<Started> {
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let mut command = support::binary();
    if named {
        command.args(["--memory", tree_text]);
    }
    command
        .args(["serve", "--tailnet-listen", "127.0.0.1:0"])
        .current_dir(tree)
        .envs(support::tree_env(tree)?)
        .env_remove("CTX_MEMORY")
        .envs(environment.iter().copied());
    let mut child = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Piped,
        support::supervisor::Output::Piped,
    )?;
    let stdout = child.stdout.take().context("ctx serve has no stdout")?;
    let (lines, listened) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in std::io::BufRead::lines(std::io::BufReader::new(stdout)).map_while(Result::ok) {
            if line.starts_with("tailnet-listen ") {
                let _ = lines.send(());
            }
        }
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
    loop {
        if let Some(status) = child.try_wait()? {
            let mut stderr = String::new();
            if let Some(mut pipe) = child.stderr.take() {
                std::io::Read::read_to_string(&mut pipe, &mut stderr)?;
            }
            return Ok(Started::Refused(status.code(), stderr));
        }
        if listened.try_recv().is_ok() {
            return Ok(Started::Serving);
        }
        if std::time::Instant::now() > deadline {
            anyhow::bail!("ctx serve neither refused nor started within two minutes");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// A tree somebody keeps and works in is theirs. `ctx serve` used to reset and clean whatever
/// tree it was started in, and a person who ran it in their own checkout lost the work in it.
/// It now refuses to start, naming that work, and leaves every file as it was. The refusal is
/// one line, as every line the server writes to standard error is: it listed the work one
/// item to a line, and on Cloud Run each line is its own log entry (round-5 review of
/// d9cb9f7, N5-1).
#[test]
fn serve_refuses_a_dirty_tree_it_did_not_clone() -> Result<()> {
    let tree = fixture_clone("serve-dirty-theirs")?;
    leave_a_half_written_write(&tree)?;
    let started = start_serve(&tree, &[])?;
    let rules = std::fs::read_to_string(tree.join("rules.md"))?;
    let stray = tree.join("decisions/stray.md").exists();
    remove_fixture(&tree)?;

    assert!(
        stray,
        "the server removed an untracked file in a tree it did not clone"
    );
    assert!(
        rules.contains("# Half-written"),
        "the server reset a tracked file in a tree it did not clone: {rules}"
    );
    let Started::Refused(code, stderr) = started else {
        anyhow::bail!("ctx serve started on a tree holding uncommitted work");
    };
    assert_eq!(code, Some(2), "{stderr}");
    for named in ["rules.md", "decisions/stray.md"] {
        assert!(
            stderr.contains(named),
            "the refusal does not name {named}: {stderr}"
        );
    }
    assert_eq!(
        stderr.trim_end().lines().count(),
        1,
        "the error that stopped the server is not one line: {stderr}"
    );
    Ok(())
}

/// A clone the server made itself from `CTX_MEMORY_REMOTE` is nobody's work: whatever a copy
/// stopped mid-write left in it is thrown away, so the server starts from `main`.
#[test]
fn serve_resets_a_dirty_clone_it_made() -> Result<()> {
    let seed = fixture_clone("serve-dirty-ours")?;
    let bare = remote_of(&seed)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = seed.parent().context("the fixture has a root")?;
    let clone = root.join("served");
    std::fs::create_dir_all(&clone)?;
    let remote = [("CTX_MEMORY_REMOTE", bare_text)];
    drop(Server::start_with_env(&clone, &[], &remote)?);
    leave_a_half_written_write(&clone)?;

    let server = Server::start_with_env(&clone, &[], &remote)?;
    let reply = server.get(server.tailnet_address()?, "/healthz", &[])?;
    drop(server);
    let status = git(&clone, &["status", "--porcelain"])?;
    let rules = std::fs::read_to_string(clone.join("rules.md"))?;
    let stray = clone.join("decisions/stray.md").exists();
    remove_fixture(&seed)?;

    assert_eq!(reply.status, 200, "unexpected body: {}", reply.body);
    assert_eq!(status, "", "the server left its own clone dirty");
    assert!(
        rules.contains("# Rules"),
        "rules.md was not restored: {rules}"
    );
    assert!(!stray, "the untracked file survived the reset");
    Ok(())
}

/// Dates a file an hour back, so that a start reads it as a lock no live git holds.
fn age_an_hour(path: &Path) -> Result<()> {
    let aged = std::process::Command::new("touch")
        .args(["-d", "1 hour ago"])
        .arg(path)
        .status()?;
    anyhow::ensure!(
        aged.success(),
        "dating {} an hour back failed",
        path.display()
    );
    Ok(())
}

/// A copy killed during a git command leaves that git's lock file in its clone, and every git
/// call that takes the same lock then fails, the start's own reset among them. A lock old
/// enough that no live git can be waiting on it is removed at start, and the clone goes back
/// the way the remote has it.
#[test]
fn serve_removes_a_stale_lock_from_a_clone_it_made() -> Result<()> {
    let seed = fixture_clone("serve-stale-lock")?;
    let bare = remote_of(&seed)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = seed.parent().context("the fixture has a root")?;
    let clone = root.join("served");
    std::fs::create_dir_all(&clone)?;
    let remote = [("CTX_MEMORY_REMOTE", bare_text)];
    drop(Server::start_with_env(&clone, &[], &remote)?);
    leave_a_half_written_write(&clone)?;
    let lock = clone.join(".git/index.lock");
    std::fs::write(&lock, "")?;
    age_an_hour(&lock)?;

    let started = Server::start_with_env(&clone, &[], &remote);
    let reply = match &started {
        Ok(server) => Some(server.get(server.tailnet_address()?, "/healthz", &[])?),
        Err(_) => None,
    };
    drop(started);
    let locked = lock.exists();
    let status = git(&clone, &["status", "--porcelain"]);
    remove_fixture(&seed)?;

    let reply = reply.context("ctx serve did not start on its own clone holding a stale lock")?;
    assert_eq!(reply.status, 200, "unexpected body: {}", reply.body);
    assert!(!locked, "the stale lock survived the start");
    assert_eq!(status?, "", "the server left its own clone dirty");
    Ok(())
}

/// Control: in a tree somebody keeps, a lock file may be their own running git's, so the start
/// never removes it. A tree holding their work is still refused, and the lock stays.
#[test]
fn serve_leaves_a_lock_in_a_tree_it_did_not_clone() -> Result<()> {
    let tree = fixture_clone("serve-lock-theirs")?;
    leave_a_half_written_write(&tree)?;
    let lock = tree.join(".git/index.lock");
    std::fs::write(&lock, "")?;
    let started = start_serve(&tree, &[])?;
    let locked = lock.exists();
    remove_fixture(&tree)?;

    assert!(
        locked,
        "the server removed a lock in a tree it did not clone"
    );
    let Started::Refused(code, stderr) = started else {
        anyhow::bail!("ctx serve started on a tree holding uncommitted work");
    };
    assert_eq!(code, Some(2), "{stderr}");
    assert!(stderr.contains("rules.md"), "{stderr}");
    Ok(())
}

/// Runs one local `ctx` command over `tree`, with `CTX_MEMORY_REMOTE` set as a container's
/// environment has it, and returns what it printed.
fn local_command(tree: &Path, bare: &Path, arguments: &[&str]) -> Result<std::process::Output> {
    local_command_with(tree, bare, arguments, &[])
}

/// [`local_command`], with `environment` beside the rest.
fn local_command_with(
    tree: &Path,
    bare: &Path,
    arguments: &[&str],
    environment: &[(&str, &str)],
) -> Result<std::process::Output> {
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    Ok(support::binary()
        .args(["--memory", tree_text])
        .args(arguments)
        .envs(support::tree_env(tree)?)
        .env("CTX_MEMORY_REMOTE", bare_text)
        .envs(environment.iter().copied())
        .output()?)
}

/// The fetch is the one git call `ctx` bounds by a time limit, so it asks git for no
/// automatic maintenance: a repack inside it would count against that limit, and a clone
/// large enough would fail every fetch after the download had already succeeded. Every other
/// git call lets the maintenance run, in the foreground and under no limit, which the commit
/// below shows. `GIT_TRACE` names a file git writes each command line to.
#[test]
fn the_fetch_asks_git_for_no_automatic_maintenance() -> Result<()> {
    let tree = fixture_clone("fetch-no-maintenance")?;
    let bare = remote_of(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let trace = root.join("git-trace");
    let trace_text = trace.to_str().context("trace path is not valid UTF-8")?;
    let ran = local_command_with(&tree, &bare, &["fetch"], &[("GIT_TRACE", trace_text)])?;
    let traced = std::fs::read_to_string(&trace).unwrap_or_default();
    remove_fixture(&tree)?;

    // The fetch's own outcome does not matter here: this fixture configures no source, so
    // `ctx fetch` ends unhappy after the git fetch this test reads. What matters is the git
    // call it made, which the trace holds either way.
    let _ = &ran.status;
    let fetches: Vec<&str> = traced
        .lines()
        .filter(|line| line.contains(" fetch ") || line.ends_with(" fetch"))
        .collect();
    assert!(
        !fetches.is_empty(),
        "the trace shows no fetch, so this test checks nothing: {traced}"
    );
    for line in &fetches {
        assert!(
            line.contains("--no-auto-maintenance"),
            "a fetch asks git for its automatic maintenance: {line}"
        );
    }
    // The control: another git call `ctx` makes asks for no such thing, so the flag is the
    // fetch's own and not something every call carries.
    assert!(
        traced
            .lines()
            .any(|line| !line.contains("--no-auto-maintenance")),
        "every git call carried the flag: {traced}"
    );
    Ok(())
}

/// Only `ctx serve` and `ctx fetch` own the clone they start in. Any other local command may
/// run beside them — `docker exec <server> ctx search` does — so a lock in the clone may be a
/// running git's, and such a command leaves it alone: it used to remove it, and the git that
/// held it then failed.
#[test]
fn a_local_command_leaves_the_lock_of_a_running_git() -> Result<()> {
    let seed = fixture_clone("local-keeps-lock")?;
    let bare = remote_of(&seed)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = seed.parent().context("the fixture has a root")?;
    let clone = root.join("served");
    std::fs::create_dir_all(&clone)?;
    // A clone ctx made, as a container's is.
    drop(Server::start_with_env(
        &clone,
        &[],
        &[("CTX_MEMORY_REMOTE", bare_text)],
    )?);
    // A git of its own holds a ref lock while its hook waits.
    install_hook(
        &clone.join(".git"),
        "reference-transaction",
        "#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\nsleep 6\n",
    )?;
    let held = std::process::Command::new("git")
        .arg("-C")
        .arg(&clone)
        .args(["update-ref", "refs/heads/probe", "HEAD"])
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    let lock = clone.join(".git/refs/heads/probe.lock");
    let appeared = within(60, || Ok(lock.exists().then_some(())));
    let local = appeared.and_then(|()| local_command(&clone, &bare, &["rules"]));
    let still_locked = lock.exists();
    let holder = held.wait_with_output()?;
    remove_fixture(&seed)?;

    let local = local?;
    let said = String::from_utf8_lossy(&local.stderr);
    assert!(
        !said.contains("a lock file a stopped git left"),
        "a local command removed a running git's lock: {said}"
    );
    assert!(
        still_locked,
        "the lock was gone while its git still held it"
    );
    let holder_said = String::from_utf8_lossy(&holder.stderr);
    assert!(
        holder.status.success(),
        "the git holding the lock failed: {holder_said}"
    );
    Ok(())
}

/// A local command over a clone `ctx` made leaves it exactly as it is. It used to reset and
/// clean it, which under a write the live server had in flight threw that write's files away.
/// Here a write waits in its commit while a local `ctx rules` runs on the same clone: the
/// write still lands.
#[test]
fn a_local_command_leaves_a_write_in_flight_alone() -> Result<()> {
    let tree = fixture_clone("local-keeps-write")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    // The clone is ctx's own, as a container's is.
    std::fs::write(
        tree.join(".git/ctx-memory-clone"),
        bare.to_string_lossy().as_bytes(),
    )?;
    let committing = root.join("committing");
    install_hook(
        &tree.join(".git"),
        "pre-commit",
        &format!("#!/bin/sh\ntouch '{}'\nsleep 10\n", committing.display()),
    )?;
    let server = Server::start(&tree, &["--pull-interval", "3600"])?;
    let (written, local) = std::thread::scope(|scope| -> Result<_> {
        let writing = scope.spawn(|| {
            server.post_as(
                "ada@example.com",
                "/v1/records/put",
                &put_body("decisions/later.md", &good_record(), "session-local"),
            )
        });
        let reached = within(120, || Ok(committing.exists().then_some(())));
        let local = reached.and_then(|()| local_command(&tree, &bare, &["rules"]));
        let written = writing
            .join()
            .map_err(|_| anyhow::anyhow!("the writing thread panicked"))?;
        Ok((written, local))
    })?;
    drop(server);
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let status = git(&tree, &["status", "--porcelain"])?;
    remove_fixture(&tree)?;

    let local = local?;
    assert!(
        local.status.success(),
        "the local command failed: {}",
        String::from_utf8_lossy(&local.stderr)
    );
    let written = written?;
    assert_eq!(written.status, 200, "unexpected body: {}", written.body);
    assert!(
        listing.lines().any(|name| name == "decisions/later.md"),
        "the write did not land: {listing}"
    );
    assert_eq!(status, "", "the write left the clone dirty");
    Ok(())
}

/// A start removes only the lock files no live git can be waiting on. A git holds a lock for
/// well under a second, and a killed copy's git outlives it, so a lock made moments ago may be
/// one of those; one ten minutes old is not.
#[test]
fn serve_removes_an_old_lock_and_keeps_a_fresh_one() -> Result<()> {
    let seed = fixture_clone("serve-lock-age")?;
    let bare = remote_of(&seed)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = seed.parent().context("the fixture has a root")?;
    let clone = root.join("served");
    std::fs::create_dir_all(&clone)?;
    let remote = [("CTX_MEMORY_REMOTE", bare_text)];
    drop(Server::start_with_env(&clone, &[], &remote)?);
    let fresh = clone.join(".git/refs/heads/fresh.lock");
    let old = clone.join(".git/refs/heads/old.lock");
    std::fs::write(&fresh, "")?;
    std::fs::write(&old, "")?;
    age_an_hour(&old)?;

    let server = Server::start_with_env(&clone, &[], &remote)?;
    let reply = server.get(server.tailnet_address()?, "/healthz", &[])?;
    drop(server);
    let (kept, removed) = (fresh.exists(), !old.exists());
    std::fs::remove_file(&fresh)?;
    remove_fixture(&seed)?;

    assert!(removed, "the ten-minute-old lock was kept");
    assert!(kept, "a lock made moments ago was removed");
    // The fresh lock is a reason to call the clone wedged, so the probe says so.
    assert_eq!(reply.status, 503, "unexpected body: {}", reply.body);
    Ok(())
}

/// A clone `ctx` made holding work only it has: a commit the remote does not hold, and an
/// untracked file. A start that touches the clone resets both away, so a command that is
/// refused must leave them.
fn work_only_the_clone_has(clone: &Path) -> Result<(String, PathBuf)> {
    std::fs::create_dir_all(clone.join("decisions"))?;
    std::fs::write(clone.join("decisions/unpushed.md"), good_record())?;
    git(clone, &["add", "decisions/unpushed.md"])?;
    let head = commit(clone, "a commit the remote does not have")?;
    let canary = clone.join("canary.md");
    std::fs::write(&canary, "an untracked file a reset would clean\n")?;
    Ok((head, canary))
}

/// In a tree somebody keeps, a `ctx fetch` resets nothing: only a clone `ctx` made from
/// `CTX_MEMORY_REMOTE` is put back the way the remote has it. So the fetch takes no clone
/// there, and a `ctx serve` started while one runs still starts, which is how one tree is
/// shared on a dev box. Control: the fetch is still running when the server binds.
#[test]
fn a_serve_starts_while_a_fetch_runs_in_a_tree_nobody_cloned() -> Result<()> {
    let tree = fixture_clone("fetch-beside-serve")?;
    let root = tree.parent().context("the fixture has a root")?;
    // The echo source waits, so the fetch is still running when the server starts.
    std::fs::write(
        tree.join("ctx.toml"),
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"slow\"\nkind = \"echo\"\nscheme = \"echo\"\nstreams = [\"C0EXAMPLE01\"]\nsleep_seconds = 20\n",
    )?;
    // A tree somebody keeps takes no serve while it holds work of its own, so the source this
    // test configures is committed and pushed, as its owner would.
    git(&tree, &["add", "ctx.toml"])?;
    commit(&tree, "a source that waits")?;
    git(&tree, &["push", "--quiet", "origin", "HEAD:main"])?;
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let path = format!(
        "{}:{}",
        fixtures.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    let started = root.join("echo-started");
    let started_text = started.to_str().context("marker path is not valid UTF-8")?;
    let mut fetching = support::binary()
        .args([
            "--memory",
            tree_text,
            "fetch",
            "--window-end",
            "2026-01-01T00:00:00Z",
        ])
        .envs(support::tree_env(&tree)?)
        .env("PATH", &path)
        .env("ECHO_REQUEST_OUT", started_text)
        .env_remove("CTX_MEMORY_REMOTE")
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    // The source writes the request it was given, which says the fetch reached it and waits.
    let waited = within(120, || Ok(started.exists().then_some(())));
    let serving = waited.and_then(|()| start_serve(&tree, &[("PATH", path.as_str())]));
    let running = fetching.try_wait()?.is_none();
    let fetched = fetching.wait_with_output()?;
    remove_fixture(&tree)?;

    anyhow::ensure!(
        matches!(serving?, Started::Serving),
        "ctx serve did not start while a fetch ran in a tree nobody cloned"
    );
    assert!(
        running,
        "the fetch had ended before the server started, so this test checks nothing"
    );
    assert!(
        fetched.status.success(),
        "the fetch failed: {}",
        String::from_utf8_lossy(&fetched.stderr)
    );
    Ok(())
}

/// One command owns a clone at a time, and neither a second `ctx serve` nor a `ctx fetch`
/// touches one a copy already serves: the start used to reset the clone and only then refuse,
/// which moved HEAD off a commit only the clone held and cleaned an untracked file away. The
/// second serve refuses, naming the holder; the fetch says it leaves the clone as it stands
/// and goes on. Control: `ctx rules`, which owns no clone, runs.
#[test]
fn a_second_owner_of_a_live_clone_is_refused_before_it_touches_anything() -> Result<()> {
    let tree = fixture_clone("serve-second-copy")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    // The clone is ctx's own, as a container's is, and CTX_MEMORY_REMOTE is set for every
    // command below, as the container's environment has it.
    std::fs::write(
        tree.join(".git/ctx-memory-clone"),
        bare.to_string_lossy().as_bytes(),
    )?;
    let remote = [("CTX_MEMORY_REMOTE", bare_text)];
    let server = Server::start_with_env(&tree, &["--pull-interval", "3600"], &remote)?;
    let (head, canary) = work_only_the_clone_has(&tree)?;

    let second = start_serve(&tree, &remote)?;
    let fetched = local_command(&tree, &bare, &["fetch"])?;
    let read = local_command(&tree, &bare, &["rules"])?;
    let after_head = git(&tree, &["rev-parse", "HEAD"])?;
    let kept = canary.exists();
    // The commit only the clone holds is itself a reason to call the clone wedged, which is
    // how the live copy reads it while the work is still there.
    let wedged = server.get(server.tailnet_address()?, "/healthz", &[])?;
    drop(server);
    // Once the copy that serves it is gone, a start is fine.
    let after = Server::start_with_env(&tree, &["--pull-interval", "3600"], &remote)?;
    let reply = after.get(after.tailnet_address()?, "/healthz", &[])?;
    drop(after);
    remove_fixture(&tree)?;

    let Started::Refused(code, stderr) = second else {
        anyhow::bail!("a second ctx serve started on a clone another copy serves");
    };
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("another ctx serve"),
        "the refusal does not name the holder: {stderr}"
    );
    let fetch_said = String::from_utf8_lossy(&fetched.stderr);
    assert!(
        fetch_said.contains("so this run leaves the clone as it stands"),
        "the fetch does not say it left the clone alone: {fetch_said}"
    );
    assert_eq!(after_head, head, "a command that owns no clone reset it");
    assert!(
        kept,
        "a command that owns no clone cleaned the untracked file away"
    );
    assert!(
        read.status.success(),
        "the control command failed: {}",
        String::from_utf8_lossy(&read.stderr)
    );
    assert_eq!(wedged.status, 503, "unexpected body: {}", wedged.body);
    assert!(
        wedged
            .body
            .to_string()
            .contains("a commit the remote does not have"),
        "{}",
        wedged.body
    );
    // The start that owns the clone put it back, so the copy after it is healthy.
    assert_eq!(reply.status, 200, "unexpected body: {}", reply.body);
    Ok(())
}

/// A `ctx serve` started without `--memory` finds its tree in the directory it runs in, so
/// nothing had a root to take the clone with before the tree was loaded. It takes the clone
/// once it has one, still before it resets anything, so a second such start is refused and
/// the work only the clone holds stays.
#[test]
fn a_second_serve_that_finds_its_tree_is_refused_before_it_touches_anything() -> Result<()> {
    let tree = fixture_clone("serve-found-tree")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    std::fs::write(
        tree.join(".git/ctx-memory-clone"),
        bare.to_string_lossy().as_bytes(),
    )?;
    let remote = [("CTX_MEMORY_REMOTE", bare_text)];
    let server = Server::start_with_env(&tree, &["--pull-interval", "3600"], &remote)?;
    let (head, canary) = work_only_the_clone_has(&tree)?;

    let second = start_serve_found(&tree, &remote, false)?;
    let after_head = git(&tree, &["rev-parse", "HEAD"])?;
    let kept = canary.exists();
    drop(server);
    remove_fixture(&tree)?;

    let Started::Refused(code, stderr) = second else {
        anyhow::bail!("a second ctx serve started on a clone another copy serves");
    };
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("another ctx serve"),
        "the refusal does not name the holder: {stderr}"
    );
    assert_eq!(after_head, head, "the refused start reset the clone");
    assert!(kept, "the refused start cleaned the untracked file away");
    Ok(())
}

/// A failed write puts the tree back where the write found it, which throws away whatever
/// else changed there since. In a tree somebody works in, that would be their work, so the
/// server writes into such a tree only while it holds no work but the write's own.
#[test]
fn a_write_is_refused_while_their_tree_holds_uncommitted_work() -> Result<()> {
    let tree = fixture_clone("write-dirty-theirs")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    std::fs::write(tree.join("notes.md"), "a draft somebody is writing\n")?;
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body(
            "decisions/while-they-work.md",
            &good_record(),
            "session-dirty",
        ),
    )?;
    drop(server);
    let draft = std::fs::read_to_string(tree.join("notes.md")).ok();
    let listing = git(
        &remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 409, "unexpected body: {}", reply.body);
    assert!(
        reply.text("error")?.contains("notes.md"),
        "unexpected body: {}",
        reply.body
    );
    assert_eq!(draft.as_deref(), Some("a draft somebody is writing\n"));
    assert!(
        !listing.contains("while-they-work"),
        "the write reached the remote: {listing}"
    );
    Ok(())
}

/// Commits a record in somebody's own tree and does not push it.
fn commit_without_pushing(tree: &Path) -> Result<()> {
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(
        tree.join("decisions/unpushed.md"),
        "---\ntype: decision\nstatus: open\n---\nA draft somebody committed and has not pushed.\n",
    )?;
    git(tree, &["add", "decisions/unpushed.md"])?;
    commit(tree, "local work not pushed yet")?;
    Ok(())
}

/// A commit somebody made in their own tree and has not pushed is theirs, like their
/// uncommitted work: the server must not publish it with the next write it makes there.
///
/// `ctx serve` refused to start in such a tree while it held uncommitted changes, but started
/// in one whose only difference from the remote was a local commit, and the first remote write
/// then pushed that commit to `main` — under its own author, without the check every write
/// through the server gets. Observed on the real surface: a put through `ctx serve` in a
/// person's tree published that person's unpushed commit, which held a record with no quote and
/// no tier.
#[test]
fn a_write_never_publishes_their_unpushed_commit() -> Result<()> {
    let tree = fixture_clone("write-unpushed-theirs")?;
    fetch_window(&tree)?;
    commit_without_pushing(&tree)?;

    let started = start_serve(&tree, &[])?;
    let reply = match &started {
        Started::Refused(_, _) => None,
        Started::Serving => {
            let server = Server::start(&tree, &[])?;
            let reply = server.post_as(
                "ada@example.com",
                "/v1/records/put",
                &put_body(
                    "decisions/next-write.md",
                    &good_record(),
                    "session-unpushed",
                ),
            )?;
            drop(server);
            Some(reply)
        }
    };
    let listing = git(
        &remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    let local = git(&tree, &["ls-tree", "-r", "--name-only", "HEAD"])?;
    remove_fixture(&tree)?;

    assert!(
        !listing.contains("decisions/unpushed.md"),
        "the server published a commit somebody had not pushed (write answered {:?}): {listing}",
        reply.map(|reply| (reply.status, reply.body))
    );
    assert!(
        local.contains("decisions/unpushed.md"),
        "the server removed a commit from a tree it did not clone: {local}"
    );
    let Started::Refused(code, stderr) = started else {
        anyhow::bail!("ctx serve started on a tree holding a commit the remote does not have");
    };
    assert_eq!(code, Some(2), "{stderr}");
    assert!(
        stderr.contains("local work not pushed yet"),
        "the refusal does not name the commit: {stderr}"
    );
    Ok(())
}

/// The same commit made while the server runs is refused at the next write, which names it
/// and publishes nothing.
#[test]
fn a_write_is_refused_while_their_tree_holds_an_unpushed_commit() -> Result<()> {
    let tree = fixture_clone("write-unpushed-later")?;
    fetch_window(&tree)?;
    let server = Server::start(&tree, &[])?;
    commit_without_pushing(&tree)?;
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &put_body("decisions/next-write.md", &good_record(), "session-later"),
    )?;
    drop(server);
    let listing = git(
        &remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    let local = git(&tree, &["log", "-1", "--format=%s"])?;
    remove_fixture(&tree)?;

    assert_eq!(reply.status, 409, "unexpected body: {}", reply.body);
    assert!(
        reply.text("error")?.contains("local work not pushed yet"),
        "the refusal does not name the commit: {}",
        reply.body
    );
    assert!(
        !listing.contains("decisions/unpushed.md") && !listing.contains("next-write"),
        "the write published something: {listing}"
    );
    assert_eq!(local, "local work not pushed yet", "their commit was moved");
    Ok(())
}

#[test]
fn serve_clones_the_remote_when_the_path_is_empty() -> Result<()> {
    let seed = fixture_clone("follow-clone")?;
    let bare = remote_of(&seed)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let root = seed.parent().context("the fixture has a root")?;
    let empty = root.join("fresh");
    std::fs::create_dir_all(&empty)?;
    let head = git(&bare, &["rev-parse", "main"])?;

    let server = Server::start_with_env(&empty, &[], &[("CTX_MEMORY_REMOTE", bare_text)])?;
    let reply = server.get(server.tailnet_address()?, "/healthz", &[])?;
    let rules = server.command(&["rules"])?;
    drop(server);
    let cloned = empty.join("ctx.toml").is_file();
    remove_fixture(&seed)?;

    assert_eq!(reply.status, 200);
    assert_eq!(reply.text("head")?, head);
    assert!(cloned, "ctx serve did not clone the remote");
    assert!(
        rules.text("stdout")?.contains("# Rules"),
        "the cloned tree did not answer: {}",
        rules.body
    );
    Ok(())
}

/// A probe answers while a write holds the tree. `/healthz` used to wait for the tree lock,
/// so a push the remote held open held every health check with it, and a probe that gave up
/// would restart a copy that was only busy.
#[test]
fn healthz_answers_while_a_write_holds_the_tree() -> Result<()> {
    let tree = fixture_clone("health-busy")?;
    fetch_window(&tree)?;
    let bare = remote_of(&tree)?;
    let pushing = tree
        .parent()
        .context("the fixture has a root")?
        .join("pushing");
    install_hook(
        &bare,
        "pre-receive",
        &format!("#!/bin/sh\ntouch '{}'\nsleep 10\n", pushing.display()),
    )?;
    let server = Server::start(&tree, &[])?;
    let tailnet = server.tailnet_address()?;
    let (written, probed) = std::thread::scope(|scope| -> Result<_> {
        let writing = scope.spawn(|| {
            server.post_as(
                "ada@example.com",
                "/v1/records/put",
                &put_body("decisions/slow.md", &good_record(), "session-slow"),
            )
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !pushing.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let started = std::time::Instant::now();
        let probe = server.get(tailnet, "/healthz", &[]);
        let elapsed = started.elapsed();
        let written = writing
            .join()
            .map_err(|_| anyhow::anyhow!("the writing thread panicked"))?;
        Ok((written, probe.map(|probe| (probe, elapsed))))
    })?;
    drop(server);
    remove_fixture(&tree)?;

    let (probe, elapsed) = probed?;
    assert!(
        elapsed < std::time::Duration::from_secs(5),
        "the health check waited {elapsed:?} behind the write"
    );
    assert_eq!(probe.status, 200, "unexpected body: {}", probe.body);
    assert_eq!(probe.field("busy")?, &json!(true), "{}", probe.body);
    let written = written?;
    assert_eq!(written.status, 200, "unexpected body: {}", written.body);
    Ok(())
}

/// Releases the blocked upload-pack before the server is stopped on errors and unwinds.
struct Release(std::path::PathBuf);

impl Drop for Release {
    fn drop(&mut self) {
        if let Err(error) = std::fs::write(&self.0, "") {
            eprintln!("releasing upload-pack: {error}");
        }
    }
}

/// A probe that finds the tree busy answers from the last check the server made. The first
/// follow pass can take the tree before any probe arrives, which on a loaded machine it often
/// does, and the server had made no check then: the probe said `ok` with no head, about a
/// clone nothing had looked at. The server checks its clone before it takes any probe.
#[test]
fn a_probe_during_the_first_follow_pass_answers_from_a_check() -> Result<()> {
    let tree = fixture_clone("health-first-pass")?;
    let root = tree.parent().context("the fixture has a root")?;
    let pulling = root.join("pulling");
    let resume = root.join("resume");
    let wrapper = root.join("upload-pack");
    crate::support::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.1; done\nexec git-upload-pack \"$@\"\n",
            pulling.display(),
            resume.display()
        ),
    )?;
    let wrapper_text = wrapper
        .to_str()
        .context("wrapper path is not valid UTF-8")?;
    git(&tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    let head = git(&tree, &["rev-parse", "HEAD"])?;

    let server = Server::start(&tree, &["--pull-interval", "1"])?;
    let release = Release(resume.clone());
    let tailnet = server.tailnet_address()?;
    let probe = within(120, || Ok(pulling.exists().then_some(())))
        .and_then(|()| server.get(tailnet, "/healthz", &[]));
    std::fs::write(&resume, "")?;
    drop(release);
    drop(server);
    remove_fixture(&tree)?;

    let probe = probe?;
    assert_eq!(probe.status, 200, "unexpected body: {}", probe.body);
    assert_eq!(
        probe.field("busy")?,
        &json!(true),
        "the probe did not land during the follow pass, so this test checks nothing: {}",
        probe.body
    );
    assert_eq!(
        probe.body.get("head").and_then(Value::as_str),
        Some(head.as_str()),
        "the probe answered without a check of the clone: {}",
        probe.body
    );
    Ok(())
}
