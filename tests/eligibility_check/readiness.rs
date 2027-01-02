use super::real_fill::{fill_item, fill_listing, FillFacts};
use super::*;

const HEAD: &str = "1111111111111111111111111111111111111111";
const CONTEXTS: &str = "/commits/nodes/0/commit/statusCheckRollup/contexts";

#[derive(Clone, Copy)]
enum Readiness {
    Paged,
    PageBudget,
    Pending,
    StatusSuccess,
    StatusDenied,
    NoOwnerRule,
    LegacySuccess,
    LegacyFailure,
    LegacyRequiredUnread,
    ClassicLegacyFailure,
    NeitherRuleReadable,
    MintGranted,
    MintFallback,
    MintFallbackDenied,
    StatusFailure,
    StatusPending,
    StatusContexts,
    ClassicOnly,
    PageDenied,
    OtherMintRefusal,
    RefreshedMintFallback,
    PartialMintFallback,
}

fn check_run(name: &str, required: bool, at: &str) -> Value {
    json!({"__typename": "CheckRun", "name": name, "isRequired": required,
        "status": "COMPLETED", "conclusion": "SUCCESS", "completedAt": at})
}

fn head(at: &str) -> Value {
    json!({"headRefOid": HEAD, "mergeStateStatus": "BLOCKED",
        "latestOpinionatedReviews": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "state": "APPROVED", "submittedAt": at,
            "author": {"__typename": "Bot", "login": "example-reviewer"}, "commit": {"oid": HEAD}}]},
        "commits": {"nodes": [{"commit": {"oid": HEAD, "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": false, "endCursor": null},
            "nodes": [check_run("private-names", false, at), check_run("merge-window", false, at)]}}}}]}})
}

fn rules() -> Value {
    json!([{"type": "pull_request", "parameters": {"require_code_owner_review": true}},
        {"type": "required_status_checks", "parameters": {"required_status_checks": [
            {"context": "ci-ok"}, {"context": "pr-title"}]}}])
}

fn readiness_fill(case: Readiness) -> Result<(Fixture, Output, support::fake_http::FakeHttp)> {
    let fixture = Fixture::new("readiness-fill", true)?;
    let budget = if matches!(case, Readiness::PageBudget) {
        2
    } else {
        10
    };
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}installations = [1000002]\nfacts_query_budget = {budget}\n",
            config()
        ),
    )?;
    let api = support::fake_http::FakeHttp::start()?;
    fill_listing(&api, &[1_000_002], FillFacts::Complete)?;
    mint_readiness(&api, case)?;
    api.json("/repos/example-org/tasks/issues", 200, "[]")?;
    let at = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();
    let answer = readiness_item(case, &at)?;
    api.json("/graphql", 200, &answer.to_string())?;
    let rules_path = "/repos/example-org/tasks/rules/branches/main";
    if matches!(case, Readiness::NeitherRuleReadable) {
        api.json(
            rules_path,
            403,
            r#"{"message":"Resource not accessible by integration"}"#,
        )?;
    } else {
        api.json(
            rules_path,
            200,
            &if matches!(case, Readiness::NoOwnerRule | Readiness::ClassicOnly) {
                json!([])
            } else if matches!(
                case,
                Readiness::LegacySuccess
                    | Readiness::LegacyFailure
                    | Readiness::LegacyRequiredUnread
                    | Readiness::ClassicLegacyFailure
            ) {
                json!([{"type":"pull_request", "parameters":{"require_code_owner_review":true}}])
            } else {
                rules()
            }
            .to_string(),
        )?;
    }
    api.json("/repos/example-org/tasks/branches/main/protection", 403,
        r#"{"message":"Resource not accessible by integration","documentation_url":"https://docs.github.com/rest/branches/branch-protection#get-branch-protection","status":"403"}"#)?;
    readiness_heads(&api, case, &at)?;
    let seed = fixture.write("seed.txt", "github:example-org/tasks#1\n")?;
    let output = fixture
        .driver_command(
            Path::new(env!("CARGO_BIN_EXE_ctx")),
            &["--fill-runs", "1", "--seed", &seed.display().to_string()],
            None,
        )
        .env("CTX_GITHUB_API", api.url(""))
        .env("CTX_GITHUB_EVENTS_URL", support::fake_lane::url()?)
        .env(
            "CTX_CREDENTIAL_GITHUB_APP",
            support::fake_github::FakeGithub::app_credential(),
        )
        .env_remove("CTX_SECRET_GITHUB_APP")
        .env_remove("CTX_CREDENTIAL_GITHUB_APP_FILE")
        .env_remove("CTX_SECRET_GITHUB_TOKENS")
        .output()?;
    Ok((fixture, output, api))
}

