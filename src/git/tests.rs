use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context as _, Result};

use super::{clone_into, Author, Credential, Push, Repo};

#[test]
fn a_git_error_hides_the_token_and_its_basic_header() {
    let credential = Credential::github("ghs_example");
    // A git HTTP trace can quote the reversible Basic header instead of the raw token.
    let trace = format!("{}\nremote: ghs_example", credential.header);
    let error = credential.redact(&trace);
    assert_eq!(error, "Authorization: Basic [redacted]\nremote: [redacted]");
}

fn scratch(label: &str) -> Result<PathBuf> {
    let root = std::env::temp_dir().join(format!("ctx-git-{label}-{}", std::process::id()));
    if root.exists() {
        std::fs::remove_dir_all(&root)?;
    }
    std::fs::create_dir_all(&root)?;
    Ok(root)
}

fn git(directory: &Path, arguments: &[&str]) -> Result<()> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args([
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(arguments)
        .output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(())
}

/// Runs git in a directory and returns its trimmed standard output.
fn output(directory: &Path, arguments: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Runs git in a directory with `input` on its standard input, and returns its trimmed standard
/// output.
fn stdin_output(directory: &Path, arguments: &[&str], input: &str) -> Result<String> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(arguments)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(
        &mut child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("git has no standard input"))?,
        input.as_bytes(),
    )?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr)
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Writes an executable script, from a child process.
///
/// Tests run on many threads, and a child another thread forks holds a copy of every file this
/// process has open until it execs. A script this process wrote itself could be held open for
/// writing by such a child when git runs it, which then fails with "Text file busy". Only the
/// short-lived `sh` below holds the file open, and it starts nothing else.
fn executable(path: &Path, script: &str) -> Result<()> {
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(
        &mut writer
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("the writer has no standard input"))?,
        script.as_bytes(),
    )?;
    let status = writer.wait()?;
    if !status.success() {
        bail!("writing {} failed: {status}", path.display());
    }
    Ok(())
}

/// A bare remote whose `main` holds one commit, and a clone of it in `tree` that tracks
/// `origin/main`.
fn published(label: &str) -> Result<(PathBuf, PathBuf)> {
    let root = scratch(label)?;
    git(
        &root,
        &[
            "init",
            "--quiet",
            "--bare",
            "--initial-branch=main",
            "remote.git",
        ],
    )?;
    let remote = root.join("remote.git");
    let remote = remote.to_str().context("remote path is not UTF-8")?;
    git(&root, &["clone", "--quiet", remote, "tree"])?;
    let tree = root.join("tree");
    std::fs::write(tree.join("rules.md"), "# Rules\n")?;
    git(&tree, &["add", "rules.md"])?;
    git(&tree, &["commit", "--quiet", "--message", "rules"])?;
    git(&tree, &["branch", "--quiet", "--move", "main"])?;
    git(
        &tree,
        &["push", "--quiet", "--set-upstream", "origin", "main"],
    )?;
    Ok((root, tree))
}

/// Commits one new file in `tree`, which the remote does not have yet.
fn commit_one(tree: &Path, name: &str) -> Result<()> {
    std::fs::write(tree.join(name), "a record\n")?;
    git(tree, &["add", name])?;
    git(tree, &["commit", "--quiet", "--message", name])
}

/// Points the clone's push or fetch at a script that stands in for the remote's side.
fn stand_in(root: &Path, tree: &Path, key: &str, script: &str) -> Result<()> {
    let path = root.join(key);
    executable(&path, script)?;
    let path = path.to_str().context("script path is not UTF-8")?;
    git(tree, &["config", key, path])
}

