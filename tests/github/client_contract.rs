//! What GitHub receives from the source, and what each of its answers does to one run.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use ctx_memory::source::{
    FetchRequest, GithubSource, Message, Request, Source, SourceRef, StreamStatus,
};
use serde_json::{json, Value};

use crate::fixtures::{scratch, stream_ends};
use crate::support::fake_http::FakeHttp;

fn fetch_request(config: Value, state_dir: std::path::PathBuf) -> Result<Request> {
    Ok(Request::Fetch(FetchRequest {
        protocol: 1,
        source: SourceRef {
            id: "github".to_owned(),
            kind: "github".to_owned(),
            scheme: "github".to_owned(),
        },
        config,
        window_end: DateTime::parse_from_rfc3339("2026-10-27T00:00:00Z")?.with_timezone(&Utc),
        backfill_hours: 24,
        cursors: BTreeMap::new(),
        discovered: Vec::new(),
        state_dir,
        exclude: Vec::new(),
    }))
}

#[test]
fn mints_read_only_tokens_per_installation() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/app/installations/1000001/access_tokens",
        201,
        &json!({ "token": "ghs_example", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    // The excluded organization's installation is registered, so a stray call would succeed; the
    // assertion below proves it is never made.
    api.json(
        "/app/installations/1000003/access_tokens",
        201,
        &json!({ "token": "ghs_excluded", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({ "total_count": 0, "repositories": [] }).to_string(),
    )?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("mint")?;
        let request = fetch_request(
            json!({ "installations": [1_000_002, 1_000_001] }),
            state.to_path_buf(),
        )?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    assert!(
        messages
            .iter()
            .any(|message| matches!(message, Message::Hello { verbatim: true, .. })),
        "the source declares itself verbatim"
    );

    // Each configured installation is minted once; the excluded one is never touched.
    assert_eq!(api.hits("/app/installations/1000002/access_tokens")?, 1);
    assert_eq!(api.hits("/app/installations/1000001/access_tokens")?, 1);
    assert_eq!(api.hits("/app/installations/1000003/access_tokens")?, 0);

    let requests = api.requests()?;
    let minting = requests
        .iter()
        .filter(|request| request.path.ends_with("/access_tokens"))
        .collect::<Vec<_>>();
    assert_eq!(minting.len(), 2, "two installations were minted");
    for request in minting {
        assert_eq!(request.method, "POST");
        let body: Value = serde_json::from_str(&request.body)
            .with_context(|| format!("parsing the minting body: {}", request.body))?;
        let permissions = body
            .get("permissions")
            .and_then(Value::as_object)
            .context("the minting request names permissions")?;
        let mut levels: BTreeMap<String, String> = BTreeMap::new();
        for (name, level) in permissions {
            levels.insert(name.clone(), level.as_str().unwrap_or_default().to_owned());
        }
        assert_eq!(
            levels,
            BTreeMap::from([
                ("checks".to_owned(), "read".to_owned()),
                ("contents".to_owned(), "read".to_owned()),
                ("issues".to_owned(), "read".to_owned()),
                ("metadata".to_owned(), "read".to_owned()),
                ("pull_requests".to_owned(), "read".to_owned()),
                ("statuses".to_owned(), "read".to_owned()),
            ]),
            "the token is read-only"
        );
        assert!(
            body.get("repositories").is_none(),
            "a read token is scoped to every repository the installation covers"
        );
    }
    Ok(())
}

#[test]
fn empty_repository_commits_409_is_not_a_stream_error() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [
                { "id": 1001, "full_name": "other-org/empty-repo", "default_branch": "main" },
            ],
        })
        .to_string(),
    )?;
    api.json("/repos/other-org/empty-repo/issues", 200, "[]")?;
    // An empty repository (no commits yet) answers the commits listing with 409, exactly as
    // one did in a real fetch on 2026-10-27. That is "no commits", not a fetch
    // failure: the stream must end OK, so the fetch does not report a permanent error and the
    // repository's cursor can advance.
    api.json(
        "/repos/other-org/empty-repo/commits",
        409,
        &json!({ "message": "Git Repository is empty." }).to_string(),
    )?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("empty")?;
        let request = fetch_request(json!({ "installations": [1_000_002] }), state.to_path_buf())?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    let errored: Vec<(String, Option<String>)> = messages
        .iter()
        .filter_map(|message| match message {
            Message::StreamEnd {
                stream,
                status: StreamStatus::Error,
                error,
                ..
            } => Some((stream.clone(), error.clone())),
            _ => None,
        })
        .collect();
    assert!(
        errored.is_empty(),
        "an empty repository's 409 on the commits listing must not error the stream: {errored:?}"
    );
    Ok(())
}

