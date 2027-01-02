use std::path::Path;
use std::process::Output;

use anyhow::Result;
use serde_json::{json, Value};

use super::fixtures::{busy_issue, ctx_fetch_until, scratch, Scratch};
use super::lag::manifest_text;
use crate::support::fake_http::FakeHttp;

const FIRST: &str = "2026-10-27T00:00:00Z";
const NEXT: &str = "2026-10-27T00:15:00Z";
const LIST: &str = "/installation/repositories";
const GONE: &str = "/sources/github/github:example-org~1gone";
const ALSO_GONE: &str = "/sources/github/github:example-org~1gone-too";
const HEALTHY: &str = "/sources/github/github:example-org~1healthy";
const PUBLIC: &str = "/sources/github/github:example-org~1public";

fn git_repo(id: u64, name: &str) -> Value {
    json!({"id": id, "full_name": name, "default_branch": "main", "private": false})
}

fn listed(repos: &[Value]) -> String {
    json!({"total_count": repos.len(), "repositories": repos}).to_string()
}

fn read(root: &Path, name: &str) -> Result<Value> {
    Ok(serde_json::from_slice(&std::fs::read(
        root.join("data").join(name),
    )?)?)
}

#[derive(Clone, Copy)]
enum Public {
    None,
    OutsideInstallation,
    Installed,
}

fn race(
    label: &str,
    public: Public,
    recheck: impl FnOnce(&FakeHttp) -> Result<()>,
) -> Result<(FakeHttp, Scratch, Value, Output)> {
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        r#"{"token":"ghs_example","expires_at":"2099-01-01T00:00:00Z"}"#,
    )?;
    let mut repositories = vec![
        git_repo(1, "example-org/gone"),
        git_repo(2, "example-org/healthy"),
        git_repo(4, "example-org/gone-too"),
    ];
    if matches!(public, Public::Installed) {
        repositories.push(git_repo(3, "example-org/public"));
    }
    let both = listed(&repositories);
    api.json(LIST, 200, &both)?;
    api.json(
        "/graphql",
        200,
        r#"{"errors":[{"message":"read through REST"}]}"#,
    )?;
    for name in ["gone", "gone-too", "healthy", "public"] {
        api.json(&format!("/repos/example-org/{name}/issues"), 200, "[]")?;
    }
    api.json(
        "/repos/example-org/public",
        200,
        &git_repo(3, "example-org/public").to_string(),
    )?;
    let settings = if matches!(public, Public::None) {
        "person_login = \"example-person\"\n"
    } else {
        "person_login = \"example-person\"\npublic_repositories = [\"example-org/public\"]\n"
    };
    let root = scratch(label)?;
    let first = ctx_fetch_until(api.address(), &root, settings, FIRST, &[])?;
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let before = read(&root, "cursors.json")?;
    assert!(before.pointer(GONE).is_some(), "{before}");
    assert!(read(&root, "lag.json")?.pointer(GONE).is_some());
    api.json(LIST, 200, &both)?;
    for name in ["gone", "gone-too"]
        .into_iter()
        .chain((!matches!(public, Public::None)).then_some("public"))
    {
        api.json(
            &format!("/repos/example-org/{name}/issues"),
            404,
            r#"{"message":"Not Found"}"#,
        )?;
    }
    recheck(&api)?;
    let output = ctx_fetch_until(api.address(), &root, settings, NEXT, &[])?;
    Ok((api, root, before, output))
}

fn assert_count_disposition(stderr: &str, stream: &str, stopped: &str) {
    let lines = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| {
            line.get("event").and_then(Value::as_str) == Some("request-counts")
                && line.get("stream").and_then(Value::as_str) == Some(stream)
        })
        .collect::<Vec<_>>();
    assert_eq!(
        lines,
        vec![
            json!({"event":"request-counts","stream":stream,"rest":{"issue-feed":1},
            "graphql-items":0,"stopped":stopped})
        ],
    );
}

