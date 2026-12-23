//! Source reads against a loopback server that fails before serving a valid reply.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::Result;
use serde_json::json;

#[path = "support/mod.rs"]
mod support;
use support::fake_google::{FakeGoogle, McpReply, McpRoute};
use support::{fake_http::FakeHttp, scratch};

/// `ctx fetch` of the tree whose one source `config` configures, with `credential` set and
/// `CTX_GOOGLE_API_BASE` naming `base`, for the window that ends 2026-10-27T00:00:00Z.
fn fetch(config: &str, credential: (&str, &str), base: &str) -> Result<Output> {
    fetch_at(
        scratch("source-retry")?.as_ref(),
        config,
        credential,
        base,
        "2026-10-27T00:00:00Z",
    )
}

fn fetch_at(
    root: &Path,
    config: &str,
    credential: (&str, &str),
    base: &str,
    window_end: &str,
) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\n{config}"),
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--json")
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", window_end])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_GOOGLE_API_BASE", base)
        .env(credential.0, credential.1)
        .env_remove("CTX_SERVER");
    for name in ctx_memory::source::EXCLUSION_VARIABLES {
        command.env_remove(name);
    }
    Ok(command.output()?)
}

/// How many calls of `tool` the fake Google answered.
fn calls_of(google: &FakeGoogle, tool: &str) -> Result<usize> {
    Ok(google
        .mcp_calls()?
        .iter()
        .filter(|call| call.tool == tool)
        .count())
}

#[test]
fn transient_matrix_gateway_page_with_non_json_body_is_retried() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/_matrix/client/v3/joined_rooms";
    api.json(path, 502, "bad gateway")?;
    api.then_json(path, 200, r#"{"joined_rooms":[]}"#)?;
    let output = fetch(
        &format!(
            "id = \"matrix\"\nkind = \"matrix\"\nhomeserver = {:?}\nsync = \"off\"\n",
            api.url("")
        ),
        ("CTX_CREDENTIAL_MATRIX", "matrix-test-token"),
        &api.url(""),
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(api.hits(path)?, 2);
    Ok(())
}

#[test]
fn transient_matrix_sync_falls_back_without_replaying_either_request() -> Result<()> {
    let api = FakeHttp::start()?;
    api.json(
        "/_matrix/client/v3/joined_rooms",
        200,
        r#"{"joined_rooms":[]}"#,
    )?;
    let path = "/_matrix/client/v3/sync";
    api.json(path, 200, r#"{"next_batch":"held"}"#)?;
    let root = scratch("matrix-sync-retry")?;
    let config = format!(
        "id = \"matrix\"\nkind = \"matrix\"\nhomeserver = {:?}\nsync = \"incremental\"\n",
        api.url("")
    );
    let credential = ("CTX_CREDENTIAL_MATRIX", "matrix-test-token");
    let base = api.url("");
    let run = |window_end| fetch_at(root.as_ref(), &config, credential, &base, window_end);
    let first = run("2026-10-27T00:00:00Z")?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    api.json(path, 503, "incremental unavailable")?;
    api.then_json(path, 503, "full unavailable")?;
    api.then_json(path, 200, r#"{"next_batch":"next"}"#)?;
    let second = run("2026-10-27T00:15:00Z")?;
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(second.status.success(), "{stderr}");
    let has_since: Vec<_> = api
        .requests()?
        .into_iter()
        .filter(|request| request.path == path)
        .map(|request| request.target.contains("since=held"))
        .collect();
    assert_eq!(has_since, [false, true, false], "{stderr}");
    Ok(())
}

#[test]
fn transient_policy_preserves_a_twelve_second_reply() -> Result<()> {
    slow_slack_reply(12)
}

#[test]
fn transient_policy_retries_a_hung_slack_api_read() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    api.held_json(
        path,
        std::time::Duration::from_secs(35),
        200,
        r#"{"ok":true,"messages":[1]}"#,
    )?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    let start = std::time::Instant::now();
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[]})
    );
    assert!(start.elapsed() >= std::time::Duration::from_secs(30));
    assert_eq!(api.hits(path)?, 2);
    Ok(())
}

/// A document whose text Drive's `read_file_content` takes 60 seconds to answer, as Drive makes
/// the text of a long document before it answers, is read once: one attempt may take the whole
/// read deadline, so the answer is neither cut short nor asked for again.
#[test]
fn transient_policy_preserves_a_sixty_second_drive_export() -> Result<()> {
    let google = FakeGoogle::start_mcp(vec![
        McpRoute::new(
            "drive",
            "search_files",
            McpReply::Structured(json!({"files": [{
                "id": "1QuarterlyPlanExample0000000",
                "title": "Quarterly plan",
                "mimeType": "application/vnd.google-apps.document",
                "modifiedTime": "2026-10-26T23:00:00Z"
            }]})),
        ),
        McpRoute::new(
            "drive",
            "read_file_content",
            McpReply::Structured(json!({"fileContent": "Ship the plan."}))
                .held(std::time::Duration::from_secs(60)),
        ),
    ])?;
    let output = fetch(
        "id = \"drive\"\nkind = \"drive\"\nmeet = false\n",
        ("CTX_CREDENTIAL_GOOGLE", "ya29.drive-test"),
        google.base(),
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(calls_of(&google, "read_file_content")?, 1);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.pointer("/data/sources/drive/streams/drive/records"),
        Some(&json!(1))
    );
    Ok(())
}

