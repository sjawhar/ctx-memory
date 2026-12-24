//! The driver's fill through the real `ctx fetch` against a fake GitHub, and the fill's reading
//! of the facts-unread lines.

use ctx_memory::source::github::UnreadReason;

use super::*;

#[derive(Clone, Copy, Debug)]
pub(super) enum FillFacts {
    Complete,
    Budget,
    Unanswered,
    RestBudget,
    Incomplete,
    ThrottledListing,
    UnidentifiedRepository,
    UnreadWatch,
    /// Code-owner requests on a base branch whose rules cannot be read.
    BranchRules,
    /// Code-owner requests on a base branch whose ruleset requires a workflow, a gate the
    /// source does not read.
    UnreadGate,
    /// Code-owner requests whose head lacks the required check, and whose commit statuses
    /// GitHub does not answer.
    RequiredStatuses,
    /// Code-owner requests whose head GitHub answers is not the pull request's head.
    NoHeadFacts,
    /// Requests to the person that no timeline event asked for.
    NoRequestEvent,
    /// An issues listing that leaves the installation's rate limit under the floor.
    RateLimit,
    /// An issues listing GitHub refuses to protect its rate limit.
    Throttled,
}

impl FillFacts {
    /// Whether the fill reads the heads of code-owner requests, a second fact query.
    const fn reads_heads(self) -> bool {
        matches!(self, Self::RequiredStatuses | Self::NoHeadFacts)
    }
}

/// The head of every pull request a real fill reads.
pub(super) const FILL_HEAD: &str = "1111111111111111111111111111111111111111";

/// The head GitHub answers for a pull request at `oid`, whose one check, `check`, passed.
pub(super) fn fill_head(oid: &str, check: &str, at: &str) -> Value {
    let page = json!({"hasNextPage": false, "hasPreviousPage": false});
    json!({
        "headRefOid": oid,
        "mergeStateStatus": "BLOCKED",
        "latestOpinionatedReviews": {"pageInfo": page, "nodes": []},
        "commits": {"nodes": [{"commit": {"oid": oid, "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": false, "endCursor": null},
            "nodes": [{"__typename": "CheckRun", "name": check, "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": at, "isRequired": true}],
        }}}}]},
    })
}

fn real_github_fill(facts: FillFacts) -> Result<(Fixture, Output)> {
    let fixture = Fixture::new("real-github-fill", true)?;
    let budget = if matches!(facts, FillFacts::Unanswered) || facts.reads_heads() {
        60
    } else {
        1
    };
    let rest_budget = if matches!(facts, FillFacts::RestBudget) {
        1
    } else {
        600
    };
    let installations: &[u64] = if matches!(facts, FillFacts::ThrottledListing) {
        &[1_000_002, 1_000_003]
    } else {
        &[1_000_002]
    };
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}installations = {installations:?}\nfacts_query_budget = {budget}\nrequest_budget = {rest_budget}\n",
            config()
        ),
    )?;
    let api = support::fake_http::FakeHttp::start()?;
    fill_listing(&api, installations, facts)?;
    if matches!(facts, FillFacts::UnreadWatch) {
        std::fs::create_dir_all(fixture.path("share/sources/github"))?;
        fixture.write("share/sources/github/watch.json", "{unreadable")?;
    }
    fill_issues(&api, facts)?;
    fill_facts(&api, facts)?;
    let end = if matches!(facts, FillFacts::Budget | FillFacts::Unanswered) {
        11
    } else {
        10
    };
    let mut seed = String::new();
    for number in 1..=end {
        writeln!(seed, "github:example-org/tasks#{number}")?;
    }
    let seed = fixture.write("seed.txt", &seed)?;
    let seed_text = seed.display().to_string();
    let fill = ["--fill-runs", "1"];
    let seeded = ["--fill-runs", "1", "--seed", seed_text.as_str()];
    let arguments = if matches!(facts, FillFacts::UnreadWatch) {
        fill.as_slice()
    } else {
        seeded.as_slice()
    };
    let output = fixture
        .driver_command(Path::new(env!("CARGO_BIN_EXE_ctx")), arguments, None)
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
    let expected = usize::from(!matches!(facts, FillFacts::UnreadWatch));
    assert_eq!(
        api.hits("/app/installations/1000002/access_tokens")?,
        expected,
        "{facts:?}"
    );
    assert_eq!(
        api.hits("/graphql")?,
        if matches!(facts, FillFacts::Throttled) {
            // A second secondary limit stops the run before it can ask for item facts.
            0
        } else if matches!(facts, FillFacts::Unanswered) || facts.reads_heads() {
            2
        } else {
            expected
        },
        "{facts:?}"
    );
    Ok((fixture, output))
}