/// A listing entry GitHub gives without an id is not read, since no exclusion by id could be
/// checked against it, and the run says so in a warning that counts the entries and names none.
/// Control: the entry beside it, which has an id, is read.
#[test]
fn a_repository_listed_without_an_id_is_not_read_and_a_warning_says_so() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 2,
            "repositories": [
                { "full_name": "other-org/unidentified", "default_branch": "main" },
                { "id": 1001, "full_name": "other-org/empty-repo", "default_branch": "main" },
            ],
        })
        .to_string(),
    )?;
    api.json("/repos/other-org/empty-repo/issues", 200, "[]")?;
    api.json(
        "/repos/other-org/empty-repo/commits",
        409,
        &json!({ "message": "Git Repository is empty." }).to_string(),
    )?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);
    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("no-id")?;
        let request = fetch_request(json!({ "installations": [1_000_002] }), state.to_path_buf())?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();
    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    let streams = stream_ends(&messages)
        .into_iter()
        .map(|(stream, ..)| stream)
        .collect::<Vec<_>>();
    assert_eq!(streams, ["github:other-org/empty-repo"]);
    assert_eq!(api.hits("/repos/other-org/unidentified/issues")?, 0);
    let warnings = messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();
    let expected = "GitHub facts unread: item count unknown; reason=missing-repository-id; installation 1000002: GitHub listed 1 repository entry without an id; it is not read";
    assert!(
        warnings.iter().any(|warning| warning == expected),
        "{warnings:?}"
    );
    assert!(
        !warnings
            .iter()
            .any(|warning| warning.contains("unidentified")),
        "{warnings:?}"
    );
    Ok(())
}

#[test]
fn an_empty_repository_is_a_quiet_stream_whose_cursor_moves() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [
                { "id": 1002, "full_name": "example-org/slack-tui", "default_branch": "main" },
            ],
        })
        .to_string(),
    )?;
    api.json("/repos/example-org/slack-tui/issues", 200, "[]")?;
    api.json(
        "/repos/example-org/slack-tui/commits",
        409,
        &json!({ "message": "Git Repository is empty." }).to_string(),
    )?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("quiet")?;
        let request = fetch_request(json!({ "installations": [1_000_002] }), state.to_path_buf())?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    // No commits means no records, and a cursor that reaches the window's end like any other
    // quiet stream, so the next fetch starts from there instead of re-reading the window.
    assert!(
        !messages
            .iter()
            .any(|message| matches!(message, Message::Record(_))),
        "an empty repository carries no records"
    );
    assert_eq!(
        stream_ends(&messages),
        vec![(
            "github:example-org/slack-tui".to_owned(),
            StreamStatus::Ok,
            Some("2026-10-27T00:00:00Z".to_owned()),
            None,
        )],
        "one stream ends OK with a cursor at the window's end",
    );
    Ok(())
}

