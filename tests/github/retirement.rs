use std::path::Path;
use std::process::Output;

use anyhow::Result;
use serde_json::{json, Value};

use super::fixtures::{ctx_fetch_until, scratch, Scratch};
use super::lag::manifest_text;
use crate::support::fake_http::FakeHttp;

const FIRST: &str = "2026-10-27T00:00:00Z";
const NEXT: &str = "2026-10-27T00:15:00Z";
const LIST: &str = "/installation/repositories";
const GONE: &str = "/sources/github/github:example-org~1gone";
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

fn race(
    label: &str,
    relist: (u16, &str),
    status: Option<&[(&str, &str)]>,
    with_public: bool,
) -> Result<(FakeHttp, Scratch, Value, Output)> {
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        r#"{"token":"ghs_example","expires_at":"2099-01-01T00:00:00Z"}"#,
    )?;
    let both = listed(&[
        git_repo(1, "example-org/gone"),
        git_repo(2, "example-org/healthy"),
    ]);
    api.json(LIST, 200, &both)?;
    api.json(
        "/graphql",
        200,
        r#"{"errors":[{"message":"read through REST"}]}"#,
    )?;
    for name in ["gone", "healthy", "public"] {
        api.json(&format!("/repos/example-org/{name}/issues"), 200, "[]")?;
    }
    api.json(
        "/repos/example-org/public",
        200,
        &git_repo(3, "example-org/public").to_string(),
    )?;
    let settings = if with_public {
        "person_login = \"example-person\"\npublic_repositories = [\"example-org/public\"]\n"
    } else {
        "person_login = \"example-person\"\n"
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
    api.then_json_with_headers(LIST, relist.0, status.unwrap_or_default(), relist.1)?;
    api.json(
        "/repos/example-org/gone/issues",
        404,
        r#"{"message":"Not Found"}"#,
    )?;
    if with_public {
        api.json(
            "/repos/example-org/public/issues",
            404,
            r#"{"message":"Not Found"}"#,
        )?;
    }
    let output = ctx_fetch_until(api.address(), &root, settings, NEXT, &[])?;
    Ok((api, root, before, output))
}

#[test]
fn retirement_does_not_fail_the_fetch_or_advance_the_gone_cursor() -> Result<()> {
    let remaining = listed(&[git_repo(2, "example-org/healthy")]);
    let (api, root, before, output) = race("retirement", (200, &remaining), None, false)?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert_eq!(api.hits(LIST)?, 3);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("retired") && line.contains("github:example-org/gone")),
        "{stderr}"
    );
    let after = read(&root, "cursors.json")?;
    assert_eq!(after.pointer(GONE), before.pointer(GONE));
    assert_eq!(
        after.pointer(&format!("{HEALTHY}/cursor")),
        Some(&json!(NEXT))
    );
    let lag = read(&root, "lag.json")?;
    assert!(lag.pointer(GONE).is_none(), "{lag}");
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
    let (api, root, before, output) =
        race("retirement-still-listed", (200, &renamed), None, false)?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(
        api.hits(LIST)?,
        3,
        "the 404 must be checked against a fresh listing"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("GitHub answered 404"));
    assert_eq!(
        read(&root, "cursors.json")?.pointer(GONE),
        before.pointer(GONE)
    );
    assert!(read(&root, "lag.json")?.pointer(GONE).is_some());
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
    ] {
        let (api, root, before, output) = race(label, (status, body), Some(headers), false)?;
        assert_eq!(output.status.code(), Some(1), "{label}");
        assert_eq!(
            api.hits(LIST)?,
            3,
            "{label}: the fetch must attempt confirmation"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("GitHub answered 404"),
            "{label}"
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
    let (api, root, before, output) = race("retirement-and-public", (200, &remaining), None, true)?;
    assert_eq!(output.status.code(), Some(1));
    let manifest = manifest_text(&root, &output)?;
    assert!(!manifest.contains("example-org/gone"), "{manifest}");
    assert!(manifest.contains("github:example-org/public"), "{manifest}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr
            .lines()
            .any(|line| line.contains("github:example-org/public")
                && line.contains("GitHub answered 404")),
        "{stderr}"
    );
    assert_eq!(api.hits(LIST)?, 3);
    let after = read(&root, "cursors.json")?;
    assert_eq!(after.pointer(PUBLIC), before.pointer(PUBLIC));
    assert_eq!(
        after.pointer(&format!("{HEALTHY}/cursor")),
        Some(&json!(NEXT))
    );
    Ok(())
}
