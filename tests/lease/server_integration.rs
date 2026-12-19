//! The server's lease: one holder across copies, checked before each push and the marker, and
//! given back when the server stops.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, ensure, Context as _, Result};
use chrono::{Duration, Utc};
use ctx_memory::lease::Lease;
use serde_json::{json, Value};

use crate::fixtures::{frozen, reads, Cloud, BUCKET};
use crate::support;
use crate::support::{
    binary, cited_record, fetch_window, fixture_clone, remove_fixture, wait_for_path, Server,
};

#[test]
fn a_write_is_refused_while_another_copy_holds_the_server_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-server-refused")?;
    fetch_window(&tree)?;
    let holder = Lease::acquire(BUCKET, "server", "server@old-copy")?;
    let carried = cloud.environment();
    let environment: Vec<(&str, &str)> = carried
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    let server = Server::start_with_env(&tree, &[], &environment)?;
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
    )?;
    drop(server);

    let listing = support::git(
        &support::remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    holder.check()?;
    remove_fixture(&tree)?;
    assert_eq!(reply.status, 503, "unexpected body: {}", reply.body);
    assert!(
        reply.body.to_string().contains("server@old-copy"),
        "the refusal does not name the holder: {}",
        reply.body
    );
    assert!(
        !listing.lines().any(|name| name == "decisions/cadence.md"),
        "the refused write reached the remote: {listing}"
    );
    Ok(())
}

#[test]
fn the_server_takes_the_lease_once_and_keeps_it() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-server-holds")?;
    fetch_window(&tree)?;
    let carried = cloud.environment();
    let environment: Vec<(&str, &str)> = carried
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    let server = Server::start_with_env(&tree, &[], &environment)?;
    let first = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
    )?;
    let second = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &json!({ "path": "decisions/cadence-two.md", "content": cited_record(), "session": "s" }),
    )?;
    drop(server);

    let (_, held) = cloud.held_by("server")?;
    let writes = cloud.storage.writes()?;
    remove_fixture(&tree)?;
    assert_eq!(first.status, 200, "unexpected body: {}", first.body);
    assert_eq!(second.status, 200, "unexpected body: {}", second.body);
    // One acquisition, kept: the first write creates the object, and every later one renews
    // it, replacing exactly the generation the write before it made, under the same holder. A
    // renewal falls due every 30 seconds, so a run that outlasts one shows one; a second
    // acquisition would create the object again or carry another holder.
    assert!(!writes.is_empty(), "the server never took the lease");
    let preconditions: Vec<&str> = writes
        .iter()
        .map(|write| write.parameter("ifGenerationMatch").unwrap_or_default())
        .collect();
    let chained: Vec<String> = (0..writes.len()).map(|n| n.to_string()).collect();
    assert_eq!(
        preconditions, chained,
        "the server took the lease more than once: {writes:?}"
    );
    let mut holders = Vec::new();
    for write in &writes {
        let body: Value = serde_json::from_str(&write.body)?;
        holders.push(
            body.get("holder")
                .and_then(Value::as_str)
                .map(str::to_owned),
        );
    }
    holders.dedup();
    assert_eq!(holders.len(), 1, "the lease changed holders: {writes:?}");
    assert!(
        held.get("holder")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .starts_with("server@"),
        "the lease is not held by the server: {held}"
    );
    Ok(())
}

/// Makes the server's next pull announce itself and wait: it runs this instead of
/// `git-upload-pack`, touches the first path once the pull has begun, and goes on only once
/// the second exists. Returns both paths.
fn hold_the_pull(tree: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = tree.parent().context("the fixture has a root")?;
    let pulling = root.join("pulling");
    let resume = root.join("resume");
    let wrapper = root.join("upload-pack");
    support::write_executable(
        &wrapper,
        &format!(
            "#!/bin/sh\ntouch '{}'\nwhile [ ! -e '{}' ]; do sleep 0.1; done\nexec git-upload-pack \"$@\"\n",
            pulling.display(),
            resume.display()
        ),
    )?;
    let wrapper_text = wrapper.to_str().context("wrapper path is not UTF-8")?;
    support::git(tree, &["config", "remote.origin.uploadpack", wrapper_text])?;
    Ok((pulling, resume))
}

