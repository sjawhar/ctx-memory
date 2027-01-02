//! Runs the actual fetch command against the GitHub and `ClickHouse` HTTP surfaces.

use anyhow::{ensure, Context as _, Result};
use chrono::{DateTime, SecondsFormat, TimeDelta, Timelike, Utc};
use serde_json::{json, Value};

use super::fixtures::{ctx_fetch_in, fetch_command, fetched_window};
use super::support::fake_http::{self, FakeHttp, Response};

const STREAM: &str = "github:example-org/tasks";
const COMMENT: &str = "github:example-org/tasks#7/comment/8";

#[test]
fn ctx_fetch_stores_the_named_event_record_and_holds_the_cursor_when_stale() -> Result<()> {
    let root = tempfile::tempdir()?;
    let github = FakeHttp::start()?;
    github.json(
        "/app/installations/1000002/access_tokens",
        201,
        r#"{"token":"ghs_example","expires_at":"2099-01-01T00:00:00Z"}"#,
    )?;
    github.json(
        "/installation/repositories",
        200,
        r#"{"total_count":1,"repositories":[{"id":123,"full_name":"example-org/tasks","default_branch":"main"}]}"#,
    )?;
    let now = Utc::now()
        .with_nanosecond(0)
        .context("the clock has seconds")?;
    let time = |age| (now - TimeDelta::minutes(age)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let cursor_file = root.path().join("data/cursors.json");
    std::fs::create_dir_all(cursor_file.parent().context("cursor directory")?)?;
    std::fs::write(&cursor_file, json!({"version":1,"sources":{"github":{STREAM:{"cursor":time(5),"window":"20261026T000000Z-0000"}}}}).to_string())?;
    let first = fetch(github.address(), root.path(), &time(0), &store(now, false)?)?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    assert_eq!(fetched_window(root.path())?.0, [COMMENT]);
    assert!(String::from_utf8_lossy(&first.stderr)
        .contains("ctx fetch: source github: events=1 rest=0"));
    let published: Value = serde_json::from_slice(&std::fs::read(&cursor_file)?)?;
    assert_eq!(
        published
            .pointer("/sources/github/github:example-org~1tasks/cursor")
            .and_then(Value::as_str),
        Some(time(1).as_str())
    );
    let after_first: Vec<_> = github
        .requests()?
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert_eq!(
        after_first,
        [
            "/app/installations/1000002/access_tokens",
            "/installation/repositories"
        ]
    );

    let stale = fetch(github.address(), root.path(), &time(0), &store(now, true)?)?;
    let logs = String::from_utf8(stale.stderr)?;
    assert!(stale.status.success(), "{logs}");
    assert!(
        logs.contains("ctx fetch: source github: stale since"),
        "{logs}"
    );
    let held: Value = serde_json::from_slice(&std::fs::read(&cursor_file)?)?;
    assert_eq!(
        held.pointer("/sources/github/github:example-org~1tasks/cursor")
            .and_then(Value::as_str),
        Some(time(1).as_str())
    );
    assert_eq!(github.requests()?.len(), after_first.len());
    Ok(())
}

/// Without `CTX_GITHUB_EVENTS_URL` the GitHub source cannot read the repositories its
/// installation lists, so it fails, naming the setting, and polls no GitHub feed instead.
#[test]
fn ctx_fetch_without_an_event_store_fails_the_github_source() -> Result<()> {
    let root = tempfile::tempdir()?;
    let github = FakeHttp::start()?;
    github.json(
        "/app/installations/1000002/access_tokens",
        201,
        r#"{"token":"ghs_example","expires_at":"2099-01-01T00:00:00Z"}"#,
    )?;
    github.json(
        "/installation/repositories",
        200,
        r#"{"total_count":1,"repositories":[{"id":123,"full_name":"example-org/tasks","default_branch":"main"}]}"#,
    )?;
    let now = Utc::now()
        .with_nanosecond(0)
        .context("the clock has seconds")?;
    let time = |age| (now - TimeDelta::minutes(age)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let cursor_file = root.path().join("data/cursors.json");
    std::fs::create_dir_all(cursor_file.parent().context("cursor directory")?)?;
    std::fs::write(&cursor_file, json!({"version":1,"sources":{"github":{STREAM:{"cursor":time(5),"window":"20261026T000000Z-0000"}}}}).to_string())?;
    let output = fetch_command(github.address(), root.path(), "github", "", &time(0), &[])?
        .env_remove("CTX_GITHUB_EVENTS_URL")
        .output()?;
    let said = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(said.contains("CTX_GITHUB_EVENTS_URL"), "{said}");
    let polled: Vec<_> = github
        .requests()?
        .into_iter()
        .map(|request| request.path)
        .collect();
    assert!(polled.is_empty(), "{polled:?}");
    Ok(())
}

fn fetch(
    api: std::net::SocketAddr,
    root: &std::path::Path,
    now: &str,
    url: &str,
) -> Result<std::process::Output> {
    ctx_fetch_in(api, root, "", now, &[], &[("CTX_GITHUB_EVENTS_URL", url)])
}

fn store(now: DateTime<Utc>, stale: bool) -> Result<String> {
    let clickhouse_time = |age| {
        (now - TimeDelta::minutes(age))
            .format("%Y-%m-%d %H:%M:%S%.3f")
            .to_string()
    };
    let bounds = format!(
        "{}\n",
        json!({"oldest":clickhouse_time(60),"newest":clickhouse_time(if stale { 11 } else { 1 })})
    );
    let body = json!({"action":"created", "installation":{"id":1_000_002},"repository":{"id":123,"full_name":"example-org/tasks"},
        "issue":{"number":7}, "comment":{"id":8,"body":"A synthetic comment.","user":{"login":"a-dev","id":5,"type":"User"},
            "updated_at":now - TimeDelta::minutes(3)}});
    let row = format!(
        "{}\n",
        json!({"subject":"notifications.github.example-org.tasks.issue.7.comment","written_at_text":clickhouse_time(2),"body":json!({
        "github_event":"issue_comment","github_body":body.to_string(),"dedupe_key":"github.example-delivery","source":"github"
    }).to_string()})
    );
    let endpoint = fake_http::serve("ClickHouse", move |request, body| {
        ensure!(request.method == "POST" && !request.headers.contains_key("authorization"));
        let sql = std::str::from_utf8(body)?;
        if sql.contains("maxOrNull(written_at)") {
            Ok(Response::json(200, &bounds))
        } else {
            ensure!(!stale, "stale store requested a lane window");
            ensure!(request
                .target
                .contains("param_owner0=notifications.github.example-org."));
            ensure!(sql.contains("ORDER BY written_at, subject"));
            Ok(Response::json(200, &row))
        }
    })?;
    Ok(format!("http://{endpoint}/"))
}