#[test]
fn the_real_cli_fact_budget_warning_makes_the_driver_unknown() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Budget)?;
    let fill = std::fs::read_to_string(fixture.path("out/fill-1.json"))?;
    assert!(fill.contains("GraphQL fact budget ran out"), "{fill}");
    assert!(!std::fs::read_to_string(fixture.path("out/fill-1.log"))?
        .contains("GraphQL fact budget ran out"));
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unanswered_fact_warning_makes_the_driver_unknown() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Unanswered)?;
    let fill = std::fs::read_to_string(fixture.path("out/fill-1.json"))?;
    assert!(fill.contains("did not answer the facts"), "{fill}");
    assert!(!std::fs::read_to_string(fixture.path("out/fill-1.log"))?
        .contains("did not answer the facts"));
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(std::fs::read_to_string(fixture.path("out/report.txt"))?.starts_with("UNKNOWN:"));
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_complete_fact_fill_passes_the_driver() -> Result<()> {
    let (_, output) = real_github_fill(FillFacts::Complete)?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    Ok(())
}

/// When a fill's items changed: an hour ago.
pub(super) fn fill_time() -> String {
    (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339()
}

/// The issues listing of a fill: empty, or one issue that leaves the rate limit under the
/// floor, or a refusal to protect the rate limit.
fn fill_issues(api: &support::fake_http::FakeHttp, facts: FillFacts) -> Result<()> {
    let path = "/repos/example-org/tasks/issues";
    match facts {
        FillFacts::RateLimit => api.json_with_headers(
            path,
            200,
            &[
                ("x-ratelimit-remaining", "1"),
                ("x-ratelimit-resource", "core"),
            ],
            &json!([{"number": 1, "title": "Review the change", "state": "open",
                "user": {"login": "ada", "id": 1, "type": "User"}, "updated_at": fill_time(),
                "html_url": "https://github.com/example-org/tasks/issues/1"}])
            .to_string(),
        ),
        FillFacts::Throttled => api.json_with_headers(
            path,
            429,
            &[("retry-after", "0")],
            r#"{"message":"slow down"}"#,
        ),
        _ => api.json(path, 200, "[]"),
    }
}

/// What GitHub's GraphQL API answers a fill: the facts of items 1 to 10, then their heads
/// when the fill reads them, or a refusal when the fill is to leave facts unanswered.
pub(super) fn fill_facts(api: &support::fake_http::FakeHttp, facts: FillFacts) -> Result<()> {
    let at = fill_time();
    let code_owner = matches!(
        facts,
        FillFacts::RestBudget | FillFacts::BranchRules | FillFacts::UnreadGate
    ) || facts.reads_heads();
    if matches!(facts, FillFacts::UnreadGate) {
        api.json(
            "/repos/example-org/tasks/rules/branches/main",
            200,
            &json!([
                {"type": "pull_request", "parameters": {"require_code_owner_review": true}},
                {"type": "workflows", "parameters": {"workflows": [{
                    "path": ".github/workflows/required.yml", "repository_id": 1001,
                }]}},
            ])
            .to_string(),
        )?;
    }
    let mut aliases = serde_json::Map::new();
    let mut heads = serde_json::Map::new();
    for index in 0..10 {
        let mut item = fill_item(index + 1, &at, code_owner);
        if index == 0 && matches!(facts, FillFacts::Incomplete) {
            *item
                .pointer_mut("/reviewRequests/pageInfo/hasNextPage")
                .context("request page info")? = json!(true);
        }
        if matches!(facts, FillFacts::NoRequestEvent) {
            *item
                .pointer_mut("/timelineItems/nodes")
                .context("timeline")? = json!([]);
        }
        if facts.reads_heads() {
            *item.get_mut("baseRef").context("base ref")? = json!({"branchProtectionRule": {
                "requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}});
        }
        aliases.insert(format!("i{index}"), item);
        let head = if matches!(facts, FillFacts::RequiredStatuses) {
            fill_head(FILL_HEAD, "lint", &at)
        } else {
            fill_head("2222222222222222222222222222222222222222", "test", &at)
        };
        heads.insert(format!("i{index}"), head);
    }
    api.json(
        "/graphql",
        200,
        &json!({"data": {"repository": aliases}}).to_string(),
    )?;
    if facts.reads_heads() {
        api.then_json(
            "/graphql",
            200,
            &json!({"data": {"repository": heads}}).to_string(),
        )?;
    }
    if matches!(facts, FillFacts::Unanswered) {
        api.then_json(
            "/graphql",
            200,
            &json!({
                "data": null, "errors": [{"type": "FORBIDDEN", "message": "facts unavailable"}],
            })
            .to_string(),
        )?;
    }
    Ok(())
}

pub(super) fn fill_item(number: u64, at: &str, code_owner: bool) -> Value {
    let reviewer = json!({"__typename": "User", "login": "example-person"});
    json!({
        "__typename": "PullRequest", "number": number, "state": "OPEN",
        "isDraft": false, "title": "Review the change",
        "url": format!("https://github.com/example-org/tasks/pull/{number}"),
        "headRefOid": FILL_HEAD,
        "baseRefName": "main", "baseRef": null, "reviewDecision": "REVIEW_REQUIRED",
        "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": []},
        "reviewRequests": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "asCodeOwner": code_owner, "requestedReviewer": reviewer,
        }]},
        "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "__typename": "ReviewRequestedEvent", "createdAt": at,
            "actor": {"__typename": "User", "login": "ada"}, "requestedReviewer": reviewer,
        }]},
    })
}

