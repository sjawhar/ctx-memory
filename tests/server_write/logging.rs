//! The server's log lines: `write failed:`, `write stale:`, the follow heartbeat, a failed
//! follow pass, and the request log.

use std::net::SocketAddr;
use std::path::Path;
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde_json::{json, Value};

use crate::fixtures::{
    broken_zeppelin_record, good_record, install_hook, put_body, refuse_every_push, within,
};
use crate::support;
use crate::support::{fetch_window, fixture_clone, remote_of, remove_fixture};

/// A `ctx serve` whose standard error goes to a file, as Cloud Logging collects it.
pub(super) struct Logged {
    child: support::ServerChild,
    tailnet: SocketAddr,
    client: reqwest::blocking::Client,
    /// What the server prints on standard output after its listener line.
    stdout: Receiver<String>,
}

impl Logged {
    pub(super) fn start(tree: &Path, extra: &[&str], log: &Path) -> Result<Self> {
        let tree_text = tree.to_str().context("tree path is not valid UTF-8")?;
        let mut command = support::binary();
        command
            .args([
                "--memory",
                tree_text,
                "serve",
                "--tailnet-listen",
                "127.0.0.1:0",
            ])
            .args(extra)
            .envs(support::tree_env(tree)?);
        let mut child = support::ServerChild::spawn(
            &mut command,
            support::supervisor::Output::Piped,
            support::supervisor::Output::File(std::fs::File::create(log)?),
        )?;
        let stdout = support::read_lines(child.stdout.take().context("ctx serve has no stdout")?);
        let deadline = Instant::now() + Duration::from_secs(300);
        let tailnet = loop {
            let line = stdout
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .context("ctx serve stopped or timed out before it listened")?;
            if let Some(address) = line.strip_prefix("tailnet-listen ") {
                break address.parse()?;
            }
        };
        Ok(Self {
            child,
            tailnet,
            client: reqwest::blocking::Client::builder()
                .timeout(std::time::Duration::from_secs(300))
                .build()?,
            stdout,
        })
    }

    /// The next line of the request log, as the server writes it, waiting up to a minute.
    fn next_line(&self) -> Result<Value> {
        let line = self
            .stdout
            .recv_timeout(Duration::from_secs(60))
            .context("the server logged no request")?;
        serde_json::from_str(&line).with_context(|| format!("{line:?}"))
    }

    /// Stops the server, then returns every line of its request log: all of them, so a line too
    /// many fails a test as a line too few does.
    fn stop_and_read_request_log(&mut self) -> Result<Vec<Value>> {
        self.stop();
        // The pipe closes when the server exits, which ends the thread that reads it.
        self.stdout
            .iter()
            .map(|line| serde_json::from_str(&line).with_context(|| format!("{line:?}")))
            .collect()
    }

    fn stop(&mut self) {
        self.child.stop_after(Duration::from_secs(60));
    }

    /// Posts `body` to `path`, signed in as `user` when there is one, and returns the status.
    fn post(&self, user: Option<&str>, path: &str, body: &Value) -> Result<u16> {
        Ok(self.send(user, path, body)?.status().as_u16())
    }

    /// Posts as [`Logged::post`] does, and returns the status and the answer.
    fn post_reply(&self, user: Option<&str>, path: &str, body: &Value) -> Result<(u16, Value)> {
        let response = self.send(user, path, body)?;
        Ok((response.status().as_u16(), response.json()?))
    }

    /// Posts as [`Logged::post`] does, and returns the status, the `Retry-After` header when
    /// the answer has one, and the answer.
    pub(super) fn post_answer(
        &self,
        user: Option<&str>,
        path: &str,
        body: &Value,
    ) -> Result<(u16, Option<String>, Value)> {
        let response = self.send(user, path, body)?;
        let status = response.status().as_u16();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()?;
        Ok((status, retry_after, response.json()?))
    }

    fn send(
        &self,
        user: Option<&str>,
        path: &str,
        body: &Value,
    ) -> Result<reqwest::blocking::Response> {
        let mut request = self
            .client
            .post(format!("http://{}{path}", self.tailnet))
            .json(body);
        if let Some(user) = user {
            request = request.header("Tailscale-User-Login", user);
        }
        Ok(request.send()?)
    }
}

impl Drop for Logged {
    fn drop(&mut self) {
        self.stop();
    }
}

