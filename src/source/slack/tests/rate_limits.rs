//! How the Slack client pages a history read, waits out a rate limit, and says what a fetch
//! cost, against a fake Slack that answers over HTTP as Slack does.

use std::ops::ControlFlow;
use std::time::{Duration as Wait, Instant};

use super::super::auth::SlackAuth;
use super::fixtures::*;
use crate::api::slack::SlackClient;
use crate::source::content_net::tests::take_logged;
use http::FakeHttp;

const RATE_LIMITED: &str = r#"{"ok":false,"error":"ratelimited"}"#;
const CHANNEL_INFO: &str = r#"{"ok":true,"channel":{"name":"general"}}"#;

/// Asks `conversations.info` through a client of `server`, and how long the call took.
fn timed_info(server: &FakeHttp) -> (Result<Value>, Wait) {
    let api = server.url("");
    let client = SlackClient::with_api("test-token", &api);
    let started = Instant::now();
    let answer = client.call(
        "conversations.info",
        &[("channel", "C0EXAMPLE01".to_owned())],
    );
    (answer, started.elapsed())
}

/// How much longer than its wait a call may take on a loaded machine: the few requests to a
/// local server take well under it. The lower bound is what tells the wait Slack names from the
/// fixed five seconds the client used to wait.
const MARGIN: Wait = Wait::from_secs(30);

/// Slack answers a call over its method's rate limit with `429` and the seconds to wait in
/// `Retry-After` (docs.slack.dev/apis/web-api/rate-limits). The client waits that long, not a
/// fixed five seconds, and sends the call again.
#[test]
fn a_rate_limited_call_waits_the_retry_after_slack_names() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/conversations.info",
        429,
        &[("Retry-After", "7")],
        RATE_LIMITED,
    )?;
    server.then_json("/conversations.info", 200, CHANNEL_INFO)?;

    let (answer, took) = timed_info(&server);

    let channel = answer?;
    assert_eq!(channel.pointer("/channel/name"), Some(&json!("general")));
    assert_eq!(server.hits("/conversations.info")?, 2);
    assert!(
        took >= Wait::from_secs(7) && took < Wait::from_secs(7) + MARGIN,
        "the call took {took:?}, not the 7 s Slack asked for"
    );
    Ok(())
}

/// Slack's `429` can carry a body that is not JSON. The status is the answer: the call is
/// waited out and sent again all the same.
#[test]
fn a_rate_limit_whose_body_is_not_json_is_waited_out() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/conversations.info",
        429,
        &[("Retry-After", "1")],
        "<html><body>Too Many Requests</body></html>",
    )?;
    server.then_json("/conversations.info", 200, CHANNEL_INFO)?;

    let (answer, took) = timed_info(&server);

    let channel = answer?;
    assert_eq!(channel.pointer("/channel/name"), Some(&json!("general")));
    assert_eq!(server.hits("/conversations.info")?, 2);
    assert!(
        took >= Wait::from_secs(1) && took < Wait::from_secs(1) + MARGIN,
        "the call took {took:?}, not the 1 s Slack asked for"
    );
    Ok(())
}

/// A call Slack keeps refusing is sent at most three times, as before, each after the wait
/// Slack names, and then fails with Slack's `ratelimited`.
#[test]
fn a_call_still_rate_limited_after_two_retries_fails() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/conversations.info",
        429,
        &[("Retry-After", "1")],
        RATE_LIMITED,
    )?;

    let (answer, took) = timed_info(&server);

    let error = answer
        .err()
        .context("a call refused three times must fail")?;
    assert!(format!("{error:#}").contains("ratelimited"), "{error:#}");
    assert_eq!(server.hits("/conversations.info")?, 3);
    assert!(
        took >= Wait::from_secs(2) && took < Wait::from_secs(2) + MARGIN,
        "the call took {took:?}, not two waits of 1 s"
    );
    Ok(())
}

/// A wait longer than a minute is not a pace a run can keep: the call fails at once, so the
/// channel keeps its cursor and the next run reads it, rather than the run spending its time.
#[test]
fn a_retry_after_longer_than_a_minute_fails_the_call_at_once() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/conversations.info",
        429,
        &[("Retry-After", "120")],
        RATE_LIMITED,
    )?;

    let (answer, took) = timed_info(&server);

    let error = answer
        .err()
        .context("a wait over the bound must fail the call")?;
    let shown = format!("{error:#}");
    assert!(
        shown.contains("ratelimited") && shown.contains("120"),
        "{shown}"
    );
    assert_eq!(server.hits("/conversations.info")?, 1);
    assert!(took < MARGIN, "the call waited {took:?}");
    Ok(())
}

/// A history read asks for Slack's largest page, 999 messages, so a busy channel costs as few
/// calls as Slack allows.
#[test]
fn a_history_read_asks_for_slacks_largest_page() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/conversations.history",
        200,
        r#"{"ok":true,"messages":[]}"#,
    )?;
    let api = server.url("");
    let client = SlackClient::with_api("test-token", &api);
    let end = at("2026-10-25T18:00:00Z")?;

    client.history("C0EXAMPLE01", end - Duration::hours(48), end, &mut |_| {
        Ok(ControlFlow::Continue(()))
    })?;

    let asked = server.requests()?;
    let [history] = asked.as_slice() else {
        bail!("expected one history request: {asked:?}");
    };
    assert!(history.target.contains("limit=999"), "{}", history.target);
    Ok(())
}