#[test]
fn retirement_does_not_fail_the_fetch_or_advance_the_gone_cursor() -> Result<()> {
    let remaining = listed(&[git_repo(2, "example-org/healthy")]);
    let (api, root, before, output) = race("retirement", Public::None, |api| {
        api.then_json(LIST, 200, &remaining)
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    let paths = api
        .requests()?
        .into_iter()
        .map(|request| request.path)
        .filter(|path| path == LIST || path.ends_with("/issues"))
        .collect::<Vec<_>>();
    assert_eq!(
        paths,
        [
            LIST,
            "/repos/example-org/gone/issues",
            "/repos/example-org/healthy/issues",
            "/repos/example-org/gone-too/issues",
            LIST,
            "/repos/example-org/gone/issues",
            "/repos/example-org/healthy/issues",
            "/repos/example-org/gone-too/issues",
            LIST,
        ]
    );
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("retired") && line.contains("github:example-org/gone")),
        "{stderr}"
    );
    assert_count_disposition(&stderr, "github:example-org/gone", "repository-retired");
    assert_count_disposition(&stderr, "github:example-org/gone-too", "repository-retired");
    let after = read(&root, "cursors.json")?;
    assert_eq!(after.pointer(GONE), before.pointer(GONE));
    assert_eq!(after.pointer(ALSO_GONE), before.pointer(ALSO_GONE));
    assert_eq!(
        after.pointer(&format!("{HEALTHY}/cursor")),
        Some(&json!(NEXT))
    );
    let lag = read(&root, "lag.json")?;
    assert!(lag.pointer(GONE).is_none(), "{lag}");
    assert!(lag.pointer(ALSO_GONE).is_none(), "{lag}");
    assert_eq!(lag.pointer(HEALTHY), Some(&json!(NEXT)));
    assert!(!manifest_text(&root, &output)?.contains("example-org/gone"));
    Ok(())
}

#[test]
fn retirement_requires_absence_by_repository_id_not_name() -> Result<()> {
    let renamed = listed(&[
        git_repo(1, "example-org/renamed"),
        git_repo(2, "example-org/healthy"),
    ]);
    let (api, root, before, output) = race("retirement-still-listed", Public::None, |api| {
        api.then_json(LIST, 200, &renamed)
    })?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        api.hits(LIST)?,
        3,
        "the 404 must be checked against a fresh listing"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("github:example-org/gone:")
                && line.contains("GitHub answered 404")
                && line.contains("still lists repository ID 1")),
        "{stderr}"
    );
    assert_count_disposition(&stderr, "github:example-org/gone", "repository-error");
    assert_eq!(
        read(&root, "cursors.json")?.pointer(GONE),
        before.pointer(GONE)
    );
    assert!(read(&root, "lag.json")?.pointer(GONE).is_some());
    Ok(())
}