fn readiness_item(case: Readiness, at: &str) -> Result<Value> {
    let mut item = fill_item(1, at, true);
    *item
        .pointer_mut("/timelineItems/nodes/0/actor")
        .context("request actor")? = json!({"__typename": "Bot", "login": "example-implementer"});
    let mut answer = json!({"data": {"repository": {"i0": item}}});
    if matches!(case, Readiness::ClassicOnly) {
        *answer
            .pointer_mut("/data/repository/i0/baseRef")
            .context("classic rule")? = json!({"branchProtectionRule": {"requiresCodeOwnerReviews": true,
                "requiredStatusCheckContexts": ["ci-ok", "pr-title"]}});
    }
    if matches!(case, Readiness::ClassicLegacyFailure) {
        *answer
            .pointer_mut("/data/repository/i0/baseRef")
            .context("classic rule")? = json!({"branchProtectionRule": {"requiresCodeOwnerReviews": true,
                "requiredStatusCheckContexts": ["legacy-ci"]}});
    }
    if matches!(case, Readiness::NoOwnerRule) {
        *answer
            .pointer_mut("/data/repository/i0/reviewDecision")
            .context("decision")? = Value::Null;
    }
    if matches!(
        case,
        Readiness::LegacySuccess
            | Readiness::LegacyFailure
            | Readiness::LegacyRequiredUnread
            | Readiness::NeitherRuleReadable
    ) {
        answer.as_object_mut().context("answer")?.insert(
            "errors".into(),
            json!([{
            "type": "FORBIDDEN", "path": ["repository", "i0", "baseRef", "branchProtectionRule"],
            "message": "Resource not accessible by integration"}]),
        );
    }
    Ok(answer)
}

fn person_line(fixture: &Fixture) -> Result<Value> {
    std::fs::read_to_string(fixture.path("out/fill-1.log"))?
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line.get("item").and_then(Value::as_str) == Some("github:example-org/tasks#1"))
        .context("review-request line for the read item")
}

#[test]
fn the_real_cli_reads_all_121_contexts_before_readiness() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::Paged)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(person_line(&fixture)?.get("verdict"), Some(&json!("ready")));
    let requests = api.requests()?;
    let pages: Vec<Value> = requests
        .iter()
        .filter(|r| r.path == "/graphql")
        .map(|r| serde_json::from_str(&r.body))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(pages.len(), 3);
    assert!(pages
        .last()
        .and_then(|q| q.get("variables"))
        .is_some_and(|v| v.to_string().contains("MTAw")));
    Ok(())
}

#[test]
fn the_real_cli_context_pagination_respects_the_facts_budget() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::PageBudget)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.contains("graphql-budget"));
    assert_eq!(api.hits("/graphql")?, 2);
    Ok(())
}

#[test]
fn the_real_cli_readable_empty_statuses_are_pending_not_unknown() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::Pending)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let line = person_line(&fixture)?;
    assert_eq!(line.get("verdict"), Some(&json!("waiting")));
    assert_eq!(line.get("why"), Some(&json!("required-check-pending")));
    assert_eq!(line.get("checks"), Some(&json!(["ci-ok", "pr-title"])));
    assert_eq!(
        api.hits(&format!("/repos/example-org/tasks/commits/{HEAD}/status"))?,
        1
    );
    Ok(())
}

#[test]
fn the_real_cli_reads_successful_required_commit_statuses() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::StatusSuccess)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(person_line(&fixture)?.get("verdict"), Some(&json!("ready")));
    assert_eq!(
        api.hits(&format!("/repos/example-org/tasks/commits/{HEAD}/status"))?,
        1
    );
    Ok(())
}

#[test]
fn the_real_cli_unread_required_commit_statuses_remain_unknown() -> Result<()> {
    let (fixture, output, _) = readiness_fill(Readiness::StatusDenied)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?
        .contains("unread-required-statuses"));
    assert_eq!(
        person_line(&fixture)?.get("verdict"),
        Some(&json!("waiting"))
    );
    Ok(())
}

#[test]
fn the_real_cli_null_decision_on_an_unprotected_base_is_a_known_wait() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::NoOwnerRule)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(
        person_line(&fixture)?.get("why"),
        Some(&json!("no-code-owner-rule"))
    );
    assert_eq!(api.hits("/graphql")?, 1);
    Ok(())
}

#[test]
fn the_real_cli_unread_classic_and_passing_required_legacy_status_is_ready() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::LegacySuccess)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(person_line(&fixture)?.get("verdict"), Some(&json!("ready")));
    assert_eq!(
        api.hits(&format!("/repos/example-org/tasks/commits/{HEAD}/status"))?,
        0
    );
    Ok(())
}

