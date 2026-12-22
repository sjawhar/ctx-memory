//! A fetch a write makes before it publishes anything — its first pull's, the one that puts a
//! clone `ctx` made back the way the remote has it, or the one before a rebase onto a newer main
//! after the remote refused its push — stopped at git's time limit for a call to the remote,
//! `git::NETWORK_TIMEOUT`. The write has written nothing on the remote, so it is deferred to the
//! client as a push the remote did not take is
//! (`stopped_push::a_push_stopped_before_it_landed_is_deferred_and_put_back`); only the first
//! pull is made again first, while the retry window leaves room.

use anyhow::{Context as _, Result};
use serde_json::Value;

use crate::fixtures::{good_record, put_body};
use crate::logging::Logged;
use crate::support::{fetch_window, fixture_clone, git, remote_of, remove_fixture};

/// The lines of `logged` that start with `prefix`.
fn lines_starting<'log>(logged: &'log str, prefix: &str) -> Vec<&'log str> {
    logged
        .lines()
        .filter(|line| line.starts_with(prefix))
        .collect()
}

/// Checks that a write was deferred because a fetch of its was stopped: `503` with
/// `Retry-After: 30`, an error that says so and that it timed out, one `write deferred:` line
/// that the alert on a remote that does not take a write matches, and no `write failed:` line.
fn assert_fetch_deferred(status: u16, retry_after: Option<&str>, body: &Value, logged: &str) {
    assert_eq!(status, 503, "unexpected body: {body}");
    assert_eq!(retry_after, Some("30"), "unexpected body: {body}");
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.starts_with("the write's fetch was stopped")
                && error.contains("timed out")),
        "the answer does not say the write's fetch was stopped: {body}"
    );
    assert_eq!(
        lines_starting(
            logged,
            "write deferred: /v1/records/put 503 the remote failed "
        )
        .len(),
        1,
        "the deferral is not one write deferred: line an alert matches: {logged}"
    );
    assert!(
        lines_starting(logged, "write failed: ").is_empty(),
        "a deferred write was logged as failed: {logged}"
    );
}