/// The lease lets another copy take over 30 seconds after the last check this copy passed,
/// and a write can spend longer than that between its first check and its push. So the
/// writer checks again right before it pushes: a copy whose lease was taken over while it
/// pulled publishes nothing and leaves its clone as it found it.
#[test]
fn a_write_that_loses_its_lease_before_the_push_publishes_nothing() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-server-lost")?;
    fetch_window(&tree)?;
    let (pulling, resume) = hold_the_pull(&tree)?;
    let carried = cloud.environment();
    let environment: Vec<(&str, &str)> = carried
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    // No follow pass may pull while the write does: it would wait on the wrapper too.
    let server = Server::start_with_env(&tree, &["--pull-interval", "3600"], &environment)?;
    let taking_over = std::thread::spawn(move || -> Result<Lease> {
        wait_for_path(&pulling, "the write's pull")?;
        let takeover = Lease::acquire_with(
            BUCKET,
            "server",
            "server@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        );
        std::fs::write(&resume, "")?;
        takeover
    });
    let reply = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
    )?;
    // A copy whose check failed gives its handle up but never deletes the object: when the
    // check failed by age, the object is still this copy's, and deleting it would let the
    // next copy start at once, while a push of this copy's may still be in flight.
    let deleted = cloud.storage.deletes()?;
    drop(server);
    let takeover = taking_over
        .join()
        .map_err(|_| anyhow!("the takeover thread panicked"))?;
    let listing = support::git(
        &support::remote_of(&tree)?,
        &["ls-tree", "-r", "--name-only", "main"],
    )?;
    let status = support::git(&tree, &["status", "--porcelain"])?;
    remove_fixture(&tree)?;

    takeover?.check()?;
    assert!(
        deleted.is_empty(),
        "the copy that failed its check deleted the lease object: {deleted:?}"
    );
    assert_eq!(reply.status, 503, "unexpected body: {}", reply.body);
    assert!(
        !listing.lines().any(|name| name == "decisions/cadence.md"),
        "a write that lost its lease reached the remote: {listing}"
    );
    assert_eq!(status, "", "the write left the clone dirty");
    Ok(())
}

/// The marker is on the share every copy reads, and only the lease holder may move it. The
/// marker endpoint checked the lease and only then waited for the tree, which a write holds
/// for as long as git takes: by the time it moved the marker, another copy could have taken
/// the lease over and started writing.
#[test]
fn a_marker_advance_checks_the_lease_after_it_waits_for_the_tree() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-marker-wait")?;
    let window = fetch_window(&tree)?;
    let (pulling, resume) = hold_the_pull(&tree)?;
    let carried = cloud.environment();
    let environment: Vec<(&str, &str)> = carried
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    let server = Server::start_with_env(&tree, &["--pull-interval", "3600"], &environment)?;
    let (advanced, takeover) = std::thread::scope(|scope| -> Result<_> {
        let writing = scope.spawn(|| {
            server.post_as(
                "ada@example.com",
                "/v1/records/put",
                &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
            )
        });
        wait_for_path(&pulling, "the write's pull")?;
        let before = reads(&cloud.storage)?;
        let advancing = scope.spawn(|| {
            server.post_as(
                "ada@example.com",
                "/v1/marker/advance",
                &json!({ "window": window, "session": "s" }),
            )
        });
        // Give the advance time to reach the tree. An advance that checks the lease before it
        // waits reads the lease object now, while this copy still holds it.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while reads(&cloud.storage)? == before && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let takeover = Lease::acquire_with(
            BUCKET,
            "server",
            "server@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        );
        std::fs::write(&resume, "")?;
        writing
            .join()
            .map_err(|_| anyhow!("the writing thread panicked"))??;
        let advanced = advancing
            .join()
            .map_err(|_| anyhow!("the advancing thread panicked"))??;
        Ok((advanced, takeover))
    })?;
    drop(server);
    let marker = tree
        .parent()
        .context("the fixture has a root")?
        .join("data/marker.json");
    let moved = marker.exists();
    remove_fixture(&tree)?;

    takeover?.check()?;
    assert_eq!(advanced.status, 503, "unexpected body: {}", advanced.body);
    assert!(!moved, "a copy that had lost the lease moved the marker");
    Ok(())
}

