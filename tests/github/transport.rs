//! A GitHub read that gets no answer at all: `ctx fetch` asks again, logging each retry, and a
//! stream that still gets none says why on its line of the fetch's output, however long the URL.

use std::path::Path;
use std::process::{Command, Output};

use anyhow::{ensure, Context as _, Result};
use serde_json::json;

use crate::fixtures::scratch;
use crate::support::fake_http::FakeHttp;

/// An owner as long as GitHub allows, less one, so the repository name stays under its limit.
const OWNER: &str = "example-org-with-a-long-name-for-tests";
const WINDOW_END: &str = "2026-10-27T00:00:00Z";
/// The issues feed of a stream with no cursor asks from 24 hours before the window's end.
const SINCE: &str = "2026-10-26T00%3A00%3A00Z";

/// A GitHub with one installation that covers one repository, whose issues feed URL is
/// `length` characters long. Its commits listing answers `409`, as an empty repository's does,
/// so the issues feed is the only read that can fail. Returns the repository's name.
fn github_with_one_repository(api: &FakeHttp, length: usize) -> Result<String> {
    let feed = |name: &str| {
        format!(
            "{}/repos/{OWNER}/{name}/issues?state=all&sort=updated&direction=asc&since={SINCE}&per_page=100",
            api.url("")
        )
    };
    let name = format!(
        "repo-{}",
        "r".repeat(length.saturating_sub(feed("repo-").len()))
    );
    ensure!(
        feed(&name).len() == length,
        "no name gives a {length}-character URL"
    );
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_example", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [{ "id": 1006, "full_name": format!("{OWNER}/{name}"), "default_branch": "main" }],
        })
        .to_string(),
    )?;
    api.json(
        &format!("/repos/{OWNER}/{name}/commits"),
        409,
        &json!({ "message": "Git Repository is empty." }).to_string(),
    )?;
    Ok(name)
}

fn feed_path(name: &str) -> String {
    format!("/repos/{OWNER}/{name}/issues")
}

/// Runs `ctx fetch` once, as the fetch job does, against the GitHub at `api`.
fn fetch_configured(
    api: &FakeHttp,
    root: &Path,
    budgets: &str,
    window_end: &str,
) -> Result<Output> {
    let tree = root.join("tree");
    std::fs::create_dir_all(&tree).with_context(|| format!("creating {}", tree.display()))?;
    std::fs::write(
        tree.join("ctx.toml"),
        format!(
            "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nscheme = \"github\"\ninstallations = [1000002]\n{budgets}"
        ),
    )?;
    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    let mut command = Command::new(env!("CARGO_BIN_EXE_ctx"));
    command
        .arg("--memory")
        .arg(&tree)
        .args(["fetch", "--window-end", window_end])
        .env("CTX_STATE_DIR", root.join("state"))
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("CTX_GITHUB_API", api.url(""))
        .env("CTX_CREDENTIAL_GITHUB_APP", credential)
        .env("CTX_GITHUB_EVENTS_URL", crate::support::fake_lane::url()?);
    for name in [
        "CTX_SERVER",
        "CTX_MEMORY",
        "CTX_MEMORY_REMOTE",
        "CTX_DATA_DIR",
        "CTX_EXCLUDE",
        "CTX_LEASE_BUCKET",
        "CLOUD_RUN_JOB",
        "CTX_EMBED_MODEL",
        "CTX_GITHUB_INSTALLATIONS",
        "CTX_SECRET_GITHUB_APP",
        "CTX_CREDENTIAL_GITHUB_APP_FILE",
    ] {
        command.env_remove(name);
    }
    let output = command.output().context("running ctx fetch")?;
    Ok(output)
}

fn fetch_with_budget(api: &FakeHttp, root: &Path, budgets: &str) -> Result<Output> {
    fetch_configured(api, root, budgets, WINDOW_END)
}

fn fetch(api: &FakeHttp, root: &Path) -> Result<Output> {
    fetch_with_budget(api, root, "")
}

/// The lines of standard error that say a GitHub read is being tried again.
fn retry_lines(output: &Output) -> Vec<String> {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .filter(|line| line.starts_with("github: ") && line.contains("trying again"))
        .map(str::to_owned)
        .collect()
}