/// A record path is a name, never a pattern: `decisions/*.md` names one file, and a
/// commit of it must not take every other file the pattern would match.
#[test]
fn a_path_is_never_read_as_a_pattern() -> Result<()> {
    let (root, tree) = published("literal-path")?;
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(tree.join("decisions/other.md"), "not part of this write\n")?;
    let repo = Repo::open(&tree)?;
    let author = Author {
        name: "Ada".to_owned(),
        email: "ada@example.com".to_owned(),
    };
    let committed = repo.commit(
        &["decisions/*.md".to_owned()],
        "put decisions/*.md",
        &author,
    );
    let tracked = output(&tree, &["ls-files"])?;
    std::fs::remove_dir_all(&root)?;

    assert!(
        !tracked.contains("decisions/other.md"),
        "the pattern took a file it matched: {tracked}"
    );
    assert!(committed.is_err(), "a commit of a pattern succeeded");
    Ok(())
}

/// A push can land and still end badly: the remote moved its branch, and then its own
/// process failed or the connection broke. The remote is asked before the push is called
/// failed, so a caller is never told a published write was not published.
#[test]
fn a_push_the_remote_took_is_pushed_however_it_ended() -> Result<()> {
    let (root, tree) = published("push-landed-badly")?;
    stand_in(
        &root,
        &tree,
        "remote.origin.receivepack",
        "#!/bin/sh\ngit-receive-pack \"$@\"\nexit 1\n",
    )?;
    commit_one(&tree, "record.md")?;
    let repo = Repo::open(&tree)?;
    let pushed = repo.push();
    let head = repo.head()?;
    let remote_head = output(&root.join("remote.git"), &["rev-parse", "main"])?;
    std::fs::remove_dir_all(&root)?;

    assert_eq!(
        head, remote_head,
        "the push did not land, so this test checks nothing"
    );
    assert!(matches!(pushed, Ok(Push::Pushed)), "{pushed:?}");
    Ok(())
}

/// A push that failed, followed by a look at the remote that failed too, says nothing
/// about where the commit is: the answer is "unknown", never "failed".
#[test]
fn a_failed_push_whose_remote_cannot_be_read_is_unknown() -> Result<()> {
    let (root, tree) = published("push-failed-unread")?;
    stand_in(
        &root,
        &tree,
        "remote.origin.receivepack",
        "#!/bin/sh\nexit 1\n",
    )?;
    stand_in(
        &root,
        &tree,
        "remote.origin.uploadpack",
        "#!/bin/sh\nexit 1\n",
    )?;
    commit_one(&tree, "record.md")?;
    let pushed = Repo::open(&tree)?.push();
    std::fs::remove_dir_all(&root)?;

    assert!(matches!(pushed, Ok(Push::Unknown(_))), "{pushed:?}");
    Ok(())
}

/// A push stopped at its time limit may have landed. When the look at the remote fails
/// for any reason — not only its own time limit — nobody can say, so the answer is
/// "unknown".
#[test]
fn a_stopped_push_whose_remote_cannot_be_read_is_unknown() -> Result<()> {
    let (root, tree) = published("push-stopped-unread")?;
    executable(
        &root.join("remote.git/hooks/pre-receive"),
        "#!/bin/sh\nsleep 30\n",
    )?;
    stand_in(
        &root,
        &tree,
        "remote.origin.uploadpack",
        "#!/bin/sh\nexit 1\n",
    )?;
    commit_one(&tree, "record.md")?;
    let mut repo = Repo::open(&tree)?;
    repo.network_timeout = Some(Duration::from_secs(2));
    let pushed = repo.push();
    std::fs::remove_dir_all(&root)?;

    assert!(matches!(pushed, Ok(Push::Unknown(_))), "{pushed:?}");
    Ok(())
}