#[test]
fn the_real_cli_rest_budget_leaves_counted_unread_facts_and_fails_the_driver() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::RestBudget)?;
    let log = std::fs::read_to_string(fixture.path("out/fill-1.log"))?;
    assert!(log.contains("\"why\":\"incomplete-facts\""), "{log}");
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("10 item(s); reason=rest-budget"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_incomplete_item_leaves_counted_unread_facts_and_fails_the_driver() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::Incomplete)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("1 item(s); reason=incomplete-facts"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

/// A stopped REST feed, whose item count is unknown, never passes. A spent request budget is
/// fetched again and is unknown once `--fill-runs` is reached; a rate limit is unknown at once.
#[test]
fn an_exhausted_rest_feed_budget_cannot_pass_with_an_unknown_item_count() -> Result<()> {
    for (reason, warning, fetches, header) in [
        (
            UnreadReason::RestBudget,
            "the run'\"'\"'s request budget ran out; the next fetch continues from the issues after #42",
            2,
            "UNKNOWN: the fill run limit was reached with GitHub facts unread",
        ),
        (
            UnreadReason::RestRateLimit,
            "GitHub'\"'\"'s remaining rate limit is low; its cursor is held for the next fetch",
            1,
            "UNKNOWN: GitHub left facts unread",
        ),
    ] {
        let name = reason.name();
        let fixture = Fixture::new("rest-feed-gap", true)?;
        let calls = fixture.path("calls.log");
        let fake = fake_ctx(
            &fixture.root,
            &calls,
            &format!(
                "echo 'warning: source github stream github:example-org/tasks: github:example-org/tasks: {warning}'; echo '{}' >&2; echo '{REQUEST_LINE}' >&2",
                unread_line(
                    Some("github:example-org/tasks"),
                    name,
                    None,
                    reason.retryable()
                )
            ),
        )?;
        let output = fixture.driver(&fake, &["--fill-runs", "2"], None)?;
        assert_eq!(output.status.code(), Some(1), "{name}: {}", stdout(&output));
        let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
        assert!(
            report.starts_with(&format!("{header}\n")),
            "{name}: {report}"
        );
        assert!(
            report.lines().any(|line| line
                == format!("github:example-org/tasks: item count unknown; reason={name}")),
            "{name}: {report}"
        );
        let calls = logged(&calls)?;
        assert_eq!(
            calls.iter().filter(|call| call.contains(" fetch ")).count(),
            fetches,
            "{name}: {calls:?}"
        );
        assert!(
            !calls.iter().any(|call| call.contains(" eligible ")),
            "{name}: {calls:?}"
        );
        assert!(!fixture.path("out/rows.jsonl").exists(), "{name}");
    }
    Ok(())
}

pub(super) fn fill_listing(
    api: &support::fake_http::FakeHttp,
    installations: &[u64],
    facts: FillFacts,
) -> Result<()> {
    for installation in installations {
        api.json(
            &format!("/app/installations/{installation}/access_tokens"),
            201,
            &json!({
                "token": "ghs_fixture",
                "expires_at": (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339(),
            })
            .to_string(),
        )?;
    }
    let mut repositories = vec![json!({
        "id": 1001, "full_name": "example-org/tasks", "default_branch": "main",
    })];
    if matches!(facts, FillFacts::UnidentifiedRepository) {
        repositories.push(json!({
            "full_name": "example-org/unidentified", "default_branch": "main",
        }));
    }
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": repositories.len(), "repositories": repositories,
        })
        .to_string(),
    )?;
    if matches!(facts, FillFacts::ThrottledListing) {
        api.then_json_with_headers(
            "/installation/repositories",
            403,
            &[("x-ratelimit-remaining", "0")],
            r#"{"message":"slow down"}"#,
        )?;
    }
    Ok(())
}