#[test]
fn the_real_cli_unread_classic_and_failing_required_legacy_status_is_waiting() -> Result<()> {
    let (fixture, output, _) = readiness_fill(Readiness::LegacyFailure)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let line = person_line(&fixture)?;
    assert_eq!(line.get("verdict"), Some(&json!("waiting")));
    assert_eq!(line.get("why"), Some(&json!("checks")));
    Ok(())
}

#[test]
fn the_real_cli_an_unread_legacy_requirement_is_unknown_never_ready() -> Result<()> {
    let (fixture, output, _) = readiness_fill(Readiness::LegacyRequiredUnread)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.contains("incomplete-facts"));
    assert_eq!(
        person_line(&fixture)?.get("verdict"),
        Some(&json!("waiting"))
    );
    Ok(())
}

#[test]
fn the_real_cli_readable_failing_classic_requirement_is_waiting() -> Result<()> {
    let (fixture, output, _) = readiness_fill(Readiness::ClassicLegacyFailure)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let line = person_line(&fixture)?;
    assert_eq!(line.get("verdict"), Some(&json!("waiting")));
    assert_eq!(line.get("why"), Some(&json!("checks")));
    Ok(())
}

#[test]
fn the_real_cli_neither_readable_rule_keeps_readiness_unknown() -> Result<()> {
    let (fixture, output, _) = readiness_fill(Readiness::NeitherRuleReadable)?;
    assert_eq!(output.status.code(), Some(1));
    assert!(
        std::fs::read_to_string(fixture.path("out/report.txt"))?.contains("unread-branch-rules")
    );
    Ok(())
}

fn mint_readiness(api: &support::fake_http::FakeHttp, case: Readiness) -> Result<()> {
    let path = "/app/installations/1000002/access_tokens";
    let mut permissions =
        json!({"metadata":"read", "contents":"read", "issues":"read", "pull_requests":"read"});
    let fallback = matches!(
        case,
        Readiness::MintFallback
            | Readiness::MintFallbackDenied
            | Readiness::RefreshedMintFallback
            | Readiness::PartialMintFallback
    );
    if !fallback {
        permissions.as_object_mut().context("permissions")?.extend([
            ("checks".into(), json!("read")),
            ("statuses".into(), json!("read")),
        ]);
    }
    if matches!(case, Readiness::PartialMintFallback) {
        permissions
            .as_object_mut()
            .context("permissions")?
            .insert("checks".into(), json!("read"));
    }
    let success = json!({"token":"ghs_fixture",
        "expires_at": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
        "permissions": permissions});
    let refusal = json!({"message":"The permissions requested are not granted to this installation.",
        "documentation_url":"https://docs.github.com/rest/apps/apps#create-an-installation-access-token-for-an-app"});
    if matches!(case, Readiness::RefreshedMintFallback) {
        let first = json!({"token":"ghs_fixture",
            "expires_at": (chrono::Utc::now() + chrono::Duration::minutes(2)).to_rfc3339(),
            "permissions":{"metadata":"read","contents":"read","issues":"read","pull_requests":"read",
                "statuses":"read","checks":"read"}});
        api.json(path, 201, &first.to_string())?;
        api.then_json(path, 422, &refusal.to_string())?;
        api.then_json(path, 201, &success.to_string())?;
    } else if fallback {
        api.json(path, 422, &refusal.to_string())?;
        api.then_json(path, 201, &success.to_string())?;
    } else {
        api.json(path, 201, &success.to_string())?;
    }
    if matches!(case, Readiness::OtherMintRefusal) {
        api.json(path, 422, &refusal.to_string())?;
        api.then_json(path, 422, r#"{"message":"Validation Failed","errors":[{"field":"repositories","code":"invalid"}]}"#)?;
    }
    Ok(())
}

#[test]
fn the_real_cli_mints_all_readiness_permissions_and_reports_only_grants() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::MintGranted)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    let requests = api.requests()?;
    let mint = requests
        .iter()
        .find(|r| r.path.ends_with("/access_tokens"))
        .context("mint")?;
    let body: Value = serde_json::from_str(&mint.body)?;
    assert_eq!(body.pointer("/permissions/statuses"), Some(&json!("read")));
    assert_eq!(body.pointer("/permissions/checks"), Some(&json!("read")));
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("token permissions granted:"))
            .count(),
        1,
        "{log}"
    );
    assert!(log.contains("\"statuses\":\"read\""), "{log}");
    assert!(log.contains("\"checks\":\"read\""), "{log}");
    assert!(!log.contains("ghs_fixture"), "{log}");
    Ok(())
}