#[test]
fn retirement_uses_the_id_even_if_the_same_name_is_listed() -> Result<()> {
    let recreated = listed(&[
        git_repo(5, "example-org/gone"),
        git_repo(2, "example-org/healthy"),
    ]);
    let (api, root, before, output) = race("retirement-recreated", Public::None, |api| {
        api.then_json(LIST, 200, &recreated)
    })?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(api.hits(LIST)?, 3);
    assert!(
        stderr
            .lines()
            .any(|line| line
                == r#"{"event":"repository-retired","stream":"github:example-org/gone"}"#),
        "{stderr}"
    );
    assert_eq!(
        read(&root, "cursors.json")?.pointer(GONE),
        before.pointer(GONE)
    );

    // Once the source lists this name again, it still has the cursor it used before retirement.
    api.json("/repos/example-org/gone/issues", 200, "[]")?;
    let resumed = ctx_fetch_until(
        api.address(),
        &root,
        "person_login = \"example-person\"\n",
        "2026-10-27T00:30:00Z",
        &[],
    )?;
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    let manifest: Value = serde_json::from_str(&manifest_text(&root, &resumed)?)?;
    assert_eq!(
        manifest.pointer("/sources/github/streams/github:example-org~1gone/cursor_used"),
        Some(&json!(FIRST)),
    );
    assert_eq!(
        manifest.pointer("/sources/github/streams/github:example-org~1healthy/cursor_used"),
        Some(&json!(NEXT)),
    );
    Ok(())
}

#[test]
fn retirement_requires_a_complete_relist() -> Result<()> {
    for (label, status, body, headers) in [
        (
            "refused",
            403,
            r#"{"message":"API rate limit exceeded"}"#,
            &[("x-ratelimit-remaining", "0")][..],
        ),
        (
            "forbidden",
            403,
            r#"{"message":"Resource not accessible"}"#,
            &[][..],
        ),
        ("missing-list", 200, r#"{"total_count":0}"#, &[][..]),
        (
            "missing-page",
            200,
            r#"{"total_count":1,"repositories":[]}"#,
            &[][..],
        ),
        (
            "missing-id",
            200,
            r#"{"total_count":1,"repositories":[{"full_name":"example-org/gone"}]}"#,
            &[][..],
        ),
        (
            "duplicate-id",
            200,
            r#"{"total_count":2,"repositories":[{"id":2,"full_name":"example-org/healthy"},{"id":2,"full_name":"example-org/healthy"}]}"#,
            &[][..],
        ),
    ] {
        let (api, root, before, output) = race(label, Public::None, |api| {
            api.then_json_with_headers(LIST, status, headers, body)
        })?;
        assert_eq!(output.status.code(), Some(1), "{label}");
        assert_eq!(
            api.hits(LIST)?,
            3,
            "{label}: the fetch must attempt confirmation"
        );
        let reason = match label {
            "refused" => "could not read the repository list again within GitHub's rate limit",
            "forbidden" => "403 Forbidden",
            "duplicate-id" => "the repository list repeats a repository ID",
            _ => "the repository list was incomplete",
        };
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr
                .lines()
                .any(|line| line.contains("github:example-org/gone:")
                    && line.contains("GitHub answered 404")
                    && line.contains("installation 1000002")
                    && line.contains(reason)),
            "{label}: {stderr}"
        );
        assert_eq!(
            read(&root, "cursors.json")?.pointer(GONE),
            before.pointer(GONE),
            "{label}"
        );
        assert!(read(&root, "lag.json")?.pointer(GONE).is_some(), "{label}");
    }
    Ok(())
}

#[test]
fn retirement_does_not_hide_a_public_repository_failure() -> Result<()> {
    let remaining = listed(&[git_repo(2, "example-org/healthy")]);
    for (label, public) in [
        ("external-public", Public::OutsideInstallation),
        ("installed-public", Public::Installed),
    ] {
        let (api, root, before, output) =
            race(label, public, |api| api.then_json(LIST, 200, &remaining))?;
        assert_eq!(output.status.code(), Some(1), "{label}");
        let manifest = manifest_text(&root, &output)?;
        assert!(
            !manifest.contains("example-org/gone"),
            "{label}: {manifest}"
        );
        assert!(
            manifest.contains("github:example-org/public"),
            "{label}: {manifest}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr
                .lines()
                .any(|line| line.contains("github:example-org/public")
                    && line.contains("GitHub answered 404")),
            "{label}: {stderr}"
        );
        assert_eq!(api.hits(LIST)?, 3, "{label}");
        let after = read(&root, "cursors.json")?;
        assert_eq!(after.pointer(PUBLIC), before.pointer(PUBLIC), "{label}");
        assert_eq!(
            after.pointer(&format!("{HEALTHY}/cursor")),
            Some(&json!(NEXT)),
            "{label}"
        );
    }
    Ok(())
}

#[test]
fn retirement_rejects_a_relist_whose_total_changes_between_pages() -> Result<()> {
    let (api, root, before, output) = race("retirement-paged-total", Public::None, |api| {
        let next = format!(
            "<http://{api}/installation/repositories?page=2>; rel=\"next\"",
            api = api.address()
        );
        api.then_json_with_headers(
            LIST,
            200,
            &[("Link", &next)],
            r#"{"total_count":3,"repositories":[{"id":2,"full_name":"example-org/healthy"}]}"#,
        )?;
        api.then_json(
            LIST,
            200,
            r#"{"total_count":2,"repositories":[{"id":5,"full_name":"example-org/another"}]}"#,
        )
    })?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(api.hits(LIST)?, 4);
    assert!(api
        .requests()?
        .iter()
        .any(|request| request.target == "/installation/repositories?page=2"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("the repository list was incomplete"));
    assert_eq!(
        read(&root, "cursors.json")?.pointer(GONE),
        before.pointer(GONE)
    );
    assert!(read(&root, "lag.json")?.pointer(GONE).is_some());
    Ok(())
}

#[test]
fn retirement_checks_a_404_from_an_issue_follow_up() -> Result<()> {
    let remaining = listed(&[git_repo(2, "example-org/healthy")]);
    let (api, root, before, output) = race("retirement-later-read", Public::None, |api| {
        let issue = busy_issue(7, "2026-10-27T00:10:00Z");
        api.json(
            "/repos/example-org/gone/issues",
            200,
            &json!([issue]).to_string(),
        )?;
        api.json(
            "/repos/example-org/gone/issues/7/comments",
            404,
            r#"{"message":"Not Found"}"#,
        )?;
        api.then_json(LIST, 200, &remaining)
    })?;
    assert_eq!(api.hits("/repos/example-org/gone/issues/7/comments")?, 1);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(api.hits(LIST)?, 3);
    assert_eq!(
        read(&root, "cursors.json")?.pointer(GONE),
        before.pointer(GONE)
    );
    assert!(read(&root, "lag.json")?.pointer(GONE).is_none());
    assert!(!manifest_text(&root, &output)?.contains("example-org/gone"));
    Ok(())
}