/// Outside a write, a clone `ctx` made holds nothing of its own: a commit the remote does
/// not have is one whose caller was told the write failed, and a stray file would be
/// served. Both go. A clone somebody keeps is theirs, and keeps both.
#[test]
fn only_a_clone_ctx_made_has_its_strays_thrown_away() -> Result<()> {
    let (root, theirs) = published("strays")?;
    let remote = root.join("remote.git");
    let remote = remote.to_str().context("remote path is not UTF-8")?;
    let ours = root.join("ours");
    clone_into(remote, &ours, None, Duration::from_secs(120))?;
    for tree in [&ours, &theirs] {
        commit_one(tree, "stranded.md")?;
        std::fs::write(tree.join("stray.md"), "left behind\n")?;
    }
    let ours_discarded = Repo::open(&ours)?.discard_strays()?;
    let theirs_discarded = Repo::open(&theirs)?.discard_strays()?;
    let ours_head = output(&ours, &["rev-parse", "HEAD"])?;
    let ours_status = output(&ours, &["status", "--porcelain"])?;
    let theirs_head = output(&theirs, &["log", "-1", "--format=%s"])?;
    let theirs_stray = theirs.join("stray.md").exists();
    let remote_head = output(&root.join("remote.git"), &["rev-parse", "main"])?;
    std::fs::remove_dir_all(&root)?;

    assert!(ours_discarded, "the clone ctx made kept its strays");
    assert_eq!(ours_head, remote_head, "the stranded commit survived");
    assert_eq!(ours_status, "", "a stray file survived");
    assert!(!theirs_discarded, "somebody's own clone was reset");
    assert_eq!(
        theirs_head, "stranded.md",
        "somebody's own commit was thrown away"
    );
    assert!(theirs_stray, "somebody's own file was thrown away");
    Ok(())
}

/// A remote that accepts the connection and never answers held a clone, and with it a
/// container's start, for as long as the connection stayed open.
#[test]
fn a_clone_from_a_remote_that_never_answers_is_stopped() -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    std::thread::spawn(move || {
        let mut held = Vec::new();
        for stream in listener.incoming() {
            held.push(stream);
        }
    });
    let root = scratch("clone-silent")?;
    let started = Instant::now();
    let cloned = clone_into(
        &format!("http://{address}/graph.git"),
        &root.join("tree"),
        None,
        Duration::from_secs(2),
    );
    let elapsed = started.elapsed();
    std::fs::remove_dir_all(&root)?;

    let error = cloned
        .err()
        .context("a clone from a silent remote succeeded")?;
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert!(elapsed < Duration::from_secs(20), "took {elapsed:?}");
    Ok(())
}