/// A write that did not happen says so on standard error in one fixed form an alert matches,
/// `write failed: <route> <status> <reason>`, whatever route it came by and whatever stopped
/// it. Cloud Run's own request log never sees a write that arrives over the tailnet, and the
/// server's request log is not a form an alert matches, so this line is the alert's. The line
/// never carries what the write carried: no record text, no credential.
#[test]
fn every_write_that_fails_says_so_in_one_line_an_alert_matches() -> Result<()> {
    let tree = fixture_clone("log-write-failed")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let user = Some("ada@example.com");
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let statuses = [
        server.post(
            None,
            "/v1/records/put",
            &put_body("decisions/anonymous.md", &good_record(), "s"),
        )?,
        server.post(
            user,
            "/v1/records/put",
            &put_body(
                &format!("decisions/{token}.md"),
                &format!("{}\nThe key is {token}.\n", good_record()),
                &token,
            ),
        )?,
        server.post(
            user,
            "/v1/records/delete",
            &json!({ "path": "decisions/nothing-here.md", "session": "s" }),
        )?,
        server.post(
            user,
            "/v1/marker/advance",
            &json!({ "window": "no-such-window", "session": "s" }),
        )?,
    ];
    refuse_every_push(&bare)?;
    let unpushed = server.post(
        user,
        "/v1/records/put",
        &put_body("decisions/unpushed.md", &good_record(), "s"),
    )?;
    std::fs::remove_file(bare.join("hooks/pre-receive"))?;
    let stored = server.post(
        user,
        "/v1/records/put",
        &put_body("decisions/stored.md", &good_record(), "s"),
    )?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    remove_fixture(&tree)?;

    assert_eq!(statuses, [401, 422, 400, 400], "unexpected answers");
    assert_eq!(unpushed, 500, "the refused push was not a server failure");
    assert_eq!(stored, 200, "the last write did not land");
    let failures: Vec<&str> = logged
        .lines()
        .filter(|line| line.starts_with("write failed: "))
        .collect();
    let expected = [
        "write failed: /v1/records/put 401 ",
        "write failed: /v1/records/put 422 ",
        "write failed: /v1/records/delete 400 ",
        "write failed: /v1/marker/advance 400 ",
        "write failed: /v1/records/put 500 ",
    ];
    assert_eq!(
        failures.len(),
        expected.len(),
        "one line per failed write, none for the write that landed: {logged}"
    );
    for (line, prefix) in failures.iter().zip(expected) {
        assert!(
            line.starts_with(prefix),
            "{line:?} does not start {prefix:?}"
        );
        assert!(
            line.len() > prefix.len(),
            "{line:?} does not say why the write failed"
        );
    }
    assert!(
        !logged.contains(&token),
        "the log repeats a credential: {logged}"
    );
    assert!(
        !logged.contains("Keep the echo cadence"),
        "the log repeats a record's text: {logged}"
    );
    Ok(())
}

/// A guarded put whose record changed since its writer read it is no failure: the writer reads
/// the record again and writes again, as writers that share records do all the time. So it says
/// `write stale: <route> 409 <paths>`, naming the paths and nothing the write carried, and no
/// `write failed:` line, which an alert matches.
#[test]
fn a_stale_put_says_write_stale_and_not_write_failed() -> Result<()> {
    let tree = fixture_clone("log-write-stale")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let user = Some("ada@example.com");
    let guarded = |content: &str| json!({ "path": "decisions/stale.md", "content": content, "expect_sha256": "absent", "session": "s" });
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let created = server.post(user, "/v1/records/put", &guarded(&good_record()))?;
    let rewritten = good_record().replace("Keep the echo cadence", "Zeppelin cadence");
    let stale = server.post(user, "/v1/records/put", &guarded(&rewritten))?;
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    remove_fixture(&tree)?;

    assert_eq!((created, stale), (200, 409), "unexpected answers: {logged}");
    let writes: Vec<&str> = logged
        .lines()
        .filter(|line| line.starts_with("write "))
        .collect();
    assert_eq!(
        writes,
        ["write stale: /v1/records/put 409 decisions/stale.md"],
        "{logged}"
    );
    assert!(
        !logged.contains("Zeppelin"),
        "the log repeats a record's text: {logged}"
    );
    Ok(())
}

