use std::sync::Mutex;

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

/// A push that did not land is made again only while the write has retries left and the
/// request will still be inside [`super::RETRY_DEADLINE`] once [`super::PUSH_PAUSE`] has passed:
/// a write that would only wait out the pause and then be deferred is deferred at once, without
/// holding the writer lock through the pause. A push stopped at git's 25 s limit is almost always
/// such a write.
#[test]
fn a_push_is_made_again_only_if_the_retry_would_start_inside_the_window() -> Result<()> {
    let ago = |seconds| {
        std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(seconds))
            .context("the clock cannot go back that far")
    };
    for (started, made, expected) in [
        (ago(0)?, 0, true),
        (ago(0)?, 1, true),
        (ago(0)?, super::PUSH_RETRIES, false),
        // 25 s in, the retry would start about 27 s in: inside the 30 s window, with 3 s to spare
        // for a loaded machine between building `started` and the check.
        (ago(25)?, 0, true),
        // 29 s in, the pause alone would take it past the window.
        (ago(29)?, 0, false),
        (ago(31)?, 0, false),
    ] {
        let retries = super::Retries { started, made };
        assert_eq!(
            retries.another(),
            expected,
            "{:?} in, {made} retries made",
            started.elapsed()
        );
    }
    Ok(())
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