/// A push the remote holds open is stopped at its bound, so a write under the lease
/// cannot land after another copy has taken the lease over. The remote, asked after, does not
/// hold the commit, so the same push may land when it is made again: [`Push::RemoteFailed`],
/// which a write makes again or defers to its client, never a failure it answers `500`.
///
/// The bound covers the push and the fetch that asks the remote after it. On a loaded machine
/// that fetch can outlast the bound too, and the outcome is then [`Push::Unknown`], a correct
/// answer but not the one tested, so such a try checks nothing: the test tries again with the
/// bound doubled, 10, 20 and then 40 s, and fails saying it checked nothing only when every try
/// was unknown. Every try must still leave the remote without the commit and end within its
/// bound plus 60 s, far short of the hook's 300 s.
#[test]
fn a_push_the_remote_holds_open_is_stopped() -> Result<()> {
    let root = scratch("push-held")?;
    git(
        &root,
        &[
            "init",
            "--quiet",
            "--bare",
            "--initial-branch=main",
            "remote.git",
        ],
    )?;
    let hook = root.join("remote.git/hooks/pre-receive");
    // The hook holds the push open far longer than the network timeout, so a push that is stopped
    // at its bound returns in about that timeout, while one the remote held open would wait the
    // whole hook. The assertion below sits between the two with wide margin, so load cannot blur
    // them, and the push's process-group kill stops the hook when the timeout fires.
    let held = Duration::from_secs(300);
    executable(&hook, &format!("#!/bin/sh\nsleep {}\n", held.as_secs()))?;
    let remote = root.join("remote.git");
    let remote = remote.to_str().context("remote path is not UTF-8")?;
    git(&root, &["clone", "--quiet", remote, "tree"])?;
    let tree = root.join("tree");
    std::fs::write(tree.join("rules.md"), "# Rules\n")?;
    git(&tree, &["add", "rules.md"])?;
    git(&tree, &["commit", "--quiet", "--message", "rules"])?;
    git(&tree, &["branch", "--quiet", "--move", "main"])?;

    let mut repo = Repo::open(&tree)?;
    let mut timeout = Duration::from_secs(10);
    let mut unknown = Vec::new();
    let mut tries = Vec::new();
    for _ in 0..HELD_PUSH_TRIES {
        repo.network_timeout = Some(timeout);
        let started = Instant::now();
        let pushed = repo.push();
        let elapsed = started.elapsed();
        // Deterministic, not timing: the remote never took the push. The pre-receive hook holds
        // receive-pack open until long past the bound, so a push stopped at the bound updates no
        // ref, while one the remote let through would have landed `main`.
        let landed = output(&tree, &["ls-remote", "--heads", remote])?;
        let ended_unknown = matches!(pushed, Ok(Push::Unknown(_)));
        tries.push((timeout, pushed, elapsed, landed));
        if !ended_unknown {
            break;
        }
        timeout = timeout.saturating_mul(2);
    }
    std::fs::remove_dir_all(&root)?;

    for (timeout, pushed, elapsed, landed) in tries {
        assert!(
            landed.is_empty(),
            "the push landed on the remote despite being stopped at {timeout:?}: {landed}"
        );
        assert!(
            elapsed < timeout + held / 5,
            "the remote held the push open past its {timeout:?} bound, to {elapsed:?}"
        );
        match pushed {
            Ok(Push::RemoteFailed(why)) => {
                assert!(why.contains("timed out"), "{why}");
                assert!(why.contains("the remote does not hold the commit"), "{why}");
                return Ok(());
            }
            Ok(Push::Unknown(why)) => unknown.push(format!("{timeout:?}: {why}")),
            other => anyhow::bail!("a push the remote held open ended as {other:?}"),
        }
    }
    anyhow::bail!(
        "in {HELD_PUSH_TRIES} tries the look at the remote after the stopped push timed out too, \
         so this test checked nothing: {unknown:?}"
    )
}

/// How many tries [`a_push_the_remote_holds_open_is_stopped`] makes, each with the bound of
/// the one before doubled, from 10 s.
const HELD_PUSH_TRIES: u32 = 3;

/// A branch that has an upstream whose ref git cannot resolve — here the remote-tracking
/// ref is gone — was read as having none, so `unpublished` named none of the commits the
/// remote lacks and a write could publish them (round-4 review of d5655fc, older items).
#[test]
fn an_upstream_git_cannot_resolve_is_not_read_as_none() -> Result<()> {
    let root = scratch("upstream-unresolved")?;
    git(
        &root,
        &[
            "init",
            "--quiet",
            "--bare",
            "--initial-branch=main",
            "remote.git",
        ],
    )?;
    let remote = root.join("remote.git");
    let remote = remote.to_str().context("remote path is not UTF-8")?;
    git(&root, &["clone", "--quiet", remote, "tree"])?;
    let tree = root.join("tree");
    std::fs::write(tree.join("rules.md"), "# Rules\n")?;
    git(&tree, &["add", "rules.md"])?;
    git(&tree, &["commit", "--quiet", "--message", "rules"])?;
    git(&tree, &["branch", "--quiet", "--move", "main"])?;
    git(
        &tree,
        &["push", "--quiet", "--set-upstream", "origin", "main"],
    )?;
    std::fs::write(tree.join("notes.md"), "# Notes\n")?;
    git(&tree, &["add", "notes.md"])?;
    git(&tree, &["commit", "--quiet", "--message", "not pushed"])?;
    git(&tree, &["update-ref", "-d", "refs/remotes/origin/main"])?;

    let work = Repo::open(&tree)?.unpublished();
    std::fs::remove_dir_all(&root)?;

    assert!(
        !matches!(&work, Ok(work) if work.is_empty()),
        "an upstream git could not resolve was read as none: {work:?}"
    );
    Ok(())
}