/// A token that never needs renewing.
struct Token;

impl SlackAuth for Token {
    fn access_token(&self) -> Result<String> {
        Ok("test-token".to_owned())
    }
}

/// What a fetch of the one channel `server` lists logged, for a window ending at 18:00.
fn logged_by_fetch(server: &FakeHttp) -> Result<Vec<String>> {
    server.json(
        "/conversations.list",
        200,
        r#"{"ok":true,"channels":[{"id":"C0EXAMPLE01","is_private":false,"is_member":true}]}"#,
    )?;
    server.json("/conversations.info", 200, CHANNEL_INFO)?;
    let root = scratch("calls-line")?;
    let request = fetch_request(
        &root,
        at("2026-10-25T18:00:00Z")?,
        vec!["C0EXAMPLE01".to_owned()],
        Vec::new(),
    );
    let config = parse_config(&request.config)?;
    take_logged();
    let fetched = run_fetch(
        &request,
        &config,
        Some(&server.url("")),
        &Token,
        &mut |_| Ok(()),
    );
    std::fs::remove_dir_all(&root)?;
    fetched?;
    Ok(take_logged())
}

/// A fetch says in one line what it cost Slack: for each method, the calls it sent, retries
/// included, and how many Slack answered with a rate limit. It is the line that tells which
/// method a slow run spent its time on.
#[test]
fn a_fetch_logs_its_calls_and_rate_limits_per_method() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json_with_headers(
        "/conversations.history",
        429,
        &[("Retry-After", "1")],
        RATE_LIMITED,
    )?;
    server.then_json(
        "/conversations.history",
        200,
        r#"{"ok":true,"messages":[]}"#,
    )?;

    assert_eq!(
        logged_by_fetch(&server)?,
        ["ctx fetch: source slack: calls conversations.history 2, 429s 1; conversations.info 1, 429s 0; conversations.list 1, 429s 0; threads with a reply newer than latest_reply 0; history pages C0EXAMPLE01 1"]
    );
    Ok(())
}

/// Each run reads every message since a channel's thread horizon, so a channel's history pages
/// grow with how busy it is. The calls line names each channel's pages, so a channel that grows
/// toward the fetch's time limit shows before it reaches it.
#[test]
fn a_fetch_logs_each_channels_history_pages() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json(
        "/conversations.history",
        200,
        r#"{"ok":true,"messages":[],"response_metadata":{"next_cursor":"page-two"}}"#,
    )?;
    server.then_json(
        "/conversations.history",
        200,
        r#"{"ok":true,"messages":[]}"#,
    )?;

    assert_eq!(
        logged_by_fetch(&server)?,
        ["ctx fetch: source slack: calls conversations.history 2, 429s 0; conversations.info 1, 429s 0; conversations.list 1, 429s 0; threads with a reply newer than latest_reply 0; history pages C0EXAMPLE01 2"]
    );
    Ok(())
}

/// What the calls line of a fetch ending at 18:00 says when the one thread it reads has a
/// `latest_reply` five minutes before the end, and Slack's replies hold one more, at `newer`.
fn calls_line_with_a_reply_at(newer: DateTime<Utc>) -> Result<Vec<String>> {
    let end = at("2026-10-25T18:00:00Z")?;
    let parent = slack_ts(end - Duration::minutes(10));
    let shown = slack_ts(end - Duration::minutes(5));
    let newer = slack_ts(newer);
    let server = FakeHttp::start()?;
    server.json(
        "/conversations.history",
        200,
        &json!({"ok": true, "messages": [{
            "ts": parent, "thread_ts": parent, "reply_count": 1, "latest_reply": shown,
            "text": "alert",
        }]})
        .to_string(),
    )?;
    server.json(
        "/conversations.replies",
        200,
        &json!({"ok": true, "messages": [
            {"ts": parent, "thread_ts": parent, "text": "alert"},
            {"ts": shown, "thread_ts": parent, "text": "seen"},
            {"ts": newer, "thread_ts": parent, "text": "not in latest_reply"},
        ]})
        .to_string(),
    )?;
    logged_by_fetch(&server)
}

/// A thread is read only when the history's `latest_reply` says it has a reply since the
/// cursor, so a `latest_reply` that lagged a reply would lose it. Each thread that is read
/// checks it: the line counts the threads whose newest reply up to the window end was newer
/// than the `latest_reply` the history showed, which should stay 0.
#[test]
fn a_fetch_counts_the_threads_whose_newest_reply_is_newer_than_latest_reply() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    assert_eq!(
        calls_line_with_a_reply_at(end - Duration::minutes(2))?,
        ["ctx fetch: source slack: calls conversations.history 1, 429s 0; conversations.info 1, 429s 0; conversations.list 1, 429s 0; conversations.replies 1, 429s 0; threads with a reply newer than latest_reply 1; history pages C0EXAMPLE01 1"]
    );
    Ok(())
}

