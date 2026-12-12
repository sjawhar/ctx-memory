//! A change a bot wrote, ready and waiting on the person's code-owner review alone, needs the
//! person: the rule decides a request by what the change needs, never by who wrote it.
//!
//! The emulated GitHub holds two such changes of `legion-implementer[bot]` in
//! `example-org/tasks`, each asking the person alone for a code-owner review, approved by
//! someone else at its head, and with every required check passed: #1 on `main`, which a
//! ruleset alone protects, so GitHub answers no review decision and the head's merge state
//! (`BLOCKED`) says the person's review is what the merge waits on; and #2 on `release`, which
//! classic protection protects. The driver's fill reads both as the items its seed puts on the
//! watch list; the issues feed lists nothing new.

use super::real_fill::{fill_head, fill_item, fill_listing, FillFacts, FILL_HEAD};
use super::*;

/// The bot that wrote both changes and asked for their reviews, as GraphQL spells its login.
const BOT: &str = "legion-implementer";
/// The change on the base branch a ruleset alone protects.
const RULESET_ONLY: &str = "github:example-org/tasks#1";
/// The change on the base branch classic protection protects.
const CLASSIC: &str = "github:example-org/tasks#2";

/// The facts of change `number` of [`BOT`], on `base`, whose one pending code-owner request
/// is the person's.
fn bot_change(number: u64, at: &str, base: &str) -> Result<Value> {
    let bot = json!({"__typename": "Bot", "login": BOT});
    let mut item = fill_item(number, at, true);
    *item
        .pointer_mut("/timelineItems/nodes/0/actor")
        .context("request actor")? = bot.clone();
    let fields = item.as_object_mut().context("the change")?;
    fields.insert("author".into(), bot);
    fields.insert("baseRefName".into(), json!(base));
    Ok(item)
}

/// The head of a change, approved at it by someone else, whose one required check, `test`,
/// passed; with `merge_state` as its `mergeStateStatus` when given.
fn approved_head(at: &str, merge_state: Option<&str>) -> Result<Value> {
    let mut head = fill_head(FILL_HEAD, "test", at);
    *head
        .pointer_mut("/latestOpinionatedReviews/nodes")
        .context("reviews")? = json!([{"state": "APPROVED", "submittedAt": at,
            "author": {"__typename": "User", "login": "ada"}, "commit": {"oid": FILL_HEAD}}]);
    if let Some(state) = merge_state {
        head.as_object_mut()
            .context("the head")?
            .insert("mergeStateStatus".into(), json!(state));
    }
    Ok(head)
}