#[test]
fn a_rate_limited_listing_holds_its_cursor_instead_of_erroring() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [
                { "id": 1003, "full_name": "other-org/busy-repo", "default_branch": "main" },
            ],
        })
        .to_string(),
    )?;
    // A spent primary limit holds this installation's stream without failing it.
    api.json_with_headers(
        "/repos/other-org/busy-repo/issues",
        403,
        &[("x-ratelimit-remaining", "0")],
        &json!({ "message": "API rate limit exceeded." }).to_string(),
    )?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("busy")?;
        let request = fetch_request(json!({ "installations": [1_000_002] }), state.to_path_buf())?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    // The window started 24 hours before its end; the held cursor reads from there next time.
    assert_eq!(
        stream_ends(&messages),
        vec![(
            "github:other-org/busy-repo".to_owned(),
            StreamStatus::Ok,
            Some("2026-10-26T00:00:00Z".to_owned()),
            None,
        )],
        "one stream ends OK with a held cursor",
    );
    let warnings: Vec<&String> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("rate limit") && warning.contains("cursor is held")),
        "the stream says why it stopped: {warnings:?}"
    );
    Ok(())
}

#[test]
fn a_throttled_repository_listing_skips_one_installation_only() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/app/installations/1000001/access_tokens",
        201,
        &json!({ "token": "ghs_example", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    // A spent primary limit is per installation, so the second installation can still be read.
    api.then_json_with_headers(
        "/installation/repositories",
        403,
        &[("x-ratelimit-remaining", "0")],
        &json!({ "message": "API rate limit exceeded." }).to_string(),
    )?;
    api.then_json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [
                { "id": 1004, "full_name": "example-org/example-repo", "default_branch": "main" },
            ],
        })
        .to_string(),
    )?;
    api.json("/repos/example-org/example-repo/issues", 200, "[]")?;
    api.json("/repos/example-org/example-repo/commits", 200, "[]")?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("throttled-listing")?;
        let request = fetch_request(
            json!({ "installations": [1_000_002, 1_000_001] }),
            state.to_path_buf(),
        )?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    // The refused installation costs a warning, not the run: the installation that answered is
    // still read, and its cursor still advances.
    let messages = outcome?;
    let warnings: Vec<&String> = messages
        .iter()
        .filter_map(|message| match message {
            Message::Warning { message, .. } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        warnings
            .iter()
            .any(|warning| warning.contains("1000002") && warning.contains("rate limit")),
        "the refused installation is named: {warnings:?}"
    );
    assert_eq!(
        stream_ends(&messages),
        vec![(
            "github:example-org/example-repo".to_owned(),
            StreamStatus::Ok,
            Some("2026-10-27T00:00:00Z".to_owned()),
            None,
        )],
        "only the installation that answered has a stream, and its cursor advances",
    );
    Ok(())
}

#[test]
fn a_plus_in_the_default_branch_reaches_github_percent_encoded() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [
                { "id": 1005, "full_name": "other-org/coq-elpi", "default_branch": "v3.3.1+qvar" },
            ],
        })
        .to_string(),
    )?;
    api.json("/repos/other-org/coq-elpi/issues", 200, "[]")?;
    api.json("/repos/other-org/coq-elpi/commits", 200, "[]")?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<Vec<Message>> {
        let state = scratch("plus")?;
        let request = fetch_request(json!({ "installations": [1_000_002] }), state.to_path_buf())?;
        let mut messages = Vec::new();
        GithubSource::new().run(&request, &mut |message| {
            messages.push(message);
            Ok(())
        })?;
        Ok(messages)
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let messages = outcome?;
    assert_eq!(
        stream_ends(&messages),
        vec![(
            "github:other-org/coq-elpi".to_owned(),
            StreamStatus::Ok,
            Some("2026-10-27T00:00:00Z".to_owned()),
            None,
        )],
        "the stream the plus branch belongs to ends OK",
    );
    // The real client sent the branch as `%2B`, so GitHub reads it as `+` rather than a space.
    let commits = api
        .requests()?
        .into_iter()
        .find(|request| request.path == "/repos/other-org/coq-elpi/commits")
        .context("the commits listing was requested")?;
    assert!(
        commits.target.contains("sha=v3.3.1%2Bqvar"),
        "the branch reaches GitHub percent-encoded: {}",
        commits.target
    );
    assert!(
        !commits.target.contains("sha=v3.3.1+qvar"),
        "a raw `+` must not be sent: {}",
        commits.target
    );
    Ok(())
}