#[test]
fn the_real_cli_permission_refusal_falls_back_but_never_marks_ready() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::MintFallback)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?
        .contains("unread-required-statuses"));
    let requests = api.requests()?;
    let minted: Vec<Value> = requests
        .iter()
        .filter(|r| r.path.ends_with("/access_tokens"))
        .map(|r| serde_json::from_str(&r.body))
        .collect::<std::result::Result<_, _>>()?;
    assert_eq!(minted.len(), 2);
    assert_eq!(
        minted
            .first()
            .and_then(|m| m.pointer("/permissions/statuses")),
        Some(&json!("read"))
    );
    assert!(minted
        .last()
        .and_then(|m| m.pointer("/permissions/statuses"))
        .is_none());
    assert!(minted
        .last()
        .and_then(|m| m.pointer("/permissions/checks"))
        .is_none());
    assert_eq!(
        person_line(&fixture)?.get("verdict"),
        Some(&json!("waiting"))
    );
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("token mint lacks permissions: checks, statuses"))
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("token permissions granted:"))
            .count(),
        1,
        "{log}"
    );
    assert!(!log.contains("ghs_fixture"), "{log}");
    Ok(())
}

#[test]
fn the_real_cli_status_denial_after_base_mint_counts_unread_facts() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::MintFallbackDenied)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?
        .contains("unread-required-statuses"));
    assert_eq!(
        api.hits(&format!("/repos/example-org/tasks/commits/{HEAD}/status"))?,
        1
    );
    assert_eq!(api.hits("/app/installations/1000002/access_tokens")?, 2);
    Ok(())
}

fn readiness_heads(api: &support::fake_http::FakeHttp, case: Readiness, at: &str) -> Result<()> {
    let mut first = head(at);
    if matches!(
        case,
        Readiness::Paged | Readiness::PageBudget | Readiness::PageDenied
    ) {
        *first.pointer_mut(CONTEXTS).context("contexts")? = json!({"totalCount": 121,
            "pageInfo": {"hasNextPage": true, "hasPreviousPage": false, "endCursor": "MTAw"},
            "nodes": (0..100).map(|n| check_run(&format!("check-{n}"), false, at)).collect::<Vec<_>>()});
    } else if matches!(
        case,
        Readiness::LegacySuccess
            | Readiness::LegacyFailure
            | Readiness::LegacyRequiredUnread
            | Readiness::ClassicLegacyFailure
            | Readiness::NeitherRuleReadable
            | Readiness::MintGranted
            | Readiness::MintFallback
            | Readiness::ClassicOnly
            | Readiness::RefreshedMintFallback
    ) {
        *first
            .pointer_mut(&format!("{CONTEXTS}/nodes"))
            .context("checks")? = json!([
            check_run("ci-ok", true, at),
            check_run("pr-title", true, at)
        ]);
    }
    add_legacy_contexts(&mut first, case, at)?;
    api.then_json(
        "/graphql",
        200,
        &json!({"data": {"repository": {"i0": first}}}).to_string(),
    )?;
    if matches!(
        case,
        Readiness::Paged | Readiness::PageBudget | Readiness::PageDenied
    ) {
        let mut last = head(at);
        let mut checks: Vec<Value> = (100..119)
            .map(|n| check_run(&format!("check-{n}"), false, at))
            .collect();
        checks.extend([
            check_run("ci-ok", true, at),
            check_run("pr-title", true, at),
        ]);
        *last.pointer_mut(CONTEXTS).context("contexts")? = json!({"totalCount": 121,
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": true, "endCursor": "MTIx"}, "nodes": checks});
        api.then_json(
            "/graphql",
            if matches!(case, Readiness::PageDenied) {
                403
            } else {
                200
            },
            &json!({"data": {"repository": {"i0": last}}}).to_string(),
        )?;
    }
    let statuses = if matches!(
        case,
        Readiness::StatusSuccess
            | Readiness::StatusFailure
            | Readiness::StatusPending
            | Readiness::StatusContexts
    ) {
        let state = match case {
            Readiness::StatusFailure => "failure",
            Readiness::StatusPending => "pending",
            _ => "success",
        };
        json!({"state": state, "total_count": 2, "statuses": [
            {"context": "ci-ok", "state": state, "updated_at": at},
            {"context": "pr-title", "state": "success", "updated_at": at}]})
    } else if matches!(case, Readiness::ClassicLegacyFailure) {
        json!({"state":"failure", "total_count":1,
            "statuses":[{"context":"legacy-ci", "state":"failure", "updated_at":at}]})
    } else {
        json!({"state": "pending", "total_count": 0, "statuses": []})
    };
    api.json(
        &format!("/repos/example-org/tasks/commits/{HEAD}/status"),
        if matches!(
            case,
            Readiness::StatusDenied | Readiness::MintFallbackDenied
        ) {
            403
        } else {
            200
        },
        &statuses.to_string(),
    )?;
    Ok(())
}

#[test]
fn the_real_cli_readable_pending_and_failed_statuses_are_known_waits() -> Result<()> {
    for (case, reason) in [
        (Readiness::StatusFailure, "checks"),
        (Readiness::StatusPending, "required-check-pending"),
    ] {
        let (fixture, output, _) = readiness_fill(case)?;
        assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
        let line = person_line(&fixture)?;
        assert_eq!(line.get("verdict"), Some(&json!("waiting")));
        assert_eq!(line.get("why"), Some(&json!(reason)));
    }
    Ok(())
}

#[test]
fn the_real_cli_reads_required_status_contexts_from_the_rollup() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::StatusContexts)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(person_line(&fixture)?.get("verdict"), Some(&json!("ready")));
    assert_eq!(
        api.hits(&format!("/repos/example-org/tasks/commits/{HEAD}/status"))?,
        0
    );
    Ok(())
}

