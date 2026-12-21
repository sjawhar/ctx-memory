//! A push stopped at its time limit, `git::NETWORK_TIMEOUT`: after it the server asks the remote
//! whether the commit landed. A commit the remote holds is a write that happened
//! (`clone_and_follow::write_recovery::a_push_stopped_after_it_landed_is_reported_committed`); a
//! commit it does not hold is a write that may land when it is made again, made again inside the
//! write or deferred to the client; a remote that cannot be asked leaves the outcome unknown, which
//! the client must not send again.

use anyhow::{Context as _, Result};
use serde_json::Value;

use crate::fixtures::{good_record, install_hook, put_body};
use crate::logging::Logged;
use crate::support::{fetch_window, fixture_clone, git, remote_of, remove_fixture};

/// A `pre-receive` hook that records each push it is asked to take, one line in `stalled` in
/// the remote's git directory, then holds it open far past the server's time limit, after
/// touching `flag` when there is one. The push's process group is killed at the limit, the hook
/// with it, so no push it holds lands.
fn stall_every_push(bare: &std::path::Path, flag: Option<&std::path::Path>) -> Result<()> {
    let touch = flag.map_or_else(String::new, |flag| format!("touch '{}'\n", flag.display()));
    install_hook(
        bare,
        "pre-receive",
        &format!("#!/bin/sh\necho stalled >> \"$GIT_DIR/stalled\"\n{touch}sleep 120\n"),
    )
}

/// How many pushes [`stall_every_push`] held.
fn stalled(bare: &std::path::Path) -> Result<usize> {
    match std::fs::read_to_string(bare.join("stalled")) {
        Ok(lines) => Ok(lines.lines().count()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(error) => Err(error.into()),
    }
}

/// The lines of `logged` that start with `prefix`.
fn lines_starting<'log>(logged: &'log str, prefix: &str) -> Vec<&'log str> {
    logged
        .lines()
        .filter(|line| line.starts_with(prefix))
        .collect()
}

/// A push stopped at its time limit, after which the remote does not hold the commit, published
/// nothing, so the same write sent again is applied once at most. It was answered `500`, which
/// the client does not send again. Now the write is put back and deferred as a push the remote
/// failed is: `503` with `Retry-After`, which the client sends again on its own, and a `write
/// deferred:` line, which an alert matches as it does for a remote that fails every push.
#[test]
fn a_push_stopped_before_it_landed_is_deferred_and_put_back() -> Result<()> {
    let tree = fixture_clone("write-push-stopped-unlanded")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    stall_every_push(&bare, None)?;
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let (status, retry_after, body) = server.post_answer(
        Some("ada@example.com"),
        "/v1/records/put",
        &put_body("decisions/deferred.md", &good_record(), "session-stopped"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    let remote_head = git(&bare, &["rev-parse", "main"])?;
    let listing = git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    let held = stalled(&bare)?;
    let local_head = git(&tree, &["rev-parse", "HEAD"])?;
    let dirt = git(&tree, &["status", "--porcelain", "--untracked-files=all"])?;
    remove_fixture(&tree)?;

    assert!(
        held >= 1,
        "no push reached the remote, so this test checks nothing: {status} {body}\n{logged}"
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
            .is_some_and(|error| error.contains("timed out")),
        "the answer does not say the push timed out: {body}"
    );
    assert_eq!(remote_head, start, "the remote's main moved");
    assert!(
        !listing.lines().any(|name| name == "decisions/deferred.md"),
        "the remote holds a write its caller was told to send again: {listing}"
    );
    assert_eq!(
        local_head, start,
        "the clone is not back on the start commit"
    );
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

/// A push stopped at its time limit may have landed, and when the look at the remote after it
/// fails too, nobody can say whether it did. A client that sent such a write again could apply
/// it twice, so it is not deferred: `503` with no `Retry-After`, which the client does not send
/// again, saying the outcome is unknown, and a `write failed:` line, which pages.
#[test]
fn a_push_stopped_whose_remote_cannot_be_read_is_unknown_and_not_deferred() -> Result<()> {
    let tree = fixture_clone("write-push-stopped-unread")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let start = git(&bare, &["rev-parse", "main"])?;
    // The write's own pull reaches the remote; once the push has reached the hook, no fetch does.
    let unreachable = root.join("unreachable");
    stall_every_push(&bare, Some(&unreachable))?;
    let wrapper = root.join("upload-pack");
    crate::support::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\n\
             if [ -e '{}' ]; then echo 'the remote is unreachable' >&2; exit 1; fi\n\
             exec git-upload-pack \"$@\"\n",
            unreachable.display()
        ),
    )?;
    let wrapper_text = wrapper
        .to_str()
        .context("wrapper path is not valid UTF-8")?;
    git(&tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let (status, retry_after, body) = server.post_answer(
        Some("ada@example.com"),
        "/v1/records/put",
        &put_body("decisions/unpushed.md", &good_record(), "session-unknown"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    let remote_head = git(&bare, &["rev-parse", "main"])?;
    let held = stalled(&bare)?;
    remove_fixture(&tree)?;

    assert_eq!(
        held, 1,
        "the push did not reach the remote exactly once: {status} {body}\n{logged}"
    );
    assert_eq!(status, 503, "unexpected body: {body}");
    assert_eq!(
        retry_after, None,
        "an unknown outcome was deferred, which a client sends again: {body}"
    );
    assert!(
        body.get("error")
            .and_then(Value::as_str)
            .is_some_and(|error| error.contains("the write's outcome is unknown")),
        "the answer does not say the outcome is unknown: {body}"
    );
    assert_eq!(remote_head, start, "the remote's main moved");
    assert_eq!(
        lines_starting(&logged, "write failed: /v1/records/put 503 ").len(),
        1,
        "an unknown outcome is not one write failed: line: {logged}"
    );
    assert!(
        lines_starting(&logged, "write deferred: ").is_empty(),
        "an unknown outcome was deferred: {logged}"
    );
    Ok(())
}