#[test]
fn rest_pages_preserve_lists_comparisons_and_combined_statuses_but_reject_unknown_shapes(
) -> Result<()> {
    use ctx_memory::api::github::{App, GithubClient};
    use ctx_memory::credentials::Secret;

    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }

    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({
            "token": "ghs_fixture",
            "expires_at": (Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        })
        .to_string(),
    )?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    let app = App::from_secret(&Secret::new(
        crate::support::fake_github::FakeGithub::app_credential().clone(),
    ))?;
    let client = GithubClient::from_app(app);
    let result = (|| -> Result<()> {
        for (body, items, total) in [
            (json!([]), json!([]), None),
            (json!([{"id": 1}]), json!([{"id": 1}]), None),
            (
                json!({"commits": [{"sha": "head"}], "total_commits": 1}),
                json!([{"sha": "head"}]),
                Some(1),
            ),
            (
                json!({"state":"pending","total_count":0,"statuses":[]}),
                json!([]),
                Some(0),
            ),
            (
                json!({"state":"success","total_count":1,"statuses":[{"context":"ci-ok","state":"success"}]}),
                json!([{"context":"ci-ok","state":"success"}]),
                Some(1),
            ),
        ] {
            api.json("/endpoint", 200, &body.to_string())?;
            let page = client.get_page(1_000_002, &api.url("/endpoint"))?;
            assert_eq!(json!(page.items), items, "{body}");
            assert_eq!(page.total, total, "{body}");
            assert_eq!(page.combined_status, body.get("state").is_some(), "{body}");
        }
        for body in [
            json!({}),
            json!({"messages":[{"id": 1}]}),
            json!({"statuses":[]}),
        ] {
            api.json("/unknown-endpoint", 200, &body.to_string())?;
            let error = client
                .get_page(1_000_002, &api.url("/unknown-endpoint"))
                .err()
                .context("unknown successful body was accepted as empty")?;
            assert!(
                format!("{error:#}").contains("/unknown-endpoint"),
                "{error:#}"
            );
        }
        Ok(())
    })();
    std::env::remove_var("CTX_GITHUB_API");
    result
}

/// Set in the copy of this test binary that [`a_lacking_mint_is_reported_once_across_refreshes`]
/// starts to run the mints, so their report reaches a standard error the parent reads.
const MINT_CHILD: &str = "CTX_TEST_MINT_REPORT_CHILD";

/// One run mints an installation's token four times, each token already expired: GitHub grants
/// the readiness permissions, refuses them, grants them, and refuses them again. The run says
/// which permissions a mint lacked once for the installation, however often it falls back, and
/// says what was granted once; each token is limited exactly when its mint fell back.
///
/// The client reports on standard error, which the test harness captures inside its own
/// process, so the mints run in a copy of this test binary started with `--nocapture`.
#[test]
fn a_lacking_mint_is_reported_once_across_refreshes() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    if std::env::var_os(MINT_CHILD).is_some() {
        return mint_four_times();
    }
    let output = std::process::Command::new(std::env::current_exe()?)
        .args([
            "--exact",
            "client_contract::a_lacking_mint_is_reported_once_across_refreshes",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(MINT_CHILD, "1")
        .output()
        .context("running the mints in a copy of this test binary")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "the mints failed: {stdout}{stderr}"
    );
    let saying = |words: &str| {
        stderr
            .lines()
            .filter(|line| {
                line.starts_with("github: installation 1000002: ") && line.contains(words)
            })
            .count()
    };
    assert_eq!(
        saying("token mint lacks permissions: checks, statuses"),
        1,
        "{stderr}"
    );
    assert_eq!(saying("token permissions granted:"), 1, "{stderr}");
    Ok(())
}