/// A clone `ctx` made is put back the way the remote has it before each write, starting with
/// a fetch. That fetch stopped at git's time limit left the clone as it was and the remote
/// untouched, but the write was answered `500`; now it is deferred. The fetch is the write's
/// first and only one: the clone still holds the file the reset would have removed, and no pull
/// was made again.
#[test]
fn a_write_whose_clone_cannot_be_put_back_in_time_is_deferred() -> Result<()> {
    let tree = fixture_clone("write-reset-stopped")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    // The clone is the server's own, as a container's is, so a write first puts it back.
    std::fs::write(
        tree.join(".git/ctx-memory-clone"),
        bare.to_string_lossy().as_bytes(),
    )?;
    let hold = root.join("hold");
    let fetch_log = root.join("fetches");
    crate::support::write_executable(
        &root.join("upload-pack"),
        &format!(
            "#!/bin/sh\n\
             if [ -e '{}' ]; then echo held >> '{}'; exec sleep 120; fi\n\
             exec git-upload-pack \"$@\"\n",
            hold.display(),
            fetch_log.display()
        ),
    )?;
    let wrapper = root.join("upload-pack");
    let wrapper_text = wrapper
        .to_str()
        .context("wrapper path is not valid UTF-8")?;
    git(&tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    // What a write whose rollback failed leaves: a file nobody committed.
    let stray = tree.join("decisions/stray.md");
    std::fs::create_dir_all(tree.join("decisions"))?;
    std::fs::write(&stray, "a file nobody committed\n")?;
    std::fs::write(&hold, "")?;
    let (status, retry_after, body) = server.post_answer(
        Some("ada@example.com"),
        "/v1/records/put",
        &put_body("decisions/deferred.md", &good_record(), "session-reset"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    let fetches = std::fs::read_to_string(&fetch_log).unwrap_or_default();
    let remote_head = git(&bare, &["rev-parse", "main"])?;
    let stray_kept = stray.exists();
    remove_fixture(&tree)?;

    assert_eq!(
        fetches.lines().count(),
        1,
        "not exactly one fetch was held: {status} {body}\n{logged}"
    );
    assert!(
        stray_kept,
        "the stray file is gone, so the reset ran and this test checks nothing"
    );
    assert!(
        lines_starting(&logged, "pull retried").is_empty(),
        "a pull was made again, so the held fetch was the pull's: {logged}"
    );
    assert_eq!(remote_head, start, "the remote's main moved");
    assert_fetch_deferred(status, retry_after.as_deref(), &body, &logged);
    Ok(())
}

/// A push the remote refuses because it moved on is rebased onto the newer main, after a
/// fetch. That fetch stopped at git's time limit left the remote without the write's commit and
/// the clone put back, but the write was answered `500`; now it is deferred. The wrapper serves
/// the write's pull, then moves the remote on with a second clone's commit; it serves the fetch
/// that settles the refused push, and holds every fetch after it.
#[test]
fn a_write_whose_rebase_fetch_is_stopped_is_deferred() -> Result<()> {
    let tree = fixture_clone("write-rebase-fetch-stopped")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let bare_text = bare.to_str().context("remote path is not valid UTF-8")?;
    let start = git(&tree, &["rev-parse", "HEAD"])?;
    let seed = root.join("seed");
    let seed_text = seed.to_str().context("seed path is not valid UTF-8")?;
    git(root, &["clone", "--quiet", bare_text, seed_text])?;
    std::fs::write(seed.join("other.md"), "# Other\n")?;
    git(&seed, &["add", "other.md"])?;
    git(
        &seed,
        &[
            "-c",
            "user.name=Seed",
            "-c",
            "user.email=seed@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--quiet",
            "--message",
            "a commit the remote takes during the write",
        ],
    )?;
    let moved = git(&seed, &["rev-parse", "HEAD"])?;
    let armed = root.join("armed");
    let fetch_log = root.join("fetches");
    let wrapper = root.join("upload-pack");
    crate::support::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\n\
             if [ -e '{armed}' ]; then\n\
             n=$(($(cat '{armed}') + 1)); echo $n > '{armed}'\n\
             if [ $n -ge 3 ]; then echo held >> '{fetches}'; exec sleep 120; fi\n\
             git-upload-pack \"$@\"; s=$?\n\
             if [ $n -eq 1 ]; then env -u GIT_DIR -u GIT_WORK_TREE -u GIT_INDEX_FILE \
             -u GIT_PROTOCOL git -C '{seed}' push --quiet origin HEAD:main \
             </dev/null >/dev/null 2>&1; fi\n\
             exit $s\n\
             fi\n\
             exec git-upload-pack \"$@\"\n",
            armed = armed.display(),
            fetches = fetch_log.display(),
            seed = seed.display()
        ),
    )?;
    let wrapper_text = wrapper
        .to_str()
        .context("wrapper path is not valid UTF-8")?;
    git(&tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    std::fs::write(&armed, "0")?;
    let (status, retry_after, body) = server.post_answer(
        Some("ada@example.com"),
        "/v1/records/put",
        &put_body("decisions/deferred.md", &good_record(), "session-rebase"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    let fetches = std::fs::read_to_string(&fetch_log).unwrap_or_default();
    let remote_head = git(&bare, &["rev-parse", "main"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let local_head = git(&tree, &["rev-parse", "HEAD"])?;
    let dirt = git(&tree, &["status", "--porcelain", "--untracked-files=all"])?;
    remove_fixture(&tree)?;

    assert_eq!(
        remote_head, moved,
        "the remote did not move on during the write, so its push was never refused: {status} \
         {body}\n{logged}"
    );
    assert!(
        fetches.lines().count() >= 1,
        "no fetch was held, so this test checks nothing: {status} {body}\n{logged}"
    );
    assert!(
        !listing.lines().any(|name| name == "decisions/deferred.md"),
        "the remote holds a write its caller was told to send again: {listing}"
    );
    assert_eq!(
        local_head, start,
        "the clone is not back where the write found it"
    );
    assert_eq!(dirt, "", "the deferred write left the clone dirty");
    assert_fetch_deferred(status, retry_after.as_deref(), &body, &logged);
    Ok(())
}

/// A write whose first pull the remote holds open past git's time limit was answered `500`,
/// which the client does not send again, though it had written nothing. Now it is deferred:
/// `503` with `Retry-After`, which the client sends again, and a `write deferred:` line whose
/// reason starts `the remote failed `, which the alert on a remote that does not take a write
/// matches. Every fetch is held, so a pull made again inside the window is held too.
#[test]
fn a_write_whose_pull_is_stopped_is_deferred() -> Result<()> {
    let tree = fixture_clone("write-pull-stopped")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    let local_start = git(&tree, &["rev-parse", "HEAD"])?;
    // The server starts with fetches that reach the remote; once `hold` exists, every fetch
    // writes a line to `fetch_log` and is held open far past the server's time limit, which kills
    // it with its process group.
    let hold = root.join("hold");
    let fetch_log = root.join("fetches");
    let wrapper = root.join("upload-pack");
    crate::support::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\n\
             if [ -e '{}' ]; then echo held >> '{}'; exec sleep 120; fi\n\
             exec git-upload-pack \"$@\"\n",
            hold.display(),
            fetch_log.display()
        ),
    )?;
    let wrapper_text = wrapper
        .to_str()
        .context("wrapper path is not valid UTF-8")?;
    git(&tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    std::fs::write(&hold, "")?;
    let (status, retry_after, body) = server.post_answer(
        Some("ada@example.com"),
        "/v1/records/put",
        &put_body("decisions/deferred.md", &good_record(), "session-pull"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    let fetches = std::fs::read_to_string(&fetch_log).unwrap_or_default();
    let remote_head = git(&bare, &["rev-parse", "main"])?;
    let local_head = git(&tree, &["rev-parse", "HEAD"])?;
    let dirt = git(&tree, &["status", "--porcelain", "--untracked-files=all"])?;
    remove_fixture(&tree)?;

    assert!(
        fetches.lines().count() >= 1,
        "no fetch was held, so this test checks nothing: {status} {body}\n{logged}"
    );
    assert_eq!(status, 503, "unexpected body: {body}");
    assert_eq!(
        retry_after.as_deref(),
        Some("30"),
        "unexpected body: {body}"
    );
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.starts_with("the write's fetch was stopped")
                && error.contains("timed out")),
        "the answer does not say the write's fetch was stopped: {body}"
    );
    assert_eq!(remote_head, start, "the remote's main moved");
    assert_eq!(local_head, local_start, "the clone moved");
    assert_eq!(dirt, "", "the deferred write left the clone dirty");
    assert_eq!(
        lines_starting(
            &logged,
            "write deferred: /v1/records/put 503 the remote failed "
        )
        .len(),
        1,
        "the deferral is not one write deferred: line an alert matches: {logged}"
    );
    assert!(
        lines_starting(&logged, "write failed: ").is_empty(),
        "a deferred write was logged as failed: {logged}"
    );
    Ok(())
}