#[test]
fn a_stopped_server_frees_its_lease_at_once() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-server-stop")?;
    fetch_window(&tree)?;
    let carried = cloud.environment();
    let environment: Vec<(&str, &str)> = carried
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect();

    let mut server = Server::start_with_env(&tree, &[], &environment)?;
    let put = server.post_as(
        "ada@example.com",
        "/v1/records/put",
        &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
    )?;
    // A Cloud Run rollout stops the old copy with SIGTERM. The copy that takes its place
    // must be able to write at once, not after the takeover window.
    server.terminate()?;

    let object = cloud.storage.object("server")?;
    let next = Lease::acquire(BUCKET, "server", "server@new-copy");
    remove_fixture(&tree)?;
    assert_eq!(put.status, 200, "unexpected body: {}", put.body);
    assert!(
        object.is_none(),
        "the stopped server kept its lease: {object:?}"
    );
    drop(next.context("the copy that replaces it waited for the takeover window")?);
    Ok(())
}

/// A renewal Cloud Storage refuses says so in one line. Once another copy takes the server's
/// lease over, the next renewal is answered `412` with Cloud Storage's JSON broken over lines,
/// and the line the renewal wrote quoted it as it came (round-5 review of d9cb9f7, N5-1): on
/// Cloud Run the takeover, the line an operator most needs, became a run of log entries, none
/// after the first in a form anyone matches.
#[test]
fn a_refused_renewal_says_so_in_one_line() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-renewal-one-line")?;
    fetch_window(&tree)?;
    let log = tree
        .parent()
        .context("the fixture has a root")?
        .join("serve.log");
    let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
    // No follow pass runs during the test, so the renewal is the only thing that can log.
    let mut command = binary();
    command
        .args([
            "--memory",
            tree_text,
            "serve",
            "--tailnet-listen",
            "127.0.0.1:0",
            "--pull-interval",
            "3600",
        ])
        .envs(support::tree_env(&tree)?)
        .envs(cloud.environment());
    let mut child = support::ServerChild::spawn(
        &mut command,
        support::supervisor::Output::Piped,
        support::supervisor::Output::File(std::fs::File::create(&log)?),
    )?;
    let outcome = (|| -> Result<(u16, String)> {
        let stdout = child.stdout.take().context("ctx serve has no stdout")?;
        let lines = support::read_lines(stdout);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let tailnet = loop {
            let line = lines
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .context("ctx serve stopped or timed out before it listened")?;
            if let Some(address) = line.strip_prefix("tailnet-listen ") {
                break address.to_owned();
            }
        };
        // The first write takes the lease.
        let put = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(300))
            .build()?
            .post(format!("http://{tailnet}/v1/records/put"))
            .header("Tailscale-User-Login", "ada@example.com")
            .json(&json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }))
            .send()?
            .status()
            .as_u16();
        // Another copy takes it over, as one may once two minutes pass with no renewal; the
        // server's next renewal, due within 30 seconds, is refused.
        let takeover = Lease::acquire_with(
            BUCKET,
            "server",
            "server@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        )?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while !std::fs::read_to_string(&log)?.contains("renewing the server lease") {
            if std::time::Instant::now() > deadline {
                bail!("the server never said its renewal was refused");
            }
            std::thread::sleep(std::time::Duration::from_millis(200));
        }
        // The line is written in pieces; give the rest of it time to land.
        std::thread::sleep(std::time::Duration::from_secs(2));
        takeover.check()?;
        Ok((put, std::fs::read_to_string(&log)?))
    })();
    child.force_stop().context("force-stopping ctx serve")?;
    remove_fixture(&tree)?;

    let (put, logged) = outcome?;
    assert_eq!(put, 200, "the write that takes the lease failed: {logged}");
    assert!(
        logged.lines().any(|line| {
            line.starts_with("renewing the server lease: ") && line.contains("taken over")
        }),
        "the refused renewal does not say the lease was taken over: {logged}"
    );
    let stray: Vec<&str> = logged
        .lines()
        .filter(|line| !line.starts_with("renewing the server lease: "))
        .collect();
    assert!(
        stray.is_empty(),
        "a refused renewal broke its line: {stray:?}\n{logged}"
    );
    Ok(())
}

