use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};

use super::super::validation::Key;
use super::cached_structure;

#[test]
fn the_findings_cache_reuses_only_the_matching_commit() -> Result<()> {
    let root = std::env::temp_dir().join(format!("ctx-findings-cache-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"cache-test\"\n")?;
    std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
    std::fs::write(root.join("orphan.md"), "# Orphan\n\n[[nowhere]]\n")?;
    let cache = Mutex::new(None);
    let ignore_error = |_: &anyhow::Error| {};
    let initial =
        cached_structure(&cache, &root, "first", &ignore_error)?.context("initial base")?;
    std::fs::remove_dir_all(&root)?;
    let same = cached_structure(&cache, &root, "first", &ignore_error)?.context("cached base")?;
    let changed = cached_structure(&cache, &root, "second", &ignore_error)?;

    assert!(initial.contains(&Key::Orphan("orphan.md".to_owned())));
    assert!(initial.contains(&Key::Gap {
        from: "orphan.md".to_owned(),
        target: "nowhere".to_owned()
    }));
    assert!(std::sync::Arc::ptr_eq(&initial, &same));
    assert!(
        changed.is_none(),
        "a different commit must reload from disk"
    );
    Ok(())
}

/// A pull or push that did not go through is made again only while the write has retries left
/// and the request will still be inside [`super::retries::RETRY_DEADLINE`] once
/// [`super::retries::RETRY_PAUSE`] has passed: a write that would only wait out the pause and
/// then be deferred is deferred at once, without holding the writer lock through the pause. A
/// push stopped at git's 25 s limit is almost always such a write.
#[test]
fn a_push_is_made_again_only_if_the_retry_would_start_inside_the_window() -> Result<()> {
    let started = Instant::now();
    let after = |seconds| {
        started
            .checked_add(Duration::from_secs(seconds))
            .context("the clock cannot go that far ahead")
    };
    for (seconds, made, expected) in [
        (0, 0, true),
        (0, 1, true),
        (0, super::retries::RETRIES, false),
        // 25 s in, the retry would start 27 s in, and 27 s in, 29 s in: inside the 30 s window.
        (25, 0, true),
        (27, 0, true),
        // 28 s in, the retry would start just as the window closes: not inside it.
        (28, 0, false),
        (29, 0, false),
        (31, 0, false),
    ] {
        let retries = super::retries::Retries { started, made };
        assert_eq!(
            retries.another(after(seconds)?),
            expected,
            "{seconds} s in, {made} retries made"
        );
    }
    Ok(())
}

/// A retry the pause admitted is checked again right before it starts, after the pause and,
/// for a push, the lease check: a thread that woke late, or a slow lease read, can take the
/// write past [`super::retries::RETRY_DEADLINE`], and then the retry is not made.
#[test]
fn a_retry_that_would_start_past_the_window_is_not_made() -> Result<()> {
    let started = Instant::now();
    let retries = super::retries::Retries { started, made: 1 };
    for (seconds, expected) in [(0, true), (29, true), (30, false), (31, false)] {
        let now = started
            .checked_add(Duration::from_secs(seconds))
            .context("the clock cannot go that far ahead")?;
        assert_eq!(retries.inside(now), expected, "{seconds} s in");
    }
    Ok(())
}

/// Runs git in `directory` as a fixture author, and returns its trimmed standard output.
fn git(directory: &std::path::Path, arguments: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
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
    anyhow::ensure!(
        output.status.success(),
        "git {} failed: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// Writes an executable script from a child process. A child another test thread forks holds
/// a copy of every file this process has open until it execs, so a script this process wrote
/// itself could still be open for writing when git runs it, which then fails with "Text file
/// busy". Only the short-lived `sh` below holds this one open.
fn executable(path: &std::path::Path, script: &str) -> Result<()> {
    let mut writer = std::process::Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod 755 \"$1\"", "sh"])
        .arg(path)
        .stdin(std::process::Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(
        &mut writer
            .stdin
            .take()
            .context("the writer has no standard input")?,
        script.as_bytes(),
    )?;
    let status = writer.wait()?;
    anyhow::ensure!(
        status.success(),
        "writing {} failed: {status}",
        path.display()
    );
    Ok(())
}

/// The git time limit for the test whose fetches all end by the limit: room for a loaded
/// machine, and still far short of the 120 s a held fetch sleeps.
const ROOMY_BOUND: Duration = Duration::from_secs(10);

/// Runs `checks` with git limits of 10, 20 and then 40 s until a try checks what its test is for
/// (`Ok(true)`). A try in which a fetch that had to finish was stopped at its limit, as a loaded
/// machine can make one, checks nothing (`Ok(false)`), so it is made again with the limit
/// doubled; any other wrong outcome fails at once (`Err`). Only when every try checked nothing
/// does the test fail, saying so.
fn with_growing_limits(mut checks: impl FnMut(Duration) -> Result<bool>) -> Result<()> {
    let mut limits = Vec::new();
    for seconds in [10, 20, 40] {
        let limit = Duration::from_secs(seconds);
        if checks(limit)? {
            return Ok(());
        }
        limits.push(limit);
    }
    anyhow::bail!(
        "at limits of {limits:?} a fetch that had to finish was stopped each time, so this test \
         checked nothing"
    )
}

/// A clone one commit behind its remote, whose fetches run `upload_pack`'s script, with a git
/// time limit of its own for each call to the remote.
struct Behind {
    /// Holds the remote, the clone, the script and any file the script reads.
    root: std::path::PathBuf,
    repo: crate::git::Repo,
    /// The clone's commit, which the remote has moved on from.
    head: String,
    /// The remote's newest commit.
    newest: String,
}

impl Behind {
    /// Builds it under a fresh directory named for `label`, with git time limit `limit`.
    /// `upload_pack` is given that directory and answers the script that serves each of the
    /// clone's fetches.
    fn new(
        label: &str,
        limit: Duration,
        upload_pack: impl Fn(&std::path::Path) -> String,
    ) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("ctx-pull-{label}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        std::fs::create_dir_all(&root)?;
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
        git(&root, &["clone", "--quiet", "remote.git", "seed"])?;
        let seed = root.join("seed");
        std::fs::write(seed.join("rules.md"), "# Rules\n")?;
        git(&seed, &["add", "rules.md"])?;
        git(&seed, &["commit", "--quiet", "--message", "rules"])?;
        git(&seed, &["push", "--quiet", "origin", "HEAD:main"])?;
        git(&root, &["clone", "--quiet", "remote.git", "tree"])?;
        std::fs::write(seed.join("index.md"), "# Index\n")?;
        git(&seed, &["add", "index.md"])?;
        git(&seed, &["commit", "--quiet", "--message", "index"])?;
        git(&seed, &["push", "--quiet", "origin", "HEAD:main"])?;
        let tree = root.join("tree");
        let script = root.join("upload-pack");
        executable(&script, &upload_pack(&root))?;
        let script = script.to_str().context("the script path is not UTF-8")?;
        git(&tree, &["config", "remote.origin.uploadpack", script])?;
        Ok(Self {
            repo: crate::git::Repo::open(&tree)?.with_network_timeout(limit),
            head: git(&tree, &["rev-parse", "HEAD"])?,
            newest: git(&seed, &["rev-parse", "HEAD"])?,
            root,
        })
    }

    /// Where the clone stands now.
    fn now_at(&self) -> Result<String> {
        git(&self.root.join("tree"), &["rev-parse", "HEAD"])
    }
}

impl Drop for Behind {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Names an [`super::ApplyError`] for a failure message.
fn named(error: &super::ApplyError) -> String {
    match error {
        super::ApplyError::Caller(error) => format!("Caller({error:#})"),
        super::ApplyError::Server(error) => format!("Server({error:#})"),
        super::ApplyError::Unheld(error) => format!("Unheld({error:#})"),
        super::ApplyError::Unknown(why) => format!("Unknown({why})"),
        super::ApplyError::RemoteFailed(why) => format!("RemoteFailed({why})"),
        super::ApplyError::FetchStopped(why) => format!("FetchStopped({why})"),
    }
}

/// A write's first pull whose fetch the remote held open past git's time limit has written
/// nothing, here or on the remote, so it is made again, as a push that did not land is: the fetch
/// after it takes the remote's newest commit. The retry window does not decide this test, which
/// `a_push_is_made_again_only_if_the_retry_would_start_inside_the_window` tests: the write's
/// clock starts as the held fetch is stopped, so a slow stop leaves the window open. A try whose
/// retried fetch was stopped too, at a limit that a loaded machine outran, checks nothing.
#[test]
fn a_pull_whose_fetch_is_stopped_is_made_again_inside_the_window() -> Result<()> {
    with_growing_limits(|limit| {
        let behind = Behind::new("held-once", limit, |root| {
            format!(
                "#!/bin/sh\nif [ -e '{0}/hold' ]; then rm '{0}/hold'; exec sleep 120; fi\n\
                 exec git-upload-pack \"$@\"\n",
                root.display()
            )
        })?;
        std::fs::write(behind.root.join("hold"), "")?;
        let mut retries = super::retries::Retries {
            started: Instant::now()
                .checked_add(limit)
                .context("the clock cannot go that far ahead")?,
            made: 0,
        };
        let pulled = super::pull(&behind.repo, &mut retries);
        anyhow::ensure!(
            !behind.root.join("hold").exists(),
            "no fetch was held, so this test checks nothing"
        );
        match &pulled {
            Ok(()) => {}
            Err(super::ApplyError::FetchStopped(why))
                if retries.made >= 1 && why.contains("timed out") =>
            {
                return Ok(false);
            }
            Err(error) => anyhow::bail!("the pull ended as {}", named(error)),
        }
        anyhow::ensure!(retries.made >= 1, "the pull was not made again");
        anyhow::ensure!(
            behind.now_at()? == behind.newest,
            "the clone did not take the remote's commit"
        );
        Ok(true)
    })
}

/// A first pull whose fetch is stopped once the retry window will have passed is deferred to
/// the client, as a push that did not land is, and the clone stays where it was. Every fetch is
/// held, so a limit that a loaded machine outruns changes nothing here.
#[test]
fn a_pull_whose_fetch_is_stopped_past_the_window_is_deferred() -> Result<()> {
    let behind = Behind::new("held-late", ROOMY_BOUND, |root| {
        format!(
            "#!/bin/sh\nif [ -e '{}/hold' ]; then exec sleep 120; fi\nexec git-upload-pack \"$@\"\n",
            root.display()
        )
    })?;
    std::fs::write(behind.root.join("hold"), "")?;
    let mut retries = super::retries::Retries {
        started: Instant::now()
            .checked_sub(Duration::from_secs(29))
            .context("the clock cannot go back 29 s")?,
        made: 0,
    };
    let pulled = super::pull(&behind.repo, &mut retries);

    let why = match &pulled {
        Err(super::ApplyError::FetchStopped(why)) => why.clone(),
        Err(error) => anyhow::bail!("the pull ended as {}", named(error)),
        Ok(()) => anyhow::bail!("a pull whose fetch was held open succeeded"),
    };
    assert!(why.contains("timed out"), "{why}");
    assert_eq!(retries.made, 0, "a pull past the window was made again");
    assert_eq!(behind.now_at()?, behind.head, "the clone moved");
    Ok(())
}

/// A first pull that fails for any reason but git's time limit stays the server's failure, as
/// it was: only a stopped fetch is known to have written nothing anywhere. A try in which the
/// refusing fetch itself was stopped at its limit, before it could refuse, checks nothing.
#[test]
fn a_pull_that_fails_otherwise_is_the_servers_failure() -> Result<()> {
    with_growing_limits(|limit| {
        let behind = Behind::new("refused", limit, |_| {
            "#!/bin/sh\necho 'the remote refused' >&2\nexit 1\n".to_owned()
        })?;
        let mut retries = super::retries::Retries {
            started: Instant::now(),
            made: 0,
        };
        let pulled = super::pull(&behind.repo, &mut retries);
        match &pulled {
            Err(super::ApplyError::Server(error))
                if format!("{error:#}").contains("the remote refused") =>
            {
                if retries.made > 0 {
                    // A fetch before the refusing one was stopped at its limit and made again.
                    return Ok(false);
                }
                Ok(true)
            }
            Err(super::ApplyError::FetchStopped(why)) if why.contains("timed out") => Ok(false),
            Err(error) => anyhow::bail!("the pull ended as {}", named(error)),
            Ok(()) => anyhow::bail!("a pull the remote refused succeeded"),
        }
    })
}

/// A delete in a change removes a record, so one that expects `absent` is the caller's
/// error, refused before the tree is touched. Control: the same change with the record's
/// hash is taken, and a put in it that expects `absent` is too.
#[test]
fn a_delete_that_expects_absent_is_refused_and_a_hashed_one_is_taken() -> Result<()> {
    use super::{edits, ApplyError, Change};
    use crate::protocol::{DeleteFile, RecordFile, ABSENT};

    let change = |delete: &str| Change::Together {
        deletes: vec![DeleteFile {
            expect_sha256: delete.to_owned(),
            path: "decisions/gone.md".to_owned(),
        }],
        puts: vec![RecordFile {
            content: "---\ntype: index\n---\n# New\n".to_owned(),
            expect_sha256: Some(ABSENT.to_owned()),
            path: "decisions/new.md".to_owned(),
        }],
        thread: None,
    };
    let refused = match edits(&change(ABSENT)) {
        Err(ApplyError::Caller(error)) => format!("{error:#}"),
        Err(_) => anyhow::bail!("a delete expecting absent failed as no caller error"),
        Ok(_) => anyhow::bail!("a delete expecting absent was taken"),
    };
    assert!(refused.contains("a delete removes a record"), "{refused}");
    let hashed = change(&"0".repeat(64));
    let (taken, findings) =
        edits(&hashed).map_err(|_| anyhow::anyhow!("a delete naming a hash was refused"))?;
    assert_eq!(taken.len(), 2);
    assert!(findings.is_empty());
    Ok(())
}

/// Runs `body` on a fresh root in a child of this test process, `test` the test's name,
/// whose environment names that root's own state and data directories and no lease bucket:
/// the base-load counter is the child's own.
fn in_a_child(test: &str, body: fn(&std::path::Path) -> Result<()>) -> Result<()> {
    const CHILD: &str = "CTX_CACHE_TEST_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        return body(std::path::Path::new(&root));
    }
    let name = test.rsplit("::").next().unwrap_or(test);
    let root = std::env::temp_dir().join(format!("ctx-cache-{name}-{}", std::process::id()));
    std::fs::create_dir(&root)?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, &root)
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env_remove("CTX_LEASE_BUCKET")
        .env_remove("K_SERVICE")
        .output()?;
    std::fs::remove_dir_all(&root)?;
    anyhow::ensure!(
        output.status.success(),
        "child failed: {}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// A clone of a bare remote under `root` whose `main` holds `ctx.toml`, a rules page that
/// links `index.md`, and `files`, served by a [`Shared`](super::Shared).
fn seeded(root: &std::path::Path, files: &[(&str, &str)]) -> Result<super::Shared> {
    let git = |directory: &std::path::Path, args: &[&str]| -> Result<()> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(directory)
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    git(
        root,
        &["init", "--bare", "--initial-branch=main", "remote.git"],
    )?;
    git(root, &["clone", "--quiet", "remote.git", "tree"])?;
    let tree = root.join("tree");
    std::fs::write(tree.join("ctx.toml"), "version = 1\nid = \"cache-test\"\n")?;
    std::fs::write(
        tree.join("rules.md"),
        "---\ntype: rules\n---\n# Rules\n\n[[index]]\n",
    )?;
    for (path, content) in files {
        std::fs::write(tree.join(path), content)?;
    }
    git(&tree, &["add", "."])?;
    git(
        &tree,
        &[
            "-c",
            "user.name=Fixture",
            "-c",
            "user.email=fixture@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "-m",
            "seed",
        ],
    )?;
    git(&tree, &["push", "--quiet", "-u", "origin", "main"])?;
    super::Shared::new(crate::context::Context::open(&tree)?)
}

fn ada() -> crate::server::identity::Caller {
    crate::server::identity::Caller {
        name: "Ada".to_owned(),
        email: "ada@example.com".to_owned(),
        via: crate::server::identity::Via::Local,
    }
}

/// Applies `change` and fails unless it committed.
fn committed(shared: &super::Shared, change: &super::Change) -> Result<()> {
    let result = super::apply(
        shared,
        &ada(),
        "ada@example.com (cache-test)",
        change,
        "cache-test",
        std::time::Instant::now(),
        None,
    );
    anyhow::ensure!(
        matches!(result, Ok(super::Applied::Committed(_))),
        "the write did not commit"
    );
    Ok(())
}

#[test]
fn two_consecutive_puts_load_the_base_only_once() -> Result<()> {
    in_a_child(
        "server::write::transaction::tests::two_consecutive_puts_load_the_base_only_once",
        two_puts_in,
    )
}

fn two_puts_in(root: &std::path::Path) -> Result<()> {
    use super::{Change, BASE_LOADS};
    use crate::protocol::RecordFile;

    let shared = seeded(
        root,
        &[(
            "index.md",
            "---\ntype: index\n---\n# Index\n\n[[first]]\n[[second]]\n",
        )],
    )?;
    BASE_LOADS.with(|loads| loads.set(0));
    for path in ["first.md", "second.md"] {
        let change = Change::Put(vec![RecordFile {
            path: path.to_owned(),
            content: "---\ntype: index\n---\n# Cached record\n".to_owned(),
            expect_sha256: None,
        }]);
        committed(&shared, &change)?;
    }
    let loads = BASE_LOADS.with(std::cell::Cell::get);
    assert_eq!(loads, 1, "two consecutive puts must load their base once");
    Ok(())
}

/// Every write is checked against the findings of the tree it starts from, a delete's too,
/// and those findings come from one cache keyed by commit: the delete loads its base once,
/// and the put after it reads the findings the delete's commit left, loading nothing.
#[test]
fn the_base_findings_come_from_the_cache_on_the_second_write() -> Result<()> {
    in_a_child(
            "server::write::transaction::tests::the_base_findings_come_from_the_cache_on_the_second_write",
            delete_then_put_in,
        )
}

fn delete_then_put_in(root: &std::path::Path) -> Result<()> {
    use super::{Change, BASE_LOADS};
    use crate::protocol::RecordFile;

    let shared = seeded(
        root,
        &[
            ("index.md", "---\ntype: index\n---\n# Index\n\n[[first]]\n"),
            ("first.md", "---\ntype: index\n---\n# First\n"),
            // Nothing links it, so deleting it leaves no finding behind.
            ("stray.md", "---\ntype: index\n---\n# Stray\n"),
        ],
    )?;
    BASE_LOADS.with(|loads| loads.set(0));
    committed(
        &shared,
        &Change::Delete {
            path: "stray.md".to_owned(),
        },
    )?;
    committed(
        &shared,
        &Change::Put(vec![RecordFile {
            path: "first.md".to_owned(),
            content: "---\ntype: index\n---\n# First, again\n".to_owned(),
            expect_sha256: None,
        }]),
    )?;
    let loads = BASE_LOADS.with(std::cell::Cell::get);
    assert_eq!(
        loads, 1,
        "the delete must load its base once, and the put after it read the findings the \
             delete's commit left"
    );
    Ok(())
}

#[test]
#[ignore = "requires a production-size tree named by CTX_TIMING_TREE"]
fn findings_cache_warm_and_cold_load_time() -> Result<()> {
    let root = std::env::var_os("CTX_TIMING_TREE")
        .context("CTX_TIMING_TREE must name the tree to measure")?;
    let root = std::path::Path::new(&root);
    let records = crate::context::Context::open(root)?.tree.docs.len();
    assert!(records > 0, "the timing tree loaded no records");
    let cache = Mutex::new(None);
    let ignore_error = |_: &anyhow::Error| {};
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for iteration in 0..5 {
        let commit = format!("commit-{iteration}");
        let start = std::time::Instant::now();
        let loaded =
            cached_structure(&cache, root, &commit, &ignore_error)?.context("cold base")?;
        cold.push(start.elapsed());
        let start = std::time::Instant::now();
        let reused =
            cached_structure(&cache, root, &commit, &ignore_error)?.context("warm base")?;
        warm.push(start.elapsed());
        assert!(std::sync::Arc::ptr_eq(&loaded, &reused));
    }
    cold.sort_unstable();
    warm.sort_unstable();
    let cold = cold.get(2).context("cold timing median")?;
    let warm = warm.get(2).context("warm timing median")?;
    println!(
        "{records} records; cold base median {:.6} ms; warm base median {:.6} ms",
        cold.as_secs_f64() * 1000.0,
        warm.as_secs_f64() * 1000.0
    );
    Ok(())
}
