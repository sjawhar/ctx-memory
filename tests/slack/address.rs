//! Every fetch and live-resolve Web API method follows the configured base address.

use anyhow::Result;
use chrono::Duration;
use serde_json::Value;

use crate::fixtures::{assert_absent, assert_success, origin, stdout_json, Fixture, CHANNEL};
use crate::support::fake_matrix::query;
use crate::support::fake_slack::TOKEN;

const WEB_API_METHODS: [&str; 5] = [
    "conversations.list",
    "conversations.history",
    "conversations.replies",
    "conversations.info",
    "users.info",
];

#[test]
fn every_web_api_call_of_a_fetch_and_a_live_resolve_reaches_the_base_address() -> Result<()> {
    let fixture = Fixture::head("slack-address", 24, 30)?;
    let end = origin()?;
    fixture
        .slack
        .text(CHANNEL, end - Duration::hours(1), "A plain message")?;
    let parent = fixture
        .slack
        .text(CHANNEL, end - Duration::hours(2), "A thread parent")?;
    fixture.slack.reply(
        CHANNEL,
        &parent,
        end - Duration::minutes(30),
        "A fetched reply",
    )?;
    let m2 = fixture
        .slack
        .text(CHANNEL, end + Duration::hours(1), "m2 is resolved live")?;

    let window = fixture.fetch(end)?;
    assert_absent(std::slice::from_ref(&window), CHANNEL, &m2);
    fixture.slack.clock(end + Duration::hours(2))?;
    let before = fixture.slack.requests()?.len();
    let resolved = fixture.run(&["resolve", &crate::fixtures::pointer(CHANNEL, &m2)])?;
    assert_success(&resolved);
    let printed = stdout_json(&resolved)?;
    assert!(
        printed.to_string().contains("m2 is resolved live"),
        "{printed}"
    );
    let requests = fixture.slack.requests()?;
    assert!(
        requests.iter().skip(before).any(|request| {
            request.path == "/conversations.replies"
                && query(&request.target).get("ts") == Some(&m2)
        }),
        "the live resolve must request m2 from conversations.replies"
    );
    for method in WEB_API_METHODS {
        assert!(
            requests
                .iter()
                .any(|request| request.path.strip_prefix('/') == Some(method)),
            "the stand-in did not receive {method}: {requests:?}"
        );
    }
    let authorization = format!("Bearer {TOKEN}");
    for request in requests {
        assert_eq!(request.headers.get("authorization"), Some(&authorization));
    }
    fixture.assert_isolated()
}

#[test]
fn without_the_setting_the_slack_source_calls_slacks_own_address() -> Result<()> {
    let fixture = Fixture::head("slack-default-address", 24, 30)?;
    let output = fixture.fetch_output(origin()?, None)?;
    assert!(!output.status.success());
    let printed = stdout_json(&output)?;
    assert_eq!(
        printed
            .pointer("/data/sources/slack/status")
            .and_then(Value::as_str),
        Some("error"),
        "{printed}"
    );
    let requests = fixture.proxy.requests()?;
    assert_eq!(requests.len(), 1, "{requests:?}");
    for request in requests {
        assert_eq!(request.method, "CONNECT");
        assert_eq!(request.target, "slack.com:443");
    }
    assert!(fixture.slack.requests()?.is_empty());
    fixture.slack.assert_expected_requests()
}

#[cfg(unix)]
#[test]
fn a_setting_that_is_not_unicode_stops_the_slack_source_and_calls_nothing() -> Result<()> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt as _;

    let fixture = Fixture::head("slack-non-unicode-address", 24, 30)?;
    let output = fixture.fetch_output(origin()?, Some(OsStr::from_bytes(&[0xff])))?;
    assert!(!output.status.success());
    let printed = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(printed.contains("CTX_SLACK_API_BASE"), "{printed}");
    assert!(fixture.slack.requests()?.is_empty());
    fixture.assert_isolated()
}