/// A refused write is one line of the request log too, with the codes of the findings that
/// refused it, the path it named and the caller who sent it, and never the record it carried:
/// no record text, no credential, wherever the caller put it. A path is one line of plain text
/// there, as in a `write failed:` line, whatever control characters the caller put in it.
#[test]
fn a_refused_put_logs_its_refusal_codes_and_never_its_record() -> Result<()> {
    let tree = fixture_clone("log-request-refused")?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let user = Some("ada@example.com");
    let mut server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let (gap, gap_reply) = server.post_reply(
        user,
        "/v1/records/put",
        &put_body("decisions/zeppelin.md", &broken_zeppelin_record(), "s"),
    )?;
    let (credential, credential_reply) = server.post_reply(
        user,
        "/v1/records/put",
        &put_body(
            &format!("decisions/{token}.md"),
            &format!("{}\nThe key is {token}.\n", good_record()),
            "s",
        ),
    )?;
    let forged = server.post(
        user,
        "/v1/records/put",
        &put_body("decisions/x\nforged\n\u{1b}[2J.md", &good_record(), "s"),
    )?;
    let logged = server.stop_and_read_request_log()?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!(
        [gap, credential, forged],
        [422, 422, 400],
        "unexpected answers"
    );
    let text = serde_json::to_string(&logged)?;
    for secret in [
        token.as_str(),
        "Zeppelin budget",
        "a-record-that-does-not-exist",
        "The stream confirmed the cadence",
        "Keep the echo cadence",
    ] {
        assert!(
            !text.contains(secret),
            "the request log holds {secret:?}: {text}"
        );
    }
    let [gap_line, credential_line, forged_line] = logged.as_slice() else {
        anyhow::bail!("not one line per request: {text}");
    };
    for (line, reply) in [(gap_line, &gap_reply), (credential_line, &credential_reply)] {
        let codes: Vec<Value> = reply
            .get("findings")
            .and_then(Value::as_array)
            .context("a 422 carries its findings")?
            .iter()
            .filter_map(|finding| finding.get("kind").cloned())
            .collect();
        assert!(!codes.is_empty(), "{reply}");
        assert_eq!(line.get("refusals"), Some(&json!(codes)), "{line}");
        assert_eq!(line.get("result"), Some(&json!("refused")), "{line}");
        assert_eq!(line.get("status"), Some(&json!(422)), "{line}");
        assert_eq!(line.get("command"), Some(&json!("record put")), "{line}");
        assert_eq!(
            line.get("caller"),
            Some(&json!("ada@example.com")),
            "{line}"
        );
        assert_eq!(line.get("door"), Some(&json!("tailnet")), "{line}");
    }
    assert_eq!(
        gap_line.get("path"),
        Some(&json!("decisions/zeppelin.md")),
        "{gap_line}"
    );
    assert_eq!(
        credential_line.get("path"),
        Some(&json!("decisions/[redacted].md")),
        "{credential_line}"
    );
    assert_eq!(
        forged_line.get("result"),
        Some(&json!("bad-request")),
        "{forged_line}"
    );
    assert!(forged_line.get("refusals").is_none(), "{forged_line}");
    assert_eq!(
        forged_line.get("path"),
        Some(&json!("decisions/x forged [2J.md")),
        "{forged_line}"
    );
    Ok(())
}

/// A batch put is one line of the request log, under the command a single put has, naming
/// each record it wrote in `paths`: one line of plain text each, with any credential taken out.
#[test]
fn a_batch_put_logs_each_record_it_names() -> Result<()> {
    let tree = fixture_clone("log-request-batch")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
    let user = Some("ada@example.com");
    let batch = |paths: &[&str]| {
        let records: Vec<Value> = paths
            .iter()
            .map(|path| json!({ "path": path, "content": good_record() }))
            .collect();
        json!({ "records": records, "session": "s" })
    };
    let mut server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let written = server.post(
        user,
        "/v1/records/put-batch",
        &batch(&["decisions/one.md", "decisions/two.md"]),
    )?;
    let leaky = format!("decisions/{token}.md");
    let refused = server.post(
        user,
        "/v1/records/put-batch",
        &batch(&["decisions/three.md", &leaky]),
    )?;
    let logged = server.stop_and_read_request_log()?;
    drop(server);
    remove_fixture(&tree)?;

    assert_eq!([written, refused], [200, 422], "unexpected answers");
    let text = serde_json::to_string(&logged)?;
    assert!(
        !text.contains(&token),
        "the request log holds the token: {text}"
    );
    let [written_line, refused_line] = logged.as_slice() else {
        anyhow::bail!("not one line per request: {text}");
    };
    for line in [written_line, refused_line] {
        assert_eq!(line.get("command"), Some(&json!("record put")), "{line}");
        assert!(line.get("path").is_none(), "{line}");
    }
    assert_eq!(
        written_line.get("paths"),
        Some(&json!(["decisions/one.md", "decisions/two.md"])),
        "{written_line}"
    );
    assert_eq!(
        refused_line.get("paths"),
        Some(&json!(["decisions/three.md", "decisions/[redacted].md"])),
        "{refused_line}"
    );
    assert_eq!(
        refused_line.get("refusals"),
        Some(&json!(["credential"])),
        "{refused_line}"
    );
    Ok(())
}