/// The four mints of [`a_lacking_mint_is_reported_once_across_refreshes`], each made by a page
/// read, with what each token's mint came to.
fn mint_four_times() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use ctx_memory::api::github::{App, GithubClient};
    use ctx_memory::credentials::Secret;

    use crate::support::fake_http::{self, Response};

    let refuse = Arc::new(AtomicBool::new(false));
    let refusing = Arc::clone(&refuse);
    let address = fake_http::serve("github mints", move |request, _| {
        if request.path != "/app/installations/1000002/access_tokens" {
            return Ok(Response::json(200, "[]"));
        }
        let full = request.body.contains("\"checks\"");
        if full && refusing.load(Ordering::SeqCst) {
            return Ok(Response::json(
                422,
                r#"{"message":"permissions not granted"}"#,
            ));
        }
        let permissions = if full {
            json!({
                "metadata": "read", "contents": "read", "issues": "read", "pull_requests": "read",
                "checks": "read", "statuses": "read"
            })
        } else {
            json!({
                "metadata": "read", "contents": "read", "issues": "read", "pull_requests": "read"
            })
        };
        Ok(Response::json(
            201,
            json!({
                "token": "ghs_fixture",
                "expires_at": Utc::now().to_rfc3339(),
                "permissions": permissions,
            })
            .to_string(),
        ))
    })?;
    std::env::set_var("CTX_GITHUB_API", format!("http://{address}"));
    let result = (|| -> Result<Vec<bool>> {
        let app = App::from_secret(&Secret::new(
            crate::support::fake_github::FakeGithub::app_credential().clone(),
        ))?;
        let client = GithubClient::from_app(app);
        let mut limited = Vec::new();
        for refused in [false, true, false, true] {
            refuse.store(refused, Ordering::SeqCst);
            client.get_page(1_000_002, &format!("http://{address}/endpoint"))?;
            limited.push(client.readiness_limited(1_000_002));
        }
        Ok(limited)
    })();
    std::env::remove_var("CTX_GITHUB_API");
    assert_eq!(result?, [false, true, false, true], "the tokens' limits");
    Ok(())
}

#[test]
fn a_truncated_graphql_throttle_still_carries_its_wait() -> Result<()> {
    use ctx_memory::api::github::{App, GithubClient, Throttled};
    use ctx_memory::credentials::Secret;
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({"token":"ghs_other","expires_at":"2099-01-01T00:00:00Z"}).to_string(),
    )?;
    api.json_with_headers(
        "/graphql",
        403,
        &[
            ("retry-after", "0"),
            ("x-ratelimit-remaining", "4000"),
            ("content-length", "1000"),
        ],
        "{",
    )?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    let result = (|| -> Result<()> {
        let app = App::from_secret(&Secret::new(
            crate::support::fake_github::FakeGithub::app_credential().clone(),
        ))?;
        let client = GithubClient::from_app(app);
        let error = client
            .graphql(1_000_002, &json!({"query":"query { viewer { login } }"}))
            .err()
            .context("the truncated answer must fail")?;
        let throttle = error
            .downcast_ref::<Throttled>()
            .context("the refusal must retain its rate limit")?;
        assert_eq!(throttle.status, 403);
        assert_eq!(throttle.retry_after, Some(std::time::Duration::ZERO));
        Ok(())
    })();
    std::env::remove_var("CTX_GITHUB_API");
    result
}