#[test]
fn transient_deadline_does_not_consume_two_slack_rate_limit_waits() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    api.json_with_headers(path, 429, &[("Retry-After", "46")], "{}")?;
    api.then_json_with_headers(path, 429, &[("Retry-After", "46")], "{}")?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[]})
    );
    assert_eq!(api.hits(path)?, 3);
    assert_eq!(
        client
            .calls()
            .get("conversations.history")
            .map(|calls| calls.sent),
        Some(3)
    );
    Ok(())
}

fn slow_slack_reply(seconds: u64) -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    api.held_json(
        path,
        std::time::Duration::from_secs(seconds),
        200,
        r#"{"ok":true,"messages":[1]}"#,
    )?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[1]})
    );
    assert_eq!(api.hits(path)?, 1);
    Ok(())
}

#[test]
fn transient_retry_exhaustion_disables_later_retries_for_the_same_source() -> Result<()> {
    let api = FakeHttp::start()?;
    let first = "/conversations.info";
    let second = "/conversations.history";
    api.json(first, 503, "unavailable")?;
    api.json(second, 503, "still unavailable")?;
    api.then_json(second, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    assert!(client.call("conversations.info", &[]).is_err());
    assert_eq!(api.hits(first)?, 3);
    assert!(client.call("conversations.history", &[]).is_err());
    assert_eq!(api.hits(second)?, 1);
    Ok(())
}

#[test]
fn transient_slack_service_unavailable_honors_retry_after() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    api.json_with_headers(
        path,
        200,
        &[("Retry-After", "1")],
        r#"{"ok":false,"error":"service_unavailable"}"#,
    )?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    let start = std::time::Instant::now();
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[]})
    );
    assert!(start.elapsed() >= std::time::Duration::from_secs(1));
    assert_eq!(
        client
            .calls()
            .get("conversations.history")
            .map(|calls| calls.sent),
        Some(2)
    );
    Ok(())
}

#[test]
fn transient_slack_honors_an_http_date_retry_after() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    let start = std::time::Instant::now();
    let date = (chrono::Utc::now() + chrono::TimeDelta::seconds(3))
        .format("%a, %d %b %Y %H:%M:%S GMT")
        .to_string();
    api.json_with_headers(path, 503, &[("Retry-After", &date)], "unavailable")?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[]})
    );
    assert!(start.elapsed() >= std::time::Duration::from_secs(2));
    assert_eq!(api.hits(path)?, 2);
    Ok(())
}

/// A gateway's page in place of the Calendar MCP server's answer, `503` with HTML, is sent again
/// and the second answer read.
#[test]
fn transient_calendar_gateway_page_with_non_json_body_is_retried() -> Result<()> {
    let google = FakeGoogle::start_mcp(vec![McpRoute::new(
        "calendar",
        "list_events",
        McpReply::http(503, "<html>upstream unavailable</html>"),
    )
    .then(McpReply::Structured(json!({"events": []})))])?;
    let output = fetch(
        "id = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
        ("CTX_CREDENTIAL_GOOGLE", "ya29.calendar-test"),
        google.base(),
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(calls_of(&google, "list_events")?, 2);
    Ok(())
}

/// A server error of the Calendar MCP server, `500` with Google's `backendError`, is sent again
/// and the second answer read.
#[test]
fn transient_calendar_backend_error_is_retried() -> Result<()> {
    let google = FakeGoogle::start_mcp(vec![McpRoute::new(
        "calendar",
        "list_events",
        McpReply::http(
            500,
            r#"{"error":{"code":500,"message":"Backend Error","errors":[{"reason":"backendError"}]}}"#,
        ),
    )
    .then(McpReply::Structured(json!({"events": []})))])?;
    let output = fetch(
        "id = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
        ("CTX_CREDENTIAL_GOOGLE", "ya29.calendar-test"),
        google.base(),
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(calls_of(&google, "list_events")?, 2);
    Ok(())
}

#[test]
fn transient_matrix_gateway_on_the_last_room_request_stops_without_failing() -> Result<()> {
    let api = FakeHttp::start()?;
    api.json(
        "/_matrix/client/v3/joined_rooms",
        200,
        r#"{"joined_rooms":["!room:example.org"]}"#,
    )?;
    let path = "/_matrix/client/v3/rooms/%21room%3Aexample.org/state/m.room.name";
    api.json(path, 503, "unavailable")?;
    api.then_json(path, 200, r#"{"name":"Room"}"#)?;
    let output = fetch(
        &format!(
            "id = \"matrix\"\nkind = \"matrix\"\nhomeserver = {:?}\nsync = \"off\"\nrequest_budget = 1\n",
            api.url("")
        ),
        ("CTX_CREDENTIAL_MATRIX", "matrix-test-token"),
        &api.url(""),
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(api.hits(path)?, 1);
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(
        report.pointer("/data/sources/matrix/streams/!room:example.org/cursor_next"),
        Some(&json!("2026-10-26T00:00:00Z"))
    );
    Ok(())
}