/// A clone whose own commit `record.md` the remote lacks, while someone else's commit
/// `other.md` has landed on the remote's `main`: the state a write is in when its push was
/// refused because `main` moved on.
fn behind_a_newer_main(label: &str) -> Result<(PathBuf, PathBuf)> {
    let (root, tree) = published(label)?;
    let remote = root.join("remote.git");
    let remote = remote.to_str().context("remote path is not UTF-8")?;
    git(&root, &["clone", "--quiet", remote, "other"])?;
    let other = root.join("other");
    commit_one(&other, "other.md")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    commit_one(&tree, "record.md")?;
    Ok((root, tree))
}

fn rebaser() -> Author {
    Author {
        name: "Ada".to_owned(),
        email: "ada@example.com".to_owned(),
    }
}

/// A bound for tests whose fetch must succeed: far past what a local fetch takes under load, so
/// only the hook's wait, which is longer, can go past it.
const ROOMY_BOUND: Duration = Duration::from_secs(10);

/// A rebase is local work, and a time limit that stopped it part way would leave a rebase in
/// progress, which the server reads as a conflict although no change met another. So the
/// network bound does not stop it: a rebase slower than the bound — under a loaded disk, here a
/// hook that waits past the bound in the first transaction that moves `HEAD` or a branch, which
/// the fetch never does and the rebase always does — completes, with no rebase left in
/// progress.
#[test]
fn a_rebase_slower_than_the_network_bound_completes() -> Result<()> {
    let (root, tree) = behind_a_newer_main("rebase-slow")?;
    let (slowed, calls) =
        slow_the_first_branch_move(&root, &tree, ROOMY_BOUND + Duration::from_secs(2))?;
    let mut repo = Repo::open(&tree)?;
    repo.network_timeout = Some(ROOMY_BOUND);
    let rebased = repo.pull_rebase(&rebaser());
    let in_progress = repo.rebase_in_progress();
    let waited = slowed.exists();
    let called = std::fs::read_to_string(&calls).unwrap_or_default();
    let files = output(&tree, &["ls-files"])?;
    std::fs::remove_dir_all(&root)?;

    assert!(rebased.is_ok(), "{rebased:?}");
    assert!(
        waited,
        "the hook never waited in the rebase, so this test checks nothing: {called}"
    );
    assert!(!in_progress, "a rebase was left in progress");
    for name in ["other.md", "record.md"] {
        assert!(files.lines().any(|file| file == name), "{name}: {files}");
    }
    Ok(())
}

/// Makes the first ref transaction in `tree` that moves `HEAD` or a branch wait `wait`, as a
/// loaded disk would: a rebase or a fast-forward always makes one, a fetch never does. Returns
/// the file that says it waited, and the log of every hook call, for a test to show when it
/// did not.
fn slow_the_first_branch_move(
    root: &Path,
    tree: &Path,
    wait: Duration,
) -> Result<(PathBuf, PathBuf)> {
    let slowed = root.join("slowed");
    let calls = root.join("calls.log");
    executable(
        &tree.join(".git/hooks/reference-transaction"),
        &format!(
            "#!/bin/sh\nrefs=$(cat)\necho \"$1: $refs\" >> '{calls}'\n[ \"$1\" = prepared ] || exit 0\ncase \"$refs\" in\n  *' HEAD'*|*' refs/heads/'*) ;;\n  *) exit 0 ;;\nesac\n[ -e '{marker}' ] && exit 0\n: > '{marker}'\nsleep {seconds}\n",
            calls = calls.display(),
            marker = slowed.display(),
            seconds = wait.as_secs(),
        ),
    )?;
    Ok((slowed, calls))
}