#[test]
fn a_public_repository_lookup_retries_a_secondary_limit() -> Result<()> {
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({"token":"ghs_other","expires_at":"2099-01-01T00:00:00Z"}).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        r#"{"total_count":0,"repositories":[]}"#,
    )?;
    api.then_json_with_headers(
        "/repos/example-org/public",
        403,
        &[("retry-after", "0"), ("x-ratelimit-remaining", "4000")],
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    )?;
    api.then_json(
        "/repos/example-org/public",
        200,
        r#"{"id":1001,"full_name":"example-org/public","default_branch":"main","private":false}"#,
    )?;
    api.json("/repos/example-org/public/issues", 200,
        r#"[{"number":1,"id":10,"title":"Task","body":"a task","state":"open","user":{"login":"ada","type":"User"},"updated_at":"2026-10-26T23:30:00Z"}]"#)?;
    api.json("/repos/example-org/public/issues/1/comments", 200, "[]")?;
    api.json("/graphql", 200, r#"{"data":{"repository":{"i0":null}}}"#)?;
    let root = scratch("public-secondary")?;
    let result = crate::fixtures::ctx_fetch_with(
        api.address(),
        &root,
        "person_login = \"example-person\"\npublic_repositories = [\"example-org/public\"]\n",
        &[],
    )?;
    assert!(
        result.status.success(),
        "{}{}",
        String::from_utf8_lossy(&result.stdout),
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(api.hits("/repos/example-org/public")?, 2);
    assert!(crate::fixtures::fetched_window(&root)?
        .0
        .contains(&"github:example-org/public#1".to_owned()));
    Ok(())
}

#[test]
fn a_public_lookup_stop_keeps_every_existing_github_cursor() -> Result<()> {
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({"token":"ghs_other","expires_at":"2099-01-01T00:00:00Z"}).to_string(),
    )?;
    api.json("/installation/repositories", 200,
        r#"{"total_count":1,"repositories":[{"id":1002,"full_name":"example-org/installed","default_branch":"main"}]}"#)?;
    api.json(
        "/repos/example-org/public",
        200,
        r#"{"id":1001,"full_name":"example-org/public","default_branch":"main","private":false}"#,
    )?;
    api.json("/repos/example-org/installed/issues", 200, "[]")?;
    api.json("/repos/example-org/public/issues", 200, "[]")?;
    let root = scratch("public-secondary-held")?;
    let settings =
        "person_login = \"example-person\"\npublic_repositories = [\"example-org/public\"]\n";
    let first = crate::fixtures::ctx_fetch_until(
        api.address(),
        &root,
        settings,
        "2026-10-27T00:00:00Z",
        &[],
    )?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let path = root.join("data/cursors.json");
    let before: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    api.json_with_headers(
        "/repos/example-org/public",
        403,
        &[("retry-after", "0"), ("x-ratelimit-remaining", "4000")],
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    )?;
    api.then_json_with_headers(
        "/repos/example-org/public",
        403,
        &[("retry-after", "0"), ("x-ratelimit-remaining", "4000")],
        r#"{"message":"You have exceeded a secondary rate limit."}"#,
    )?;
    api.then_json(
        "/repos/example-org/public",
        200,
        r#"{"id":1001,"full_name":"example-org/public","default_branch":"main","private":false}"#,
    )?;
    let second = crate::fixtures::ctx_fetch_until(
        api.address(),
        &root,
        settings,
        "2026-10-27T00:15:00Z",
        &[],
    )?;
    assert!(
        second.status.success(),
        "{}",
        String::from_utf8_lossy(&second.stderr)
    );
    let after: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
    for name in ["installed", "public"] {
        let pointer = format!("/sources/github/github:example-org~1{name}/cursor");
        let old = before
            .pointer(&pointer)
            .context("first run did not write a cursor")?;
        assert_eq!(
            after.pointer(&pointer),
            Some(old),
            "{name} advanced after the stop"
        );
    }
    assert!(
        String::from_utf8_lossy(&second.stderr).contains("GitHub limited the request rate again")
    );
    assert_eq!(api.hits("/repos/example-org/public")?, 3);
    Ok(())
}