/// A `ctx serve` with the lease environment whose standard error goes to a file, as Cloud
/// Logging collects it.
struct Logged {
    child: support::ServerChild,
    tailnet: String,
    log: PathBuf,
    client: reqwest::blocking::Client,
    /// The request log on standard output, read for the life of the server so it never writes
    /// into a pipe nobody reads.
    _stdout: std::sync::mpsc::Receiver<String>,
}

/// One answer: its status, its `Retry-After` header when it has one, and its body.
struct Answer {
    status: u16,
    retry_after: Option<String>,
    body: Value,
}

impl Logged {
    fn start(tree: &Path, extra: &[&str], cloud: &Cloud) -> Result<Self> {
        let log = tree
            .parent()
            .context("the fixture has a root")?
            .join("serve.log");
        let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
        let mut command = binary();
        command
            .args([
                "--memory",
                tree_text,
                "serve",
                "--tailnet-listen",
                "127.0.0.1:0",
            ])
            .args(extra)
            .envs(support::tree_env(tree)?)
            .envs(cloud.environment());
        let mut child = support::ServerChild::spawn(
            &mut command,
            support::supervisor::Output::Piped,
            support::supervisor::Output::File(std::fs::File::create(&log)?),
        )?;
        let stdout = child.stdout.take().context("ctx serve has no stdout")?;
        let lines = support::read_lines(stdout);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
        let tailnet = loop {
            let line = lines
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .context("ctx serve stopped or timed out before it listened")?;
            if let Some(address) = line.strip_prefix("tailnet-listen ") {
                break address.trim().to_owned();
            }
        };
        Ok(Self {
            child,
            tailnet,
            log,
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(300))
                .build()?,
            _stdout: lines,
        })
    }

    fn post(&self, path: &str, body: &Value) -> Result<Answer> {
        let response = self
            .client
            .post(format!("http://{}{path}", self.tailnet))
            .header("Tailscale-User-Login", "ada@example.com")
            .json(body)
            .send()?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        Ok(Answer {
            status,
            retry_after,
            body: response.json()?,
        })
    }

    /// The status `/v1/ready` answers now.
    fn ready(&self) -> Result<u16> {
        let response = self
            .client
            .get(format!("http://{}/v1/ready", self.tailnet))
            .send()?;
        Ok(response.status().as_u16())
    }

    /// Waits until `/v1/ready` answers `200`: the index build this copy started is over.
    fn wait_until_ready(&self) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let status = self.ready()?;
            if status == 200 {
                return Ok(());
            }
            ensure!(
                std::time::Instant::now() < deadline,
                "/v1/ready still answered {status} after 120 s"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    /// Stops the server and returns what it wrote on standard error.
    fn stop_and_read_log(mut self) -> Result<String> {
        self.child
            .force_stop()
            .context("force-stopping ctx serve")?;
        Ok(std::fs::read_to_string(&self.log)?)
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        if let Err(error) = self.child.force_stop() {
            eprintln!("cannot force-stop logged ctx serve: {error}");
        }
    }
}

/// A rollout starts the new copy before the old one has given the write lease up: on Cloud Run
/// the old copy's container may be stopped before it frees the lease, which the new copy then
/// waits out for up to 120 seconds. Each write it refused there printed `write failed:`, and
/// the alert that matches that line paged at every deploy. A copy in its first minutes that
/// finds another copy holding the lease defers the write instead: `503` with `Retry-After`,
/// the seconds until it may take the lease over, and one `write deferred:` line, for a record
/// write and a marker advance alike.
#[test]
fn a_new_copy_defers_a_write_while_the_copy_it_replaces_holds_the_lease() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-handover-deferred")?;
    let window = fetch_window(&tree)?;
    let holder = Lease::acquire(BUCKET, "server", "server@old-copy")?;
    let outcome = (|| -> Result<(Answer, Answer, String)> {
        let server = Logged::start(&tree, &["--pull-interval", "3600"], &cloud)?;
        let put = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
        )?;
        let advance = server.post(
            "/v1/marker/advance",
            &json!({ "window": window, "session": "s" }),
        )?;
        Ok((put, advance, server.stop_and_read_log()?))
    })();
    let held = holder.check();
    remove_fixture(&tree)?;

    let (put, advance, logged) = outcome?;
    held?;
    for (route, answer) in [("/v1/records/put", &put), ("/v1/marker/advance", &advance)] {
        assert_eq!(answer.status, 503, "{route}: {}", answer.body);
        assert!(
            answer.body.to_string().contains("server@old-copy"),
            "{route}: the answer does not name the holder: {}",
            answer.body
        );
        let pause: u64 = answer
            .retry_after
            .as_deref()
            .with_context(|| format!("{route} was answered with no Retry-After: {logged}"))?
            .parse()?;
        assert!(
            (1..=120).contains(&pause),
            "{route}: Retry-After is not the seconds until a takeover: {pause}"
        );
        assert!(
            logged
                .lines()
                .any(|line| line.starts_with(&format!("write deferred: {route} 503 "))),
            "{route} logged no write deferred: line: {logged}"
        );
    }
    assert!(
        !logged
            .lines()
            .any(|line| line.starts_with("write failed: ")),
        "a handover was logged as a failed write: {logged}"
    );
    Ok(())
}