/// A fast-forward is local work too, so the network bound does not stop it: one slower than
/// the bound completes, leaves no lock and a clean tree, and the branch stands where the
/// remote's does.
#[test]
fn a_fast_forward_slower_than_the_network_bound_completes() -> Result<()> {
    let (root, tree) = published("ff-slow")?;
    let remote = root.join("remote.git");
    let remote_text = remote.to_str().context("remote path is not UTF-8")?;
    git(&root, &["clone", "--quiet", remote_text, "other"])?;
    let other = root.join("other");
    commit_one(&other, "other.md")?;
    git(&other, &["push", "--quiet", "origin", "main"])?;
    let (slowed, calls) =
        slow_the_first_branch_move(&root, &tree, ROOMY_BOUND + Duration::from_secs(2))?;
    let mut repo = Repo::open(&tree)?;
    repo.network_timeout = Some(ROOMY_BOUND);
    let pulled = repo.pull_ff_only();
    let waited = slowed.exists();
    let called = std::fs::read_to_string(&calls).unwrap_or_default();
    let locks = locks_in(&tree.join(".git"))?;
    let status = output(&tree, &["status", "--porcelain"])?;
    let head = repo.head()?;
    let remote_head = output(&remote, &["rev-parse", "main"])?;
    std::fs::remove_dir_all(&root)?;

    assert!(pulled.is_ok(), "{pulled:?}");
    assert!(
        waited,
        "the hook never waited in the fast-forward, so this test checks nothing: {called}"
    );
    assert_eq!(locks, Vec::<PathBuf>::new(), "locks left");
    assert_eq!(status, "", "the tree is not clean");
    assert_eq!(head, remote_head);
    Ok(())
}

/// Every lock file git left under `git_dir`.
fn locks_in(git_dir: &Path) -> Result<Vec<PathBuf>> {
    let mut locks = Vec::new();
    let mut pending = vec![git_dir.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else if path
                .extension()
                .is_some_and(|extension| extension == "lock")
            {
                locks.push(path.strip_prefix(git_dir)?.to_path_buf());
            }
        }
    }
    locks.sort();
    Ok(locks)
}

/// A branch with no upstream is refused, as `git pull` refuses it: [`Repo::unpublished`] sees
/// a commit the remote lacks only through the upstream, so a fast-forward onto the remote's
/// branch here would let a write publish this commit, which is a person's own.
#[test]
fn a_branch_with_no_upstream_is_refused_a_fast_forward() -> Result<()> {
    let (root, tree) = published("ff-no-upstream")?;
    git(&tree, &["branch", "--quiet", "--unset-upstream"])?;
    commit_one(&tree, "own.md")?;
    let repo = Repo::open(&tree)?;
    let pulled = repo.pull_ff_only();
    let unpublished = repo.unpublished();
    std::fs::remove_dir_all(&root)?;

    let error = pulled
        .err()
        .context("a branch with no upstream was fast-forwarded")?;
    assert!(format!("{error:#}").contains("upstream"), "{error:#}");
    assert!(
        matches!(&unpublished, Ok(work) if work.is_empty()),
        "control: unpublished() sees nothing without an upstream: {unpublished:?}"
    );
    Ok(())
}