/// What the HTTP client says, deepest in its error, about a connection closed with no answer.
fn cause_of_no_answer(api: &FakeHttp) -> Result<String> {
    api.hang_up("/no-answer")?;
    let error = reqwest::blocking::get(api.url("/no-answer"))
        .err()
        .context("a request the fake server hung up on succeeded")?;
    let mut cause: &(dyn std::error::Error + 'static) = &error;
    while let Some(source) = cause.source() {
        cause = source;
    }
    Ok(cause.to_string())
}

#[test]
fn a_read_that_gets_no_answer_once_is_tried_again_and_the_stream_succeeds() -> Result<()> {
    let api = FakeHttp::start()?;
    let name = github_with_one_repository(&api, 250)?;
    api.hang_up(&feed_path(&name))?;
    api.then_json(&feed_path(&name), 200, "[]")?;

    let output = fetch(&api, &scratch("transport-once")?)?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "the fetch failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.lines().any(|line| line == "github: ok"), "{stdout}");
    assert!(!stdout.contains(": error"), "{stdout}");
    assert_eq!(
        api.hits(&feed_path(&name))?,
        2,
        "the read was not tried again"
    );
    let retries = retry_lines(&output);
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert!(
        retries.iter().all(|line| line.contains("try 1 of 3")),
        "{retries:?}"
    );
    Ok(())
}

#[test]
fn a_read_that_never_gets_an_answer_errors_its_stream_with_the_cause_in_the_job_log() -> Result<()>
{
    let api = FakeHttp::start()?;
    let name = github_with_one_repository(&api, 250)?;
    api.hang_up(&feed_path(&name))?;

    let output = fetch(&api, &scratch("transport-never")?)?;
    let stdout = String::from_utf8_lossy(&output.stdout);

    // Every try is the same 250-character request.
    let sent: Vec<String> = api
        .requests()?
        .into_iter()
        .filter(|request| request.path == feed_path(&name))
        .map(|request| api.url(&request.target))
        .collect();
    assert_eq!(sent.len(), 3, "one request and two more tries: {sent:?}");
    assert!(sent.iter().all(|url| url.len() == 250), "{sent:?}");

    // The fetch still fails. Its stream's line says only that the stream failed, since an
    // error's words come from wherever it arose; the job log names the cause, once.
    assert_eq!(output.status.code(), Some(1), "{stdout}");
    let prefix = format!("  stream github:{OWNER}/{name}: error: ");
    let error = stdout
        .lines()
        .find_map(|line| line.strip_prefix(prefix.as_str()))
        .with_context(|| format!("no error line for the stream: {stdout}"))?;
    assert_eq!(
        error,
        "the stream failed; the fetch's standard error says why"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let logged = format!(
        "ctx fetch: not in the window: source github stream github:{OWNER}/{name}: error: "
    );
    let cause_line = stderr
        .lines()
        .find_map(|line| line.strip_prefix(logged.as_str()))
        .with_context(|| format!("no job log line for the stream: {stderr}"))?;
    let cause = cause_of_no_answer(&api)?;
    assert!(
        cause_line.contains(&cause),
        "{cause:?} is not in {cause_line:?}"
    );
    assert!(cause_line.matches("/repos/").count() <= 1, "{cause_line}");

    let retries = retry_lines(&output);
    assert_eq!(retries.len(), 2, "{retries:?}");
    assert!(
        retries
            .first()
            .is_some_and(|line| line.contains("try 1 of 3")),
        "{retries:?}"
    );
    assert!(
        retries
            .last()
            .is_some_and(|line| line.contains("try 2 of 3")),
        "{retries:?}"
    );
    Ok(())
}

#[test]
fn transient_503_counts_toward_both_github_budgets() -> Result<()> {
    for (scope, budgets) in [
        ("repository", "repository_request_budget = 2\n"),
        ("run", "request_budget = 2\n"),
    ] {
        let api = FakeHttp::start()?;
        let name = github_with_one_repository(&api, 250)?;
        let path = feed_path(&name);
        api.json(&path, 503, r#"{"message":"temporarily unavailable"}"#)?;
        api.then_json(&path, 200, "[]")?;

        let output = fetch_with_budget(&api, &scratch(&format!("transient-{scope}"))?, budgets)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{scope}: {stderr}");
        assert_eq!(api.hits(&path)?, 2, "{scope}");
        assert_eq!(
            api.hits(&format!("/repos/{OWNER}/{name}/commits"))?,
            0,
            "{scope}"
        );
        let counts = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|line| {
                line.get("event").and_then(serde_json::Value::as_str) == Some("request-counts")
            })
            .with_context(|| format!("no request counts: {stderr}"))?;
        assert_eq!(
            counts.get("rest"),
            Some(&json!({"issue-feed": 2})),
            "{counts}"
        );
    }
    Ok(())
}

#[test]
fn transient_503_on_the_last_run_request_stops_without_failing() -> Result<()> {
    let api = FakeHttp::start()?;
    let name = github_with_one_repository(&api, 250)?;
    let path = feed_path(&name);
    api.json(&path, 503, r#"{"message":"temporarily unavailable"}"#)?;
    api.then_json(&path, 200, "[]")?;
    let output = fetch_with_budget(
        &api,
        &scratch("transient-last-paid")?,
        "request_budget = 1\n",
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert_eq!(api.hits(&path)?, 1);
    let counts = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|line| {
            line.get("event").and_then(serde_json::Value::as_str) == Some("request-counts")
        })
        .with_context(|| format!("no request counts: {stderr}"))?;
    assert_eq!(
        counts.get("rest"),
        Some(&json!({"issue-feed": 1})),
        "{counts}"
    );
    assert_eq!(
        counts.get("stopped"),
        Some(&json!("run-budget")),
        "{counts}"
    );
    Ok(())
}

#[test]
fn transient_public_discovery_does_not_reset_retries_after_rate_limit() -> Result<()> {
    let api = FakeHttp::start()?;
    let name = github_with_one_repository(&api, 250)?;
    api.json(&feed_path(&name), 200, "[]")?;
    let path = "/repos/example-upstream/tasks";
    api.json(path, 503, r#"{"message":"first upstream failure"}"#)?;
    api.then_json(path, 503, r#"{"message":"another upstream failure"}"#)?;
    api.then_json_with_headers(path, 429, &[("Retry-After", "0")], "{}")?;
    api.then_json(path, 503, r#"{"message":"still unavailable"}"#)?;
    api.then_json(path, 404, r#"{"message":"not found"}"#)?;
    let output = fetch_with_budget(
        &api,
        &scratch("transient-discovery-limit")?,
        "public_repositories = [\"example-upstream/tasks\"]\n",
    )?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(api.hits(path)?, 4, "{stderr}");
    assert!(
        stderr
            .lines()
            .any(|line| line.starts_with("ctx fetch:") && line.contains("first upstream failure")),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn transient_three_503s_fail_with_the_first_upstream_error() -> Result<()> {
    let api = FakeHttp::start()?;
    let name = github_with_one_repository(&api, 250)?;
    let path = feed_path(&name);
    api.json(&path, 503, r#"{"message":"original upstream failure"}"#)?;
    api.then_json(&path, 503, r#"{"message":"still unavailable"}"#)?;
    api.then_json(&path, 503, "not JSON")?;
    api.then_json(&path, 200, "[]")?;
    let output = fetch(&api, &scratch("transient-exhausted")?)?;
    assert_eq!(api.hits(&path)?, 3);
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.lines().any(|line| line.starts_with("ctx fetch:")
            && line.contains("GitHub answered 503 Service Unavailable original upstream failure")),
        "{stderr}"
    );
    Ok(())
}

#[test]
fn transient_503_then_forbidden_or_not_found_stops_without_another_try() -> Result<()> {
    for status in [403, 404] {
        let api = FakeHttp::start()?;
        let name = github_with_one_repository(&api, 250)?;
        let path = feed_path(&name);
        api.json(&path, 503, "upstream unavailable")?;
        api.then_json(&path, status, r#"{"message":"refused"}"#)?;
        api.then_json(&path, 200, "[]")?;
        let output = fetch(&api, &scratch(&format!("transient-refused-{status}"))?)?;
        assert_eq!(api.hits(&path)?, 2, "status {status}");
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.lines().any(|line| line.starts_with("ctx fetch:")
                && line.contains(&format!("GitHub answered {status}"))),
            "{stderr}"
        );
    }
    Ok(())
}

/// The pre-pass asks only about public repositories, so this repository is one: no
/// installation lists it, and the configuration names it.
#[test]
fn transient_graphql_prepass_retries_the_same_query() -> Result<()> {
    let api = FakeHttp::start()?;
    let root = scratch("transient-graphql")?;
    let name = github_with_one_repository(&api, 250)?;
    api.json(
        "/installation/repositories",
        200,
        &json!({ "total_count": 0, "repositories": [] }).to_string(),
    )?;
    api.json(
        &format!("/repos/{OWNER}/{name}"),
        200,
        &json!({ "id": 1006, "full_name": format!("{OWNER}/{name}"), "private": false,
            "default_branch": "main" })
        .to_string(),
    )?;
    let public = format!("public_repositories = [\"{OWNER}/{name}\"]\n");
    let path = feed_path(&name);
    api.json(&path, 200, "[]")?;
    assert!(fetch_configured(&api, &root, &public, WINDOW_END)?
        .status
        .success());
    api.json("/graphql", 503, "unavailable")?;
    api.then_json(
        "/graphql",
        200,
        &json!({"data":{"r0":{
            "pushedAt":null, "defaultBranchRef":null, "issues":{"nodes":[]},
            "pullRequests":{"nodes":[]},
        }}})
        .to_string(),
    )?;
    let output = fetch_configured(&api, &root, &public, "2026-10-27T00:15:00Z")?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    let queries: Vec<_> = api
        .requests()?
        .into_iter()
        .filter(|r| r.path == "/graphql")
        .collect();
    let [first, second] = queries.as_slice() else {
        anyhow::bail!(
            "expected two GraphQL queries, got {}: {stderr}",
            queries.len()
        );
    };
    assert_eq!(first.method, "POST");
    assert_eq!(first.body, second.body);
    let request: serde_json::Value = serde_json::from_str(&first.body)?;
    assert!(request
        .get("query")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|query| query.starts_with("query(")));
    assert_eq!(
        api.hits(&path)?,
        1,
        "GraphQL recovery should avoid a second REST read"
    );
    Ok(())
}