/// A caller that hangs up before its answer is ready still has its line, at the moment it hung
/// up: `unanswered`, with no status and no body, and everything the server had learned of it.
/// The write runs on, and when it fails its `write failed:` line still comes: hyper drops the
/// request, not the write, and an alert must not miss a failed write because nobody waited for
/// it.
///
/// The remote's hook holds the push until the test has hung up and read the line, so no
/// timing decides what is tested.
#[test]
fn a_caller_that_hangs_up_has_an_unanswered_line_and_its_failure_is_still_said() -> Result<()> {
    use std::io::Write as _;
    let tree = fixture_clone("log-request-hang-up")?;
    // The record cites the echo fixture's message, which a fetched window stores.
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let (reached, release) = (root.join("push-reached"), root.join("push-released"));
    install_hook(
        &remote_of(&tree)?,
        "pre-receive",
        &format!(
            "#!/bin/sh\ntouch '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 1200 ]; do \
             sleep 0.1; i=$((i + 1)); done\necho 'the remote refused this push' >&2\nexit 1\n",
            reached.display(),
            release.display()
        ),
    )?;
    let mut server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let body = put_body("decisions/patience.md", &good_record(), "s").to_string();
    let mut caller = std::net::TcpStream::connect(server.tailnet)?;
    write!(
        caller,
        "POST /v1/records/put HTTP/1.1\r\nHost: ctx\r\nTailscale-User-Login: ada@example.com\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let pushing = within(120, || Ok(reached.exists().then_some(())));
    // The caller hangs up while its write's push is held.
    caller.shutdown(std::net::Shutdown::Both)?;
    drop(caller);
    let line = server.next_line();
    std::fs::write(&release, "")?;
    let failed = within(120, || {
        Ok(std::fs::read_to_string(&log)?
            .lines()
            .any(|line| line.starts_with("write failed: /v1/records/put 500 "))
            .then_some(()))
    });
    let rest = server.stop_and_read_request_log()?;
    drop(server);
    let stderr = std::fs::read_to_string(&log)?;
    remove_fixture(&tree)?;

    pushing.context("the write never reached its push")?;
    let line = line?;
    for (field, value) in [
        ("result", json!("unanswered")),
        ("status", Value::Null),
        ("response_bytes", Value::Null),
        ("severity", json!("WARNING")),
        ("command", json!("record put")),
        ("caller", json!("ada@example.com")),
        ("path", json!("decisions/patience.md")),
    ] {
        assert_eq!(line.get(field), Some(&value), "{line}");
    }
    assert!(
        rest.is_empty(),
        "more than one line for the request: {rest:?}"
    );
    failed.with_context(|| format!("no write failed: line after the caller hung up: {stderr}"))?;
    Ok(())
}

/// A write whose caller hung up while it waited for the tree, and whose deadline passed meanwhile,
/// has its `unanswered` line at `WARNING`, at the moment the caller hung up; once it gets the
/// tree it does nothing and says so with `request dropped:` on standard error, never `write
/// failed:`. The first write holds the tree through a push the remote's hook holds until the
/// test has hung up the second caller and its deadline has passed.
#[test]
fn a_write_dropped_after_its_caller_hung_up_is_logged_unanswered_at_warning() -> Result<()> {
    use std::io::Write as _;
    let tree = fixture_clone("log-dropped-hang-up")?;
    fetch_window(&tree)?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let bare = remote_of(&tree)?;
    let (reached, release) = (root.join("push-reached"), root.join("push-released"));
    install_hook(
        &bare,
        "pre-receive",
        &format!(
            "#!/bin/sh\ntouch '{}'\ni=0\nwhile [ ! -e '{}' ] && [ $i -lt 1200 ]; do \
             sleep 0.1; i=$((i + 1)); done\nexit 0\n",
            reached.display(),
            release.display()
        ),
    )?;
    let mut server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let send = |path: &str, deadline: Option<u128>| -> Result<std::net::TcpStream> {
        let body = put_body(path, &good_record(), "s").to_string();
        let mut caller = std::net::TcpStream::connect(server.tailnet)?;
        let deadline = deadline.map_or_else(String::new, |at| format!("X-Ctx-Deadline: {at}\r\n"));
        write!(
            caller,
            "POST /v1/records/put HTTP/1.1\r\nHost: ctx\r\nTailscale-User-Login: ada@example.com\r\n\
             Content-Type: application/json\r\n{deadline}Content-Length: {}\r\n\r\n{body}",
            body.len()
        )?;
        Ok(caller)
    };
    // The first write holds the tree while its push is held. Both paths are ones the fixture's
    // seed page links, so neither write adds an orphan.
    let holder = send("decisions/slow.md", None)?;
    let pushing = within(120, || Ok(reached.exists().then_some(())));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let deadline = Duration::from_secs(2);
    let waiting = send("decisions/late.md", Some((now + deadline).as_millis()))?;
    // The second write waits for the tree; its caller hangs up, and its deadline passes.
    std::thread::sleep(Duration::from_millis(500));
    waiting.shutdown(std::net::Shutdown::Both)?;
    drop(waiting);
    let line = server.next_line();
    std::thread::sleep(deadline);
    std::fs::write(&release, "")?;
    let dropped = within(120, || {
        Ok(std::fs::read_to_string(&log)?
            .lines()
            .any(|line| line.starts_with("request dropped: /v1/records/put 504 "))
            .then_some(()))
    });
    let rest = server.stop_and_read_request_log()?;
    drop(holder);
    drop(server);
    let stderr = std::fs::read_to_string(&log)?;
    let listing = support::git(&bare, &["ls-tree", "-r", "--name-only", "main"])?;
    remove_fixture(&tree)?;

    pushing.context("the first write never reached its push")?;
    let line = line?;
    for (field, value) in [
        ("result", json!("unanswered")),
        ("status", Value::Null),
        ("severity", json!("WARNING")),
        ("command", json!("record put")),
        ("path", json!("decisions/late.md")),
    ] {
        assert_eq!(line.get(field), Some(&value), "{line}");
    }
    dropped.with_context(|| format!("no request dropped: line for the late write: {stderr}"))?;
    assert!(
        !stderr.lines().any(|line| line.starts_with("write failed:")),
        "{stderr}"
    );
    assert!(
        rest.iter()
            .all(|line| line.get("path") != Some(&json!("decisions/late.md"))),
        "more than one line for the dropped write: {rest:?}"
    );
    assert!(listing.contains("decisions/slow.md"), "{listing}");
    assert!(!listing.contains("decisions/late.md"), "{listing}");
    Ok(())
}

/// A caller's text cannot forge another line, or act on whoever reads the log. A refused path
/// is quoted in its `write failed:` line, so a path holding a newline and the heartbeat's
/// words, or an escape sequence, stays inside that one line, with its control characters
/// spaced out; and a caller that was not identified gets a fixed reason, never what it sent,
/// such as an identity token's key id (round-4 review of d5655fc, N4-4).
#[test]
fn a_callers_text_stays_inside_its_write_failed_line() -> Result<()> {
    let tree = fixture_clone("log-caller-text")?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let user = Some("ada@example.com");
    let server = Logged::start(&tree, &["--pull-interval", "3600"], &log)?;
    let statuses = [
        server.post(
            None,
            "/v1/records/put",
            &put_body("decisions/anonymous.md", &good_record(), "s"),
        )?,
        server.post(
            user,
            "/v1/records/put",
            &put_body("follow heartbeat: ok/AGENTS.md", &good_record(), "s"),
        )?,
        server.post(
            user,
            "/v1/records/put",
            &put_body(
                "decisions/x\nfollow heartbeat: ok forged\n\u{1b}[2J.md",
                &good_record(),
                "s",
            ),
        )?,
    ];
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    remove_fixture(&tree)?;

    assert_eq!(statuses, [401, 400, 400], "unexpected answers: {logged}");
    let lines: Vec<&str> = logged.lines().collect();
    assert!(
        lines.contains(&"write failed: /v1/records/put 401 the caller was not identified"),
        "the 401 line does not give the fixed reason: {logged}"
    );
    assert!(
        !lines
            .iter()
            .any(|line| line.starts_with("follow heartbeat: ok forged")),
        "a caller's path forged a heartbeat line: {logged:?}"
    );
    for line in lines.iter().filter(|line| line.contains("AGENTS.md")) {
        assert!(line.starts_with("write failed: "), "{line:?}");
    }
    assert!(
        !logged
            .chars()
            .any(|character| character.is_control() && character != '\n'),
        "the log carries a control character: {logged:?}"
    );
    Ok(())
}

/// While its passes succeed, the follow loop says so on standard error at most once every
/// five minutes, so an alert on the line's absence catches a pass that never ends and a copy
/// that is down. It starts with words no failure line starts with.
#[test]
fn a_following_copy_says_so_once_and_not_on_every_pass() -> Result<()> {
    let tree = fixture_clone("log-heartbeat")?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let server = Logged::start(&tree, &["--pull-interval", "1"], &log)?;
    let heard = within(60, || {
        let logged = std::fs::read_to_string(&log)?;
        Ok(logged
            .lines()
            .any(|line| line == "follow heartbeat: ok")
            .then_some(()))
    });
    // Several more passes: a heartbeat is not a line per pass.
    std::thread::sleep(std::time::Duration::from_secs(4));
    drop(server);
    let logged = std::fs::read_to_string(&log)?;
    remove_fixture(&tree)?;

    heard.context("the follow loop never said it was following")?;
    assert_eq!(
        logged
            .lines()
            .filter(|line| *line == "follow heartbeat: ok")
            .count(),
        1,
        "{logged}"
    );
    assert!(
        !logged
            .lines()
            .any(|line| line.starts_with("following main: ")),
        "a pass failed, so this test checks nothing: {logged}"
    );
    Ok(())
}

/// A failed follow pass is one line too. README promises five fixed-form lines an alert can
/// match; `write failed:` folds git's error onto its line, but `following main: <why>` prints
/// git's standard error as it came, so a pull that fails writes the prefix line and then git's
/// further lines (and blank ones), each its own log entry in Cloud Logging, matching no form.
/// Observed on the real binary: with the remote moved away, each failed pass wrote
/// `following main: git pull … failed: fatal: '…/remote.git' does not appear to be a git
/// repository`, then `fatal: Could not read from remote repository.`, an empty line, and two
/// more lines of git's advice.
#[test]
fn a_failed_follow_pass_says_so_in_one_line() -> Result<()> {
    let tree = fixture_clone("log-follow-one-line")?;
    let root = tree.parent().context("the fixture has a root")?;
    let log = root.join("serve.log");
    let remote = root.join("remote.git");
    let away = root.join("remote.git.away");
    let server = Logged::start(&tree, &["--pull-interval", "1"], &log)?;
    let outcome = (|| -> Result<String> {
        within(60, || {
            Ok(std::fs::read_to_string(&log)?
                .lines()
                .any(|line| line == "follow heartbeat: ok")
                .then_some(()))
        })
        .context("the follow loop never said it was following")?;
        std::fs::rename(&remote, &away)?;
        within(60, || {
            Ok(std::fs::read_to_string(&log)?
                .lines()
                .any(|line| line.starts_with("following main: "))
                .then_some(()))
        })
        .context("the follow loop never said it failed")?;
        std::fs::rename(&away, &remote)?;
        Ok(std::fs::read_to_string(&log)?)
    })();
    drop(server);
    remove_fixture(&tree)?;

    let logged = outcome?;
    let stray: Vec<&str> = logged
        .lines()
        .filter(|line| {
            !["following main: ", "follow heartbeat: ok", "write failed: "]
                .iter()
                .any(|form| line.starts_with(form))
        })
        .collect();
    assert!(
        stray.is_empty(),
        "the server's log holds lines no alert form matches: {stray:?}\n{logged}"
    );
    Ok(())
}