/// A fetch stopped at the bound while git holds a ref lock is asked to stop first, and git
/// removes its lock, so the next fetch works. Killed outright, it would leave
/// `refs/remotes/origin/main.lock`, and every later fetch would fail.
///
/// The bound is 2 s from the fetch's start, and a loaded machine can spend that before git
/// reaches the ref update. Such a try stops nothing that holds a lock, so it tests nothing: the
/// test tries again until a try's ref update is held when the bound strikes (the hook's `held`
/// file), for up to [`FETCH_TRIES`] tries. The hook holds only while the test arms it, so the
/// next fetch is never held.
#[test]
fn a_fetch_stopped_at_the_bound_leaves_no_lock() -> Result<()> {
    let (root, tree) = behind_a_newer_main("fetch-stopped-lock")?;
    let held = root.join("held");
    let armed = root.join("armed");
    std::fs::write(&armed, "")?;
    executable(
        &tree.join(".git/hooks/reference-transaction"),
        &format!(
            "#!/bin/sh\nrefs=$(cat)\n[ \"$1\" = prepared ] || exit 0\ncase \"$refs\" in *' refs/remotes/'*) ;; *) exit 0 ;; esac\n[ -e '{armed}' ] || exit 0\n[ -e '{held}' ] && exit 0\n: > '{held}'\nsleep 300\n",
            armed = armed.display(),
            held = held.display()
        ),
    )?;
    let mut stopped = Repo::open(&tree)?;
    stopped.network_timeout = Some(Duration::from_secs(2));
    let mut tries = 0;
    let fetched = loop {
        tries += 1;
        let fetched = stopped.fetch();
        if held.exists() || tries == FETCH_TRIES {
            break fetched;
        }
    };
    let waited = held.exists();
    std::fs::remove_file(&armed)?;
    let locks = locks_in(&tree.join(".git"))?;
    let again = Repo::open(&tree)?.fetch();
    std::fs::remove_dir_all(&root)?;

    assert!(
        waited,
        "in {tries} tries the bound always stopped the fetch before git reached the ref update, so this test checks nothing"
    );
    let error = fetched
        .err()
        .context("a fetch held past the bound succeeded")?;
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert_eq!(locks, Vec::<PathBuf>::new(), "locks left");
    assert!(again.is_ok(), "the next fetch failed: {again:?}");
    Ok(())
}

/// How many fetches [`a_fetch_stopped_at_the_bound_leaves_no_lock`] tries before it decides
/// git never reaches the ref update within the bound.
const FETCH_TRIES: u32 = 30;

/// A clone whose checkout does not finish is still marked as `ctx`'s own, because the mark is
/// written before the checkout: the next start then puts it back the way the remote has it,
/// where an unmarked one would read as a person's tree. Here the checkout fails on a file name
/// the disk cannot hold; a person then takes the file out of the remote.
#[test]
fn a_clone_whose_checkout_does_not_finish_is_repaired_on_the_next_start() -> Result<()> {
    let (root, seed) = published("clone-checkout-unfinished")?;
    let long = format!("{}.md", "x".repeat(300));
    let blob = output(&seed, &["hash-object", "-w", "rules.md"])?;
    let rules = output(&seed, &["rev-parse", "HEAD:rules.md"])?;
    let tree_text = format!("100644 blob {rules}\trules.md\n100644 blob {blob}\t{long}\n");
    let bad_tree = stdin_output(&seed, &["mktree"], &tree_text)?;
    let bad = output(
        &seed,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "commit-tree",
            &bad_tree,
            "-p",
            "HEAD",
            "-m",
            "a name too long for the disk",
        ],
    )?;
    git(
        &seed,
        &[
            "push",
            "--quiet",
            "origin",
            &format!("{bad}:refs/heads/main"),
        ],
    )?;
    let remote = root.join("remote.git");
    let remote_text = remote.to_str().context("remote path is not UTF-8")?;
    let clone = root.join("clone");
    let cloned = clone_into(remote_text, &clone, None, Duration::from_secs(120));
    let marked = Repo::open(&clone).map(|repo| repo.cloned_by_ctx());
    // A person takes the file out of the remote again.
    git(
        &seed,
        &[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/main",
        ],
    )?;
    let repaired = Repo::open(&clone).and_then(|repo| repo.reset_to_remote());
    let status = output(&clone, &["status", "--porcelain"]);
    std::fs::remove_dir_all(&root)?;

    assert!(
        cloned.is_err(),
        "the checkout of a name too long succeeded, so this test checks nothing"
    );
    assert!(
        matches!(marked, Ok(true)),
        "the unfinished clone is not marked: {marked:?}"
    );
    assert!(repaired.is_ok(), "{repaired:?}");
    assert_eq!(status?, "", "the repaired clone is not clean");
    Ok(())
}

