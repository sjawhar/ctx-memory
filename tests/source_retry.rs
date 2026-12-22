//! Source reads against a loopback server that fails before serving a valid reply.

use std::process::{Command, Output};

use anyhow::Result;
use serde_json::json;

#[path = "support/mod.rs"]
mod support;
use support::{fake_http::FakeHttp, scratch};

fn fetch(config: &str, credential: (&str, &str), api: &FakeHttp) -> Result<Output> {
    let root = scratch("source-retry")?;
    let tree = root.join("tree");
    std::fs::create_dir(&tree)?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!("version = 1\nid = \"example\"\n\n[[sources]]\n{config}"),
    )?;
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", "2026-10-27T00:00:00Z"])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("CTX_DATA_DIR", root.join("data"))
        .env("CTX_GOOGLE_API_BASE", api.url(""))
        .env(credential.0, credential.1)
        .env_remove("CTX_SERVER");
    for name in ctx_memory::source::EXCLUSION_VARIABLES {
        command.env_remove(name);
    }
    Ok(command.output()?)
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
        &api,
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
fn transient_slack_timeout_retries_the_read() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/conversations.history";
    api.held_json(
        path,
        std::time::Duration::from_secs(9),
        200,
        r#"{"ok":true,"messages":[1]}"#,
    )?;
    api.then_json(path, 200, r#"{"ok":true,"messages":[]}"#)?;
    let base = api.url("");
    let client = ctx_memory::api::slack::SlackClient::with_api("test-token", &base);
    assert_eq!(
        client.call("conversations.history", &[])?,
        json!({"ok":true,"messages":[]})
    );
    assert_eq!(api.hits(path)?, 2);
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
fn transient_calendar_gateway_page_with_non_json_body_is_retried() -> Result<()> {
    let api = FakeHttp::start()?;
    let path = "/calendar/v3/calendars/primary/events";
    api.json(path, 503, "<html>upstream unavailable</html>")?;
    api.then_json(path, 200, r#"{"items":[],"nextSyncToken":"next"}"#)?;
    let output = fetch(
        "id = \"calendar\"\nkind = \"calendar\"\ncalendars = [\"primary\"]\n",
        ("CTX_CREDENTIAL_GOOGLE", "ya29.calendar-test"),
        &api,
    )?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(api.hits(path)?, 2);
    Ok(())
}