/// Starts the emulated GitHub: installation 1000002 lists `example-org/tasks`, whose issues feed
/// lists nothing new; the item facts of #1 and #2, the rules of their base branches, and their
/// heads, all an hour old.
fn emulated_github() -> Result<support::fake_http::FakeHttp> {
    let api = support::fake_http::FakeHttp::start()?;
    fill_listing(&api, &[1_000_002], FillFacts::Complete)?;
    api.json("/repos/example-org/tasks/issues", 200, "[]")?;
    let at = (chrono::Utc::now() - chrono::Duration::hours(1)).to_rfc3339();

    let mut ruleset_only = bot_change(1, &at, "main")?;
    let fields = ruleset_only.as_object_mut().context("change 1")?;
    fields.insert("baseRef".into(), json!({"branchProtectionRule": null}));
    fields.insert("reviewDecision".into(), Value::Null);
    api.json(
        "/repos/example-org/tasks/rules/branches/main",
        200,
        &json!([
            {"type": "pull_request", "ruleset_source_type": "Repository",
                "ruleset_source": "example-org/tasks", "ruleset_id": 1, "parameters": {
                "dismiss_stale_reviews_on_push": false, "require_code_owner_review": true,
                "require_last_push_approval": false, "required_approving_review_count": 0,
                "required_review_thread_resolution": false}},
            {"type": "required_status_checks", "ruleset_source_type": "Repository",
                "ruleset_source": "example-org/tasks", "ruleset_id": 1, "parameters": {
                "strict_required_status_checks_policy": false,
                "required_status_checks": [{"context": "test"}]}},
        ])
        .to_string(),
    )?;

    let mut classic = bot_change(2, &at, "release")?;
    classic.as_object_mut().context("change 2")?.insert(
        "baseRef".into(),
        json!({"branchProtectionRule": {
                "requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}}),
    );
    api.json("/repos/example-org/tasks/rules/branches/release", 200, "[]")?;

    api.json(
        "/graphql",
        200,
        &json!({"data": {"repository": {"i0": ruleset_only, "i1": classic}}}).to_string(),
    )?;
    api.then_json(
        "/graphql",
        200,
        &json!({"data": {"repository": {
            "i0": approved_head(&at, Some("BLOCKED"))?,
            "i1": approved_head(&at, None)?,
        }}})
        .to_string(),
    )?;
    Ok(api)
}

/// Each pull request the run's head read names, in its order: its number, and whether the read
/// asks GitHub for its merge state.
fn merge_states_asked(api: &support::fake_http::FakeHttp) -> Result<Vec<(u64, bool)>> {
    for request in api.requests()? {
        if request.path != "/graphql" {
            continue;
        }
        let body: Value = serde_json::from_str(&request.body)?;
        let query = body
            .get("query")
            .and_then(Value::as_str)
            .context("a GraphQL request without a query")?;
        if !query.contains("pullRequest(number: ") {
            continue;
        }
        return query
            .split("pullRequest(number: ")
            .skip(1)
            .enumerate()
            .map(|(index, field)| {
                let number = body
                    .pointer(&format!("/variables/i{index}"))
                    .and_then(Value::as_u64)
                    .context("the number of a pull request the head read names")?;
                Ok((number, field.contains("mergeStateStatus")))
            })
            .collect();
    }
    anyhow::bail!("the run read no pull request's head")
}

/// Fails when the rule judges a request by its change's author, as a rule that takes a bot's
/// change for an agent's request would: `expected-ready` then says each change was wrongly
/// dropped (`agent-request`). Fails too when either base's readiness is misread, as when the
/// missing review decision of the ruleset-only base is taken for unread facts.
#[test]
fn a_ready_change_of_a_bot_that_needs_the_person_is_expected_ready() -> Result<()> {
    let fixture = Fixture::new("ready-bot-change", false)?;
    fixture.write(
        "tree/ctx.toml",
        &format!(
            "{}installations = [1000002]\nfacts_query_budget = 10\n",
            config()
        ),
    )?;
    let api = emulated_github()?;
    let items = format!("{RULESET_ONLY}\n{CLASSIC}\n");
    let seed = fixture.write("seed.txt", &items)?.display().to_string();
    let ready = fixture.write("ready.txt", &items)?.display().to_string();
    let output = fixture
        .driver_command(
            Path::new(env!("CARGO_BIN_EXE_ctx")),
            &[
                "--fill-runs",
                "1",
                "--seed",
                &seed,
                "--expect-ready",
                &ready,
            ],
            None,
        )
        .env("CTX_GITHUB_API", api.url(""))
        .env(
            "CTX_CREDENTIAL_GITHUB_APP",
            support::fake_github::FakeGithub::app_credential(),
        )
        .env_remove("CTX_SECRET_GITHUB_APP")
        .env_remove("CTX_CREDENTIAL_GITHUB_APP_FILE")
        .env_remove("CTX_SECRET_GITHUB_TOKENS")
        .output()?;
    let printed = format!(
        "{}{}driver exit status: {:?}",
        stdout(&output),
        String::from_utf8_lossy(&output.stderr),
        output.status.code()
    );
    for line in [
        "expected-ready: passed",
        "requests-not-stored: passed",
        "summary: checks with inputs passed; not checked: expected-kept",
        "  requests verdict ready: 2",
        "  rows reason review-request-ready: 2",
    ] {
        assert!(printed.lines().any(|printed| printed == line), "{printed}");
    }
    assert_eq!(output.status.code(), Some(0), "{printed}");
    // GitHub answers a merge state only when the query asks for it, and the emulated GitHub
    // answers #1's whatever the query asks: so the run must have asked for #1's, and not for
    // #2's, whose review decision is GitHub's own.
    assert_eq!(merge_states_asked(&api)?, [(1, true), (2, false)]);
    Ok(())
}