/// Control: a clone whose checkout finishes is marked, clean, and its branch tracks the
/// remote's.
#[test]
fn an_untouched_clone_ends_clean_tracking_its_branch() -> Result<()> {
    let (root, _seed) = published("clone-clean")?;
    let remote = root.join("remote.git");
    let remote_text = remote.to_str().context("remote path is not UTF-8")?;
    let clone = root.join("clone");
    clone_into(remote_text, &clone, None, Duration::from_secs(120))?;
    let marked = Repo::open(&clone)?.cloned_by_ctx();
    let status = output(&clone, &["status", "--porcelain"])?;
    let files = output(&clone, &["ls-files"])?;
    let upstream = output(&clone, &["rev-parse", "--abbrev-ref", "@{upstream}"])?;
    std::fs::remove_dir_all(&root)?;

    assert!(marked, "the clone is not marked as ctx's own");
    assert_eq!(status, "", "the clone is not clean");
    assert_eq!(files, "rules.md");
    assert_eq!(upstream, "origin/main");
    Ok(())
}

/// The fetch a rebase starts with talks to the remote, and stays bounded: a remote that stops
/// answering it ends the call at the bound, before any rebase starts.
#[test]
fn a_rebase_whose_fetch_stops_answering_is_stopped_at_the_bound() -> Result<()> {
    let (root, tree) = behind_a_newer_main("rebase-fetch-held")?;
    let held = Duration::from_secs(300);
    stand_in(
        &root,
        &tree,
        "remote.origin.uploadpack",
        &format!("#!/bin/sh\nsleep {}\n", held.as_secs()),
    )?;
    let timeout = Duration::from_secs(2);
    let mut repo = Repo::open(&tree)?;
    repo.network_timeout = Some(timeout);
    let started = Instant::now();
    let rebased = repo.pull_rebase(&rebaser());
    let elapsed = started.elapsed();
    let in_progress = repo.rebase_in_progress();
    std::fs::remove_dir_all(&root)?;

    let error = rebased
        .err()
        .context("a rebase whose fetch the remote held open succeeded")?;
    assert!(format!("{error:#}").contains("timed out"), "{error:#}");
    assert!(
        !in_progress,
        "a rebase started though its fetch was stopped"
    );
    assert!(
        elapsed < timeout + held / 5,
        "the remote held the fetch open past its {timeout:?} bound, to {elapsed:?}"
    );
    Ok(())
}

/// A git stopped by a signal says which, rather than "failed:" with nothing after it.
#[test]
fn a_git_stopped_by_a_signal_says_so() -> Result<()> {
    let (root, tree) = published("git-signalled")?;
    executable(
        &tree.join(".git/hooks/reference-transaction"),
        "#!/bin/sh\n[ \"$1\" = prepared ] || exit 0\nkill -TERM \"$PPID\"\nsleep 2\n",
    )?;
    let ran = Repo::open(&tree)?.run(&["update-ref", "refs/heads/probe", "HEAD"]);
    std::fs::remove_dir_all(&root)?;

    let error = ran.err().context("a git its hook stopped succeeded")?;
    assert!(format!("{error:#}").contains("signal: 15"), "{error:#}");
    Ok(())
}

/// A lock file a stopped git left wedges a clone `ctx` made: the next git call that takes it
/// fails. In a tree somebody keeps the lock may be their own running git's, so it does not.
#[test]
fn a_lock_file_wedges_only_a_clone_ctx_made() -> Result<()> {
    let (root, tree) = published("wedged-lock")?;
    let lock = tree.join(".git/refs/heads/main.lock");
    std::fs::write(&lock, "")?;
    let theirs = Repo::open(&tree)?.wedged();
    std::fs::write(tree.join(".git").join(super::CLONE_MARK), "remote")?;
    let ours = Repo::open(&tree)?.wedged();
    std::fs::remove_file(&lock)?;
    let unlocked = Repo::open(&tree)?.wedged();
    std::fs::remove_dir_all(&root)?;

    assert!(matches!(theirs, Ok(None)), "{theirs:?}");
    assert!(
        matches!(&ours, Ok(Some(why)) if why.contains("lock")),
        "{ours:?}"
    );
    assert!(matches!(unlocked, Ok(None)), "control: {unlocked:?}");
    Ok(())
}