#[test]
fn the_real_cli_classic_only_readable_protection_is_sufficient() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::ClassicOnly)?;
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert_eq!(person_line(&fixture)?.get("verdict"), Some(&json!("ready")));
    assert_eq!(
        api.hits("/repos/example-org/tasks/branches/main/protection")?,
        0
    );
    Ok(())
}

#[test]
fn the_real_cli_unreadable_context_continuation_is_unknown() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::PageDenied)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.contains("incomplete-facts"));
    assert_eq!(api.hits("/graphql")?, 3);
    Ok(())
}

#[test]
fn the_real_cli_unrelated_base_mint_refusal_is_not_retried_again() -> Result<()> {
    let (_, output, api) = readiness_fill(Readiness::OtherMintRefusal)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(api.hits("/app/installations/1000002/access_tokens")?, 2);
    Ok(())
}

#[test]
fn the_real_cli_reports_a_permission_refusal_after_an_earlier_successful_mint() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::RefreshedMintFallback)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?
        .contains("unread-required-statuses"));
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    assert_eq!(api.hits("/app/installations/1000002/access_tokens")?, 3);
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("token permissions granted:"))
            .count(),
        1,
        "{log}"
    );
    assert_eq!(
        log.lines()
            .filter(|l| l.contains("token mint lacks permissions: checks, statuses"))
            .count(),
        1,
        "{log}"
    );
    Ok(())
}

#[test]
fn the_real_cli_reports_missing_optional_permissions_from_grants_not_error_text() -> Result<()> {
    let (fixture, output, api) = readiness_fill(Readiness::PartialMintFallback)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert_eq!(api.hits("/app/installations/1000002/access_tokens")?, 2);
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    let missing: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("token mint lacks permissions:"))
        .collect();
    assert_eq!(missing.len(), 1, "{log}");
    assert!(
        missing
            .first()
            .is_some_and(|line| line.ends_with("permissions: statuses")),
        "{log}"
    );
    assert!(log.contains("\"checks\":\"read\""), "{log}");
    assert!(!log.contains("ghs_fixture"), "{log}");
    Ok(())
}

fn add_legacy_contexts(first: &mut Value, case: Readiness, at: &str) -> Result<()> {
    let legacy = |name: &str, state: &str| {
        json!({
        "__typename":"StatusContext", "context":name, "state":state,
        "isRequired":true, "createdAt":at})
    };
    let checks = first
        .pointer_mut(&format!("{CONTEXTS}/nodes"))
        .and_then(Value::as_array_mut)
        .context("contexts")?;
    if matches!(case, Readiness::StatusContexts) {
        *checks = vec![legacy("ci-ok", "SUCCESS"), legacy("pr-title", "SUCCESS")];
    } else if matches!(
        case,
        Readiness::LegacySuccess
            | Readiness::LegacyFailure
            | Readiness::LegacyRequiredUnread
            | Readiness::ClassicLegacyFailure
    ) {
        let state = if matches!(case, Readiness::LegacySuccess) {
            "SUCCESS"
        } else {
            "FAILURE"
        };
        let mut node = legacy("legacy-ci", state);
        if matches!(case, Readiness::LegacyRequiredUnread) {
            node.as_object_mut()
                .context("legacy context")?
                .remove("isRequired");
        }
        checks.push(node);
    }
    Ok(())
}