/// A reply posted after the window end, while the run reads, was not there when the history
/// was read, and this window does not store it: it says nothing about `latest_reply`, and is
/// not counted.
#[test]
fn a_reply_after_the_window_end_is_not_counted_against_latest_reply() -> Result<()> {
    let end = at("2026-10-25T18:00:00Z")?;
    assert_eq!(
        calls_line_with_a_reply_at(end + Duration::minutes(1))?,
        ["ctx fetch: source slack: calls conversations.history 1, 429s 0; conversations.info 1, 429s 0; conversations.list 1, 429s 0; conversations.replies 1, 429s 0; threads with a reply newer than latest_reply 0; history pages C0EXAMPLE01 1"]
    );
    Ok(())
}

/// Slack can say `ratelimited` in the body of an HTTP 200 answer. That is a rate limit too: the
/// call is waited out, five seconds when the answer names no wait, sent again, and counted.
#[test]
fn a_ratelimited_body_under_200_is_waited_out_and_counted() -> Result<()> {
    let server = FakeHttp::start()?;
    server.json("/conversations.history", 200, RATE_LIMITED)?;
    server.then_json(
        "/conversations.history",
        200,
        r#"{"ok":true,"messages":[]}"#,
    )?;

    let started = Instant::now();
    let logged = logged_by_fetch(&server)?;
    let took = started.elapsed();

    assert_eq!(server.hits("/conversations.history")?, 2);
    assert!(
        took >= Wait::from_secs(5) && took < Wait::from_secs(5) + MARGIN,
        "the fetch took {took:?}, not the 5 s wait"
    );
    assert_eq!(
        logged,
        ["ctx fetch: source slack: calls conversations.history 2, 429s 1; conversations.info 1, 429s 0; conversations.list 1, 429s 0; threads with a reply newer than latest_reply 0; history pages C0EXAMPLE01 1"]
    );
    Ok(())
}

/// A live resolve answers a reader that gives up after 120 seconds, so it does not wait out a
/// long `Retry-After` as the fetch does: it waits the old five seconds, twice at most.
#[test]
fn a_live_resolve_waits_five_seconds_whatever_retry_after_says() -> Result<()> {
    if !crate::test_environment::isolate()? {
        return Ok(());
    }
    let timestamp = "1792951800.000100";
    let server = FakeHttp::start()?;
    server.json(
        "/conversations.list",
        200,
        r#"{"ok":true,"channels":[{"id":"C0EXAMPLE01","is_private":false,"is_member":true}]}"#,
    )?;
    server.json_with_headers(
        "/conversations.replies",
        429,
        &[("Retry-After", "60")],
        RATE_LIMITED,
    )?;
    server.then_json(
        "/conversations.replies",
        200,
        &json!({"ok": true, "messages": [{"ts": timestamp, "text": "plan"}]}).to_string(),
    )?;
    server.json("/conversations.info", 200, CHANNEL_INFO)?;
    let request = Request::Resolve(ResolveRequest {
        protocol: PROTOCOL_VERSION,
        source: SourceRef {
            id: "slack".to_owned(),
            kind: "slack".to_owned(),
            scheme: "slack".to_owned(),
        },
        config: json!({"workspace": "acme"}),
        pointers: vec![format!("slack:C0EXAMPLE01/{timestamp}")],
        state_dir: std::env::temp_dir(),
    });
    let previous = std::env::var_os("CTX_CREDENTIAL_SLACK");
    let previous_secret = std::env::var_os("CTX_SECRET_SLACK");
    std::env::remove_var("CTX_SECRET_SLACK");
    std::env::set_var(
        "CTX_CREDENTIAL_SLACK",
        r#"{"kind":"app","access":"test-only","refresh":"test-only","expires":"2099-01-01T00:00:00Z","client_id":"123.456","token_url":"https://unused.example/token","team_id":"T0EXAMPLE1","user_id":"U0EXAMPLE9"}"#,
    );
    let started = Instant::now();
    let mut messages = Vec::new();
    let resolved = SlackSource::with_api(server.url("")).run(&request, &mut |message| {
        messages.push(message);
        Ok(())
    });
    let took = started.elapsed();
    match previous {
        Some(value) => std::env::set_var("CTX_CREDENTIAL_SLACK", value),
        None => std::env::remove_var("CTX_CREDENTIAL_SLACK"),
    }
    if let Some(value) = previous_secret {
        std::env::set_var("CTX_SECRET_SLACK", value);
    }
    resolved?;

    assert_eq!(
        pointers(&messages),
        [format!("slack:C0EXAMPLE01/{timestamp}")]
    );
    assert_eq!(server.hits("/conversations.replies")?, 2);
    assert!(
        took >= Wait::from_secs(5) && took < Wait::from_secs(5) + MARGIN,
        "the resolve took {took:?}, not the 5 s wait"
    );
    Ok(())
}