/// Past its first minutes, a copy that finds another copy holding the lease is one of two live
/// writers, which is a fault: the write fails as it always did, `503` with no `Retry-After`
/// and a `write failed:` line for the alert.
#[test]
fn a_copy_past_its_handover_fails_a_write_another_copy_holds_the_lease_for() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-handover-over")?;
    fetch_window(&tree)?;
    let holder = Lease::acquire(BUCKET, "server", "server@old-copy")?;
    let outcome = (|| -> Result<(Answer, String)> {
        let server = Logged::start(
            &tree,
            &["--pull-interval", "3600", "--handover", "0"],
            &cloud,
        )?;
        let put = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
        )?;
        Ok((put, server.stop_and_read_log()?))
    })();
    let held = holder.check();
    remove_fixture(&tree)?;

    let (put, logged) = outcome?;
    held?;
    assert_eq!(put.status, 503, "{}", put.body);
    assert_eq!(put.retry_after, None, "a fault was answered as a handover");
    assert!(
        logged
            .lines()
            .any(|line| line.starts_with("write failed: /v1/records/put 503 ")),
        "no write failed: line: {logged}"
    );
    assert!(
        !logged
            .lines()
            .any(|line| line.starts_with("write deferred: ")),
        "a fault was logged as a handover: {logged}"
    );
    Ok(())
}

/// Empties the state directory of `tree`'s server, as a container starts with one empty, so the
/// server rebuilds its record index from the share, and returns the path of that index's store.
fn empty_state(tree: &Path) -> Result<PathBuf> {
    let paths = support::ctx_local(tree, &["--json", "state", "path"])?;
    ensure!(
        paths.exit_code == 0,
        "ctx state path failed: {}",
        paths.stderr
    );
    let paths: Value = serde_json::from_str(&paths.stdout)?;
    let state = paths
        .pointer("/data/state_dir")
        .and_then(Value::as_str)
        .context("ctx state path named no state_dir")?;
    let store = paths
        .pointer("/data/store")
        .and_then(Value::as_str)
        .context("ctx state path named no store")?;
    std::fs::remove_dir_all(state)?;
    std::fs::create_dir_all(state)?;
    Ok(PathBuf::from(store))
}

/// The `--handover` of [`a_copy_whose_build_outlasts_its_handover_still_defers_a_write`].
const SHORT_HANDOVER: &str = "5";

/// How long that test holds its copy's index build: longer than [`SHORT_HANDOVER`], so a
/// handover counted from when the listeners open is over before the build ends.
const BUILD_HELD: std::time::Duration = std::time::Duration::from_secs(10);

