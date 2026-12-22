//! A write whose first pull is stopped at git's time limit for a call to the remote,
//! `git::NETWORK_TIMEOUT`. The write has written nothing yet, here or on the remote, so it is
//! deferred to the client as a push the remote did not take is
//! (`stopped_push::a_push_stopped_before_it_landed_is_deferred_and_put_back`), once the retry
//! window leaves no room to make the pull again.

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