#[test]
fn the_real_cli_throttled_listing_is_unknown_beside_a_readable_installation() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::ThrottledListing)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=unread-repository-listing"),
        "{report}"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unidentified_repository_is_unknown_beside_a_readable_repository() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::UnidentifiedRepository)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=missing-repository-id"),
        "{report}"
    );
    assert!(!report.contains("example-org/unidentified"), "{report}");
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn the_real_cli_unreadable_watch_reports_unknown_without_replacing_the_file() -> Result<()> {
    let (fixture, output) = real_github_fill(FillFacts::UnreadWatch)?;
    assert_eq!(output.status.code(), Some(1), "{}", stdout(&output));
    assert!(
        fixture.path("out/report.txt").is_file(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert!(report.starts_with("UNKNOWN:"), "{report}");
    assert!(
        report.contains("item count unknown; reason=unread-watch-list"),
        "{report}"
    );
    assert_eq!(
        std::fs::read(fixture.path("work/data/sources/github/watch.json"))?,
        b"{unreadable"
    );
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}

#[test]
fn every_unread_reason_the_real_cli_logs_makes_the_driver_unknown() -> Result<()> {
    let tasks = "github:example-org/tasks";
    for (facts, expected) in [
        (
            FillFacts::Budget,
            format!("{tasks}: 1 item(s); reason=graphql-budget"),
        ),
        (
            FillFacts::Incomplete,
            format!("{tasks}: 1 item(s); reason=incomplete-facts"),
        ),
        (
            FillFacts::UnidentifiedRepository,
            "item count unknown; reason=missing-repository-id".to_owned(),
        ),
        (
            FillFacts::NoHeadFacts,
            format!("{tasks}: 10 item(s); reason=no-head-facts"),
        ),
        (
            FillFacts::NoRequestEvent,
            format!("{tasks}: 10 item(s); reason=no-request-event"),
        ),
        (
            FillFacts::RestBudget,
            format!("{tasks}: 10 item(s); reason=rest-budget"),
        ),
        (
            FillFacts::RateLimit,
            format!("{tasks}: item count unknown; reason=rest-rate-limit"),
        ),
        (
            FillFacts::Throttled,
            format!("{tasks}: item count unknown; reason=rest-throttled"),
        ),
        (
            FillFacts::Unanswered,
            format!("{tasks}: 1 item(s); reason=unanswered-query"),
        ),
        (
            FillFacts::BranchRules,
            format!("{tasks}: 10 item(s); reason=unread-branch-rules"),
        ),
        (
            FillFacts::UnreadGate,
            format!("{tasks}: item count unknown; reason=unread-gate"),
        ),
        (
            FillFacts::ThrottledListing,
            "item count unknown; reason=unread-repository-listing".to_owned(),
        ),
        (
            FillFacts::RequiredStatuses,
            format!("{tasks}: 10 item(s); reason=unread-required-statuses"),
        ),
        (
            FillFacts::UnreadWatch,
            "item count unknown; reason=unread-watch-list".to_owned(),
        ),
    ] {
        let (fixture, output) = real_github_fill(facts)?;
        let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
        assert_eq!(output.status.code(), Some(1), "{facts:?}: {report}");
        assert!(report.starts_with("UNKNOWN:"), "{facts:?}: {report}");
        assert!(
            report.lines().any(|line| line == expected),
            "{facts:?}: {report}"
        );
        assert!(!fixture.path("out/rows.jsonl").exists(), "{facts:?}");
    }
    Ok(())
}

#[test]
fn the_fill_decides_by_facts_unread_lines_and_never_by_warning_words() -> Result<()> {
    // Every warning the source words about unread facts, and one worded anew, on both
    // channels, with no facts-unread line: nothing is unread, and the check runs.
    let fixture = Fixture::new("prose-ignored", true)?;
    let prose = fixture.write(
        "prose.txt",
        "warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub facts unread: 2 item(s); reason=graphql-budget; the run's GraphQL fact budget ran out\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: the run's request budget ran out; the next fetch continues from the issues after #42\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: the run's request budget does not cover the rest of its issues; its cursor is held for the next fetch\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub's remaining rate limit is low; its cursor is held for the next fetch\n\
         warning: source github stream github:example-org/tasks: github:example-org/tasks: GitHub refused the request to protect its rate limit; its cursor is held for the next fetch\n\
         warning: source github: GitHub facts unread: item count unknown; reason=unread-watch-list; no item facts are read this run\n\
         warning: source github: some facts were left for later, in words no driver knows\n",
    )?;
    let calls = fixture.path("calls.log");
    let fake = fake_ctx(
        &fixture.root,
        &calls,
        &format!(
            "cat '{}'; cat '{}' >&2; echo '{REQUEST_LINE}' >&2",
            prose.display(),
            prose.display()
        ),
    )?;
    let output = fixture.driver(&fake, &[], None)?;
    let fetches = logged(&calls)?
        .into_iter()
        .filter(|call| call.contains(" fetch "))
        .count();
    assert_eq!(fetches, 1);
    assert_eq!(output.status.code(), Some(0), "{}", stdout(&output));
    assert!(!stdout(&output).contains("UNKNOWN:"), "{}", stdout(&output));
    assert!(fixture.path("out/rows.jsonl").exists());

    // Control: a facts-unread line the driver cannot read is unread facts, never retried.
    let fixture = Fixture::new("unreadable-line", true)?;
    let calls = fixture.path("calls.log");
    let fake = fake_ctx(
        &fixture.root,
        &calls,
        &format!(
            "echo '{{\"event\":\"facts-unread\",\"reason\":\"graphql-budget\"}}' >&2; echo '{REQUEST_LINE}' >&2"
        ),
    )?;
    let output = fixture.driver(&fake, &[], None)?;
    let report = std::fs::read_to_string(fixture.path("out/report.txt"))?;
    assert_eq!(output.status.code(), Some(1), "{report}");
    assert!(
        report.contains("item count unknown; reason=unreadable-facts-unread-line"),
        "{report}"
    );
    assert_eq!(logged(&calls)?.len(), 1);
    assert!(!fixture.path("out/rows.jsonl").exists());
    Ok(())
}