/// A copy's handover starts when its record index build ends, not when its listeners open. A
/// startup probe on `/v1/ready` holds a rollout's traffic until the build is over, so that is
/// when a copy meets its first write: in production the build ended 7 to 13 minutes after the
/// start, and on one start a handover counted from the bind was over before the build ended.
/// Here the copy binds at once (`--index-wait 0`) and its build is held past its `--handover`:
/// the build's last step, its copy into the store, waits for the store's write lock rather than
/// fail. A write sent once `/v1/ready` answers `200` still finds the old copy's lease and is
/// deferred: `503` with `Retry-After`, and a `write deferred:` line.
#[test]
fn a_copy_whose_build_outlasts_its_handover_still_defers_a_write() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-handover-after-build")?;
    fetch_window(&tree)?;
    let store = empty_state(&tree)?;
    let holder = Lease::acquire(BUCKET, "server", "server@old-copy")?;
    let outcome = (|| -> Result<(u16, Answer, String)> {
        let build = rusqlite::Connection::open(&store)?;
        build.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")?;
        let server = Logged::start(
            &tree,
            &[
                "--pull-interval",
                "3600",
                "--index-wait",
                "0",
                "--handover",
                SHORT_HANDOVER,
            ],
            &cloud,
        )?;
        std::thread::sleep(BUILD_HELD);
        let held = server.ready()?;
        build.execute_batch("ROLLBACK")?;
        drop(build);
        server.wait_until_ready()?;
        let put = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
        )?;
        Ok((held, put, server.stop_and_read_log()?))
    })();
    let lease = holder.check();
    remove_fixture(&tree)?;

    let (held, put, logged) = outcome?;
    lease?;
    assert_eq!(
        held, 503,
        "the build was over before the handover counted from the bind: {logged}"
    );
    assert_eq!(put.status, 503, "{}", put.body);
    let pause: u64 = put
        .retry_after
        .as_deref()
        .with_context(|| {
            format!(
                "the write was answered with no Retry-After: {}\n{logged}",
                put.body
            )
        })?
        .parse()?;
    assert!(
        (1..=120).contains(&pause),
        "Retry-After is not the seconds until a takeover: {pause}"
    );
    assert!(
        logged
            .lines()
            .any(|line| line.starts_with("write deferred: /v1/records/put 503 ")),
        "no write deferred: line: {logged}"
    );
    assert!(
        !logged
            .lines()
            .any(|line| line.starts_with("write failed: ")),
        "a handover was logged as a failed write: {logged}"
    );
    Ok(())
}

/// A copy that has held the lease and lost it to a takeover is one of two live writers when
/// it meets the new holder, even inside its handover: the write fails, `503` with no
/// `Retry-After` and a `write failed:` line, and nothing is deferred.
#[test]
fn a_copy_that_held_the_lease_never_defers_a_write() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let cloud = Cloud::start()?;
    let tree = fixture_clone("lease-handover-taken")?;
    fetch_window(&tree)?;
    let outcome = (|| -> Result<(Answer, Answer, Answer, String, Lease)> {
        let server = Logged::start(&tree, &["--pull-interval", "3600"], &cloud)?;
        let first = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence.md", "content": cited_record(), "session": "s" }),
        )?;
        let takeover = Lease::acquire_with(
            BUCKET,
            "server",
            "server@takeover",
            frozen(Utc::now() + Duration::seconds(121)),
        )?;
        // The first write after the takeover finds its own lease gone; the next one meets the
        // copy that took it over.
        let lost = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence-two.md", "content": cited_record(), "session": "s" }),
        )?;
        let met = server.post(
            "/v1/records/put",
            &json!({ "path": "decisions/cadence-three.md", "content": cited_record(), "session": "s" }),
        )?;
        Ok((first, lost, met, server.stop_and_read_log()?, takeover))
    })();
    remove_fixture(&tree)?;

    let (first, lost, met, logged, takeover) = outcome?;
    takeover.check()?;
    assert_eq!(first.status, 200, "{}", first.body);
    for answer in [&lost, &met] {
        assert_eq!(answer.status, 503, "{}", answer.body);
        assert_eq!(
            answer.retry_after, None,
            "a fault was answered as a handover"
        );
    }
    assert!(
        met.body.to_string().contains("server@takeover"),
        "the second refusal did not meet the new holder: {}",
        met.body
    );
    assert!(
        !logged
            .lines()
            .any(|line| line.starts_with("write deferred: ")),
        "a copy that held the lease deferred a write: {logged}"
    );
    assert_eq!(
        logged
            .lines()
            .filter(|line| line.starts_with("write failed: /v1/records/put 503 "))
            .count(),
        2,
        "{logged}"
    );
    Ok(())
}
