//! Pull-request facts read through GraphQL, and which review requests need the person.

use super::fixtures::*;
use crate::eligibility::People;

use super::super::pulls::{
    heads_query, items_query, kind, needs_head, parse_heads, parse_items, watched, HeadFacts,
    ItemFacts, Kind, Login, Wait, ITEMS_PER_QUERY,
};
use super::super::states::AccountKind;

const PERSON: &str = "example-person";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
const REQUESTED: &str = "2026-10-25T10:00:00Z";

fn people() -> Result<People> {
    People::new(PERSON, &["*-agent".to_owned()])
}

fn actor(kind: &str, login: &str) -> Value {
    json!({"__typename": kind, "login": login})
}

fn user(login: &str, code_owner: bool) -> Value {
    json!({"asCodeOwner": code_owner, "requestedReviewer": {"__typename": "User", "login": login}})
}

fn team(slug: &str, code_owner: bool) -> Value {
    json!({"asCodeOwner": code_owner, "requestedReviewer": {"__typename": "Team", "slug": slug}})
}

fn asked(by: &Value, at: &str) -> Value {
    json!({
        "__typename": "ReviewRequestedEvent",
        "createdAt": at,
        "actor": by,
        "requestedReviewer": {"__typename": "User", "login": PERSON},
    })
}

/// A pull request node as `items_query` answers it, by `author`, with `requests` pending and
/// `events` in its timeline.
fn pull(author: &Value, requests: Vec<Value>, events: Vec<Value>) -> Value {
    json!({
        "__typename": "PullRequest",
        "number": 58,
        "state": "OPEN",
        "isDraft": false,
        "title": "Add the parser",
        "url": "https://github.com/example-org/tasks/pull/58",
        "headRefOid": HEAD,
        "baseRefName": "main",
        "baseRef": {"branchProtectionRule": {"requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}},
        "reviewDecision": "REVIEW_REQUIRED",
        "author": author,
        "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": []},
        "reviewRequests": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(requests)},
        "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(events)},
    })
}

fn approved(by: &Value, commit: &str, at: &str) -> Value {
    json!({"state": "APPROVED", "submittedAt": at, "author": by, "commit": {"oid": commit}})
}

fn check(name: &str, status: &str, conclusion: Option<&str>, required: bool) -> Value {
    json!({
        "__typename": "CheckRun",
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "completedAt": "2026-10-25T11:00:00Z",
        "isRequired": required,
    })
}

/// A head node as `heads_query` answers it.
fn head(reviews: Vec<Value>, checks: Vec<Value>) -> Value {
    json!({
        "headRefOid": HEAD,
        "latestOpinionatedReviews": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(reviews)},
        "commits": {"nodes": [{"commit": {"oid": HEAD, "statusCheckRollup": {"contexts": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(checks)}}}}]},
    })
}

/// `node` with `field` set to `value`.
fn with(mut node: Value, field: &str, value: Value) -> Value {
    if let Some(fields) = node.as_object_mut() {
        fields.insert(field.to_owned(), value);
    }
    node
}

fn answer(node: &Value) -> Value {
    json!({"data": {"repository": {"i0": node}}})
}

fn item_of(node: &Value) -> Result<ItemFacts> {
    parse_items(&answer(node), &[58])?
        .into_iter()
        .next()
        .flatten()
        .context("the answer holds the item")
}

fn head_of(node: &Value) -> Result<HeadFacts> {
    parse_heads(&answer(node), &[58])?
        .into_iter()
        .next()
        .flatten()
        .context("the answer holds the head")
}

/// A change an agent wrote, reviewed and approved by an agent on its head, whose required
/// checks passed, with the person the only code owner left to review.
fn ready_pull() -> Value {
    pull(
        &actor("Bot", "example-implementer"),
        vec![user(PERSON, true)],
        vec![asked(&actor("Bot", "example-implementer"), REQUESTED)],
    )
}

fn ready_head() -> Value {
    head(
        vec![approved(
            &actor("Bot", "example-reviewer"),
            HEAD,
            "2026-10-25T10:30:00Z",
        )],
        vec![
            check("test", "COMPLETED", Some("SUCCESS"), true),
            check("controls", "COMPLETED", Some("SUCCESS"), true),
        ],
    )
}

fn judged(pull: &Value, head: Option<&Value>) -> Result<(Kind, bool)> {
    let item = item_of(pull)?;
    let facts = head.map(head_of).transpose()?;
    Ok((
        kind(&item, facts.as_ref(), &people()?),
        needs_head(&item, PERSON),
    ))
}

fn why(found: &Kind) -> Option<Wait> {
    match found {
        Kind::Waiting { why, .. } => Some(*why),
        _ => None,
    }
}

#[test]
fn a_ready_change_of_an_agent_author_needs_the_person() -> Result<()> {
    let (found, needs) = judged(&ready_pull(), Some(&ready_head()))?;
    assert!(needs);
    let Kind::Ready {
        event,
        approvers,
        at: ready_at,
    } = found
    else {
        return Err(anyhow!("expected a ready change, got {found:?}"));
    };
    assert_eq!(approvers, vec!["example-reviewer[bot]".to_owned()]);
    assert_eq!(ready_at, at("2026-10-25T11:00:00Z")?);
    assert_eq!(event.at, at(REQUESTED)?);
    assert_eq!(
        event.actor,
        Some(Login {
            login: "example-implementer[bot]".to_owned(),
            kind: AccountKind::Bot,
        })
    );
    Ok(())
}

#[test]
fn a_draft_is_not_ready() -> Result<()> {
    let draft = with(ready_pull(), "isDraft", json!(true));
    let (found, needs) = judged(&draft, Some(&ready_head()))?;
    assert_eq!(why(&found), Some(Wait::Draft), "{found:?}");
    assert!(!needs);
    Ok(())
}

#[test]
fn a_failed_or_pending_required_check_is_not_ready() -> Result<()> {
    for (status, conclusion) in [("COMPLETED", Some("FAILURE")), ("IN_PROGRESS", None)] {
        let facts = head(
            vec![approved(
                &actor("Bot", "example-reviewer"),
                HEAD,
                "2026-10-25T10:30:00Z",
            )],
            vec![
                check("test", status, conclusion, true),
                check("controls", "COMPLETED", Some("SUCCESS"), true),
            ],
        );
        let (found, needs) = judged(&ready_pull(), Some(&facts))?;
        assert_eq!(why(&found), Some(Wait::Checks), "{status}: {found:?}");
        assert!(needs);
    }
    Ok(())
}

#[test]
fn a_failed_check_that_is_not_required_does_not_block() -> Result<()> {
    let facts = head(
        vec![approved(
            &actor("Bot", "example-reviewer"),
            HEAD,
            "2026-10-25T10:30:00Z",
        )],
        vec![
            check("test", "COMPLETED", Some("SUCCESS"), true),
            check("lint", "COMPLETED", Some("FAILURE"), false),
        ],
    );
    let (found, _) = judged(&ready_pull(), Some(&facts))?;
    assert!(matches!(found, Kind::Ready { .. }), "{found:?}");
    Ok(())
}

#[test]
fn an_unreviewed_head_is_not_ready() -> Result<()> {
    let facts = head(
        vec![approved(
            &actor("Bot", "example-reviewer"),
            OLDER,
            "2026-10-25T10:30:00Z",
        )],
        vec![check("test", "COMPLETED", Some("SUCCESS"), true)],
    );
    let (found, needs) = judged(&ready_pull(), Some(&facts))?;
    assert_eq!(why(&found), Some(Wait::UnreviewedHead), "{found:?}");
    assert!(needs);
    let own = head(
        vec![approved(
            &actor("User", PERSON),
            HEAD,
            "2026-10-25T10:30:00Z",
        )],
        vec![check("test", "COMPLETED", Some("SUCCESS"), true)],
    );
    let (found, _) = judged(&ready_pull(), Some(&own))?;
    assert_eq!(why(&found), Some(Wait::UnreviewedHead), "{found:?}");
    Ok(())
}

#[test]
fn another_pending_code_owner_request_is_not_ready() -> Result<()> {
    let both = pull(
        &actor("Bot", "example-implementer"),
        vec![user(PERSON, true), user("other-owner", true)],
        vec![asked(&actor("Bot", "example-implementer"), REQUESTED)],
    );
    let (found, needs) = judged(&both, Some(&ready_head()))?;
    assert_eq!(why(&found), Some(Wait::OtherCodeOwner), "{found:?}");
    assert!(!needs);
    Ok(())
}

#[test]
fn an_approved_review_decision_is_not_ready() -> Result<()> {
    let decided = with(ready_pull(), "reviewDecision", json!("APPROVED"));
    let (found, needs) = judged(&decided, Some(&ready_head()))?;
    assert_eq!(why(&found), Some(Wait::Approved), "{found:?}");
    assert!(!needs);
    Ok(())
}

#[test]
fn changes_requested_on_the_head_is_not_ready() -> Result<()> {
    let facts = head(
        vec![
            approved(
                &actor("Bot", "example-reviewer"),
                HEAD,
                "2026-10-25T10:30:00Z",
            ),
            json!({
                "state": "CHANGES_REQUESTED",
                "submittedAt": "2026-10-25T10:40:00Z",
                "author": actor("User", "ada"),
                "commit": {"oid": HEAD},
            }),
        ],
        vec![check("test", "COMPLETED", Some("SUCCESS"), true)],
    );
    let (found, needs) = judged(&ready_pull(), Some(&facts))?;
    assert_eq!(why(&found), Some(Wait::ChangesRequested), "{found:?}");
    assert!(needs);
    Ok(())
}

#[test]
fn a_closed_pull_request_is_not_ready() -> Result<()> {
    let merged = with(ready_pull(), "state", json!("MERGED"));
    let item = item_of(&merged)?;
    let (found, needs) = judged(&merged, Some(&ready_head()))?;
    assert_eq!(why(&found), Some(Wait::Closed), "{found:?}");
    assert!(!needs);
    assert!(!watched(&item, PERSON));
    Ok(())
}

#[test]
fn a_team_request_alone_is_not_a_request_to_the_person() -> Result<()> {
    let teamed = pull(
        &actor("Bot", "example-implementer"),
        vec![team("research", true)],
        Vec::new(),
    );
    let item = item_of(&teamed)?;
    let (found, needs) = judged(&teamed, None)?;
    assert_eq!(found, Kind::None);
    assert!(!needs);
    assert!(!watched(&item, PERSON));
    Ok(())
}

#[test]
fn a_pending_request_with_no_event_in_the_timeline_is_watched_and_not_decided() -> Result<()> {
    let unmatched = pull(&actor("User", "ada"), vec![user(PERSON, false)], Vec::new());
    let item = item_of(&unmatched)?;
    let (found, needs) = judged(&unmatched, None)?;
    assert_eq!(found, Kind::NoRequestEvent);
    assert!(!needs);
    assert!(watched(&item, PERSON));
    Ok(())
}

#[test]
fn a_persons_explicit_request_is_by_name() -> Result<()> {
    let explicit = pull(
        &actor("Bot", "example-implementer"),
        vec![user("Example-Person", false)],
        vec![asked(&actor("User", "ada"), REQUESTED)],
    );
    let item = item_of(&explicit)?;
    let (found, needs) = judged(&explicit, None)?;
    assert!(matches!(found, Kind::ByName(_)), "{found:?}");
    assert!(!needs);
    assert!(watched(&item, PERSON));
    Ok(())
}

#[test]
fn an_agents_explicit_request_is_not_by_name() -> Result<()> {
    let explicit = pull(
        &actor("User", "ada"),
        vec![user(PERSON, false)],
        vec![asked(&actor("Bot", "example-implementer"), REQUESTED)],
    );
    let (found, _) = judged(&explicit, None)?;
    assert!(matches!(found, Kind::NotEligible(_)), "{found:?}");
    Ok(())
}

#[test]
fn a_code_owner_request_on_a_persons_pull_request_is_not_by_name() -> Result<()> {
    let owned = pull(
        &actor("User", "ada"),
        vec![user(PERSON, true)],
        vec![asked(&actor("User", "ada"), REQUESTED)],
    );
    let (found, needs) = judged(&owned, None)?;
    assert_eq!(why(&found), Some(Wait::NoHeadFacts), "{found:?}");
    assert!(needs);
    Ok(())
}

#[test]
fn a_graphql_bot_actor_is_spelled_as_rest_spells_it() -> Result<()> {
    let item = item_of(&ready_pull())?;
    let expected = Some(Login {
        login: "example-implementer[bot]".to_owned(),
        kind: AccountKind::Bot,
    });
    assert_eq!(item.author, expected);
    assert_eq!(
        item.request_events
            .first()
            .and_then(|event| event.actor.clone()),
        expected
    );
    Ok(())
}

#[test]
fn items_query_asks_for_each_number_under_its_alias() -> Result<()> {
    let request = items_query(&repo("example-org", "tasks"), &[58, 1625]);
    assert_eq!(
        request.get("variables"),
        Some(&json!({"o": "example-org", "n": "tasks", "i0": 58, "i1": 1625}))
    );
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .context("the request carries a query")?;
    assert!(
        query.contains("i1: issueOrPullRequest(number: $i1)"),
        "{query}"
    );
    assert!(query.contains("$i1: Int!"), "{query}");
    Ok(())
}

#[test]
fn heads_query_asks_whether_each_check_is_required_for_its_own_pull_request() -> Result<()> {
    let numbers: Vec<u64> = (1..=10).collect();
    assert_eq!(numbers.len(), ITEMS_PER_QUERY);
    let request = heads_query(&repo("example-org", "tasks"), &numbers, &BTreeSet::new());
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .context("the request carries a query")?;
    assert!(query.contains("i9: pullRequest(number: $i9)"), "{query}");
    assert!(
        query.contains("isRequired(pullRequestNumber: $i9)"),
        "{query}"
    );
    assert!(
        query.contains(
            "... on StatusContext { context state createdAt isRequired(pullRequestNumber: $i9) }"
        ),
        "{query}"
    );
    assert_eq!(
        query.matches("isRequired(pullRequestNumber: $i9)").count(),
        2,
        "{query}"
    );
    assert!(query.contains("endCursor"), "{query}");
    assert_eq!(request.pointer("/variables/i9"), Some(&json!(10)));
    Ok(())
}

#[test]
fn heads_query_asks_the_merge_state_only_of_the_pull_requests_named() -> Result<()> {
    // GitHub works out a merge to answer `mergeStateStatus`, so the head read asks it only of
    // the requests whose readiness turns on it.
    let request = heads_query(
        &repo("example-org", "tasks"),
        &[1, 2, 3],
        &BTreeSet::from([2]),
    );
    let query = request
        .get("query")
        .and_then(Value::as_str)
        .context("the request carries a query")?;
    assert!(
        query.contains("i1: pullRequest(number: $i1) { headRefOid mergeStateStatus "),
        "{query}"
    );
    assert!(
        query.contains("i0: pullRequest(number: $i0) { headRefOid latestOpinionatedReviews"),
        "{query}"
    );
    assert!(
        query.contains("i2: pullRequest(number: $i2) { headRefOid latestOpinionatedReviews"),
        "{query}"
    );
    assert_eq!(query.matches("mergeStateStatus").count(), 1, "{query}");
    Ok(())
}

#[test]
fn parse_items_answers_none_for_an_alias_the_answer_lacks() -> Result<()> {
    let found = parse_items(
        &json!({"data": {"repository": {"i0": ready_pull()}}}),
        &[58, 59],
    )?;
    assert_eq!(found.len(), 2);
    assert!(found.first().is_some_and(Option::is_some));
    assert!(found.get(1).is_some_and(Option::is_none));
    let gone = parse_items(
        &json!({
            "data": {"repository": {"i0": null}},
            "errors": [{"type": "NOT_FOUND", "path": ["repository", "i0"], "message": "Could not resolve"}],
        }),
        &[58],
    )?;
    assert!(gone.first().is_some_and(Option::is_none));
    assert!(parse_items(
        &json!({"data": null, "errors": [{"type": "RATE_LIMITED", "message": "slow down"}]}),
        &[58],
    )
    .is_err());
    Ok(())
}

#[test]
fn readiness_requires_a_base_rule_not_only_an_owner_request() -> Result<()> {
    for protection in [
        json!(null),
        json!({"branchProtectionRule": {"requiresCodeOwnerReviews": false, "requiredStatusCheckContexts": ["test"]}}),
    ] {
        let item = with(ready_pull(), "baseRef", protection);
        let (found, _) = judged(&item, Some(&ready_head()))?;
        assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    }
    Ok(())
}

#[test]
fn incomplete_connections_cannot_make_a_request_ready() -> Result<()> {
    for path in [
        "/reviewRequests/pageInfo/hasNextPage",
        "/timelineItems/pageInfo/hasPreviousPage",
    ] {
        let mut item = ready_pull();
        *item.pointer_mut(path).context("fixture page info")? = json!(true);
        let (found, _) = judged(&item, Some(&ready_head()))?;
        assert!(!matches!(found, Kind::Ready { .. }), "{path}: {found:?}");
    }
    for path in [
        "/latestOpinionatedReviews/pageInfo/hasNextPage",
        "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo/hasNextPage",
    ] {
        let mut head = ready_head();
        *head.pointer_mut(path).context("fixture page info")? = json!(true);
        let (found, _) = judged(&ready_pull(), Some(&head))?;
        assert!(!matches!(found, Kind::Ready { .. }), "{path}: {found:?}");
    }
    Ok(())
}

#[test]
fn an_empty_rollup_or_unread_required_status_is_waiting() -> Result<()> {
    for checks in [
        Vec::new(),
        vec![json!({"__typename": "StatusContext"})],
        vec![check("unrelated", "COMPLETED", Some("SUCCESS"), false)],
    ] {
        let facts = head(
            vec![approved(&actor("Bot", "example-reviewer"), HEAD, REQUESTED)],
            checks,
        );
        let (found, _) = judged(&ready_pull(), Some(&facts))?;
        assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    }
    let mut facts = ready_head();
    *facts
        .pointer_mut("/commits/nodes/0/commit/statusCheckRollup")
        .context("rollup")? = Value::Null;
    let (found, _) = judged(&ready_pull(), Some(&facts))?;
    assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    Ok(())
}

#[test]
fn fact_queries_include_every_readiness_decision_field() {
    let repo = repo("example-org", "tasks");
    let items = items_query(&repo, &[58]);
    let heads = heads_query(&repo, &[58], &BTreeSet::from([58]));
    for (query, fields) in [
        (
            &items,
            &[
                "baseRefName",
                "requiresCodeOwnerReviews",
                "requiredStatusCheckContexts",
                "isDraft",
                "headRefOid",
                "reviewDecision",
                "asCodeOwner",
                "requestedReviewer",
                "createdAt",
                "actor",
                "hasNextPage",
                "hasPreviousPage",
            ][..],
        ),
        (
            &heads,
            &[
                "headRefOid",
                "mergeStateStatus",
                "latestOpinionatedReviews",
                "state",
                "submittedAt",
                "author",
                "commit",
                "oid",
                "statusCheckRollup",
                "status",
                "conclusion",
                "completedAt",
                "isRequired",
                "hasNextPage",
                "hasPreviousPage",
            ][..],
        ),
    ] {
        let text = query["query"].as_str().unwrap_or_default();
        for field in fields {
            assert!(text.split(|character: char| !character.is_ascii_alphanumeric() && character != '_').any(|token| token == *field), "query omits {field}");
        }
    }
}

/// A field GitHub computes for every item it answers — `mergeStateStatus` makes it try the
/// merge — belongs in the head read, which the run makes only for the items whose readiness
/// turns on it. This pins the item query to v0.4.1's text, with the fields read since.
#[test]
fn the_item_query_asks_for_no_field_beyond_the_facts_v0_4_1_read() {
    let batch: Vec<u64> = (1..=10).collect();
    let query = items_query(&repo("example-org", "tasks"), &batch);
    let text = query
        .get("query")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    assert!(
        !text.contains("mergeStateStatus"),
        "the item query asks GitHub to compute a merge for every item: {text}"
    );
    // v0.4.1's item fields, which this query still asks for and no more.
    let released = "__typename \
        ... on Issue { number state title url assignees(first: 20) { pageInfo { hasNextPage hasPreviousPage } nodes { login } } \
          timelineItems(itemTypes: [ASSIGNED_EVENT], last: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { __typename ... on AssignedEvent { \
            createdAt actor { __typename login } assignee { __typename ... on User { login } } } } } } \
        ... on PullRequest { number state isDraft title url headRefOid baseRefName reviewDecision author { __typename login } \
          baseRef { branchProtectionRule { requiresCodeOwnerReviews requiredStatusCheckContexts } } \
          assignees(first: 20) { pageInfo { hasNextPage hasPreviousPage } nodes { login } } \
          reviewRequests(first: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { asCodeOwner requestedReviewer { __typename \
            ... on User { login } ... on Team { slug } ... on Bot { login } } } } \
          timelineItems(itemTypes: [REVIEW_REQUESTED_EVENT, ASSIGNED_EVENT], last: 100) { pageInfo { hasNextPage hasPreviousPage } nodes { __typename \
            ... on ReviewRequestedEvent { createdAt actor { __typename login } \
              requestedReviewer { __typename ... on User { login } ... on Team { slug } } } \
            ... on AssignedEvent { createdAt actor { __typename login } assignee { __typename ... on User { login } } } } } }";
    let words =
        |text: &str| -> Vec<String> { text.split_whitespace().map(str::to_owned).collect() };
    for index in 0..batch.len() {
        let asked = format!("i{index}: issueOrPullRequest(number: $i{index}) {{ {released} }}");
        assert!(
            words(&text)
                .windows(words(&asked).len())
                .any(|window| window == words(&asked)),
            "item {index} asks for fields v0.4.1 did not: {text}"
        );
    }
}

#[test]
fn missing_decision_fields_do_not_silently_become_success() -> Result<()> {
    let mut item = ready_pull();
    item.as_object_mut()
        .context("pull object")?
        .remove("reviewDecision");
    let (found, _) = judged(&item, Some(&ready_head()))?;
    assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    let item = with(ready_pull(), "reviewDecision", Value::Null);
    let (found, _) = judged(&item, Some(&ready_head()))?;
    assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    let mut item = ready_pull();
    *item
        .pointer_mut("/baseRef/branchProtectionRule/requiredStatusCheckContexts")
        .context("required contexts")? = json!([]);
    let mut facts = ready_head();
    facts
        .pointer_mut("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0")
        .context("check")?
        .as_object_mut()
        .context("check object")?
        .remove("status");
    let (found, _) = judged(&item, Some(&facts))?;
    assert!(!matches!(found, Kind::Ready { .. }), "{found:?}");
    Ok(())
}

#[test]
fn an_unread_actor_type_cannot_turn_an_automated_request_into_a_persons_request() -> Result<()> {
    let mut item = pull(
        &actor("Bot", "example-implementer"),
        vec![user(PERSON, false)],
        vec![asked(&actor("Bot", "example-implementer"), REQUESTED)],
    );
    item.pointer_mut("/timelineItems/nodes/0/actor")
        .and_then(Value::as_object_mut)
        .context("request actor")?
        .remove("__typename");
    let (found, _) = judged(&item, None)?;
    assert_eq!(found, Kind::UnreadFacts);
    Ok(())
}

#[test]
fn a_hidden_reviewer_preserves_every_item_in_a_ten_item_answer() -> Result<()> {
    let numbers: Vec<u64> = (58..68).collect();
    let mut aliases = serde_json::Map::new();
    for (index, number) in numbers.iter().enumerate() {
        let mut item = with(ready_pull(), "number", json!(number));
        if *number == 58 {
            item.pointer_mut("/reviewRequests/nodes")
                .and_then(Value::as_array_mut)
                .context("pending requests")?
                .push(json!({"asCodeOwner": true, "requestedReviewer": null}));
        }
        aliases.insert(format!("i{index}"), item);
    }
    let items = parse_items(&json!({"data": {"repository": aliases}}), &numbers)?;
    assert_eq!(items.len(), ITEMS_PER_QUERY);
    for (number, item) in numbers.iter().zip(items) {
        let item = item.context("the answer retains the item's facts")?;
        assert_eq!(item.number, *number);
        assert_eq!(item.head.as_deref(), Some(HEAD));
        assert_eq!(item.request_events.len(), 1);
        assert_eq!(item.requests.len(), if *number == 58 { 2 } else { 1 });
    }
    Ok(())
}

#[test]
fn a_hidden_code_owner_reviewer_waits_but_a_visible_only_owner_is_ready() -> Result<()> {
    let mut item = ready_pull();
    item.pointer_mut("/reviewRequests/nodes")
        .and_then(Value::as_array_mut)
        .context("pending requests")?
        .push(json!({"asCodeOwner": true, "requestedReviewer": null}));
    let (found, needs) = judged(&item, Some(&ready_head()))?;
    assert_eq!(
        why(&found).map(Wait::name),
        Some("hidden-code-owner-reviewer"),
        "{found:?}"
    );
    assert!(!needs);
    let (control, needs) = judged(&ready_pull(), Some(&ready_head()))?;
    assert!(matches!(control, Kind::Ready { .. }), "{control:?}");
    assert!(needs);
    Ok(())
}

#[test]
fn a_hidden_non_owner_reviewer_does_not_block_readiness_or_a_persons_direct_request() -> Result<()>
{
    for direct in [false, true] {
        let item = pull(
            &actor("Bot", "example-implementer"),
            vec![
                user(PERSON, !direct),
                json!({"asCodeOwner": direct, "requestedReviewer": null}),
            ],
            vec![asked(&actor("User", "ada"), REQUESTED)],
        );
        let (found, _) = judged(&item, Some(&ready_head()))?;
        assert!(
            if direct {
                matches!(found, Kind::ByName(_))
            } else {
                matches!(found, Kind::Ready { .. })
            },
            "{found:?}"
        );
    }
    Ok(())
}

#[test]
fn malformed_pending_reviewers_still_fail_instead_of_becoming_hidden() {
    for request in [
        json!({}),
        json!({"asCodeOwner": true}),
        json!({"asCodeOwner": true, "requestedReviewer": {}}),
        json!({"asCodeOwner": true, "requestedReviewer": 42}),
        json!({"requestedReviewer": null}),
        json!({"asCodeOwner": "true", "requestedReviewer": null}),
        json!(true),
    ] {
        let item = pull(
            &actor("Bot", "example-implementer"),
            vec![request.clone()],
            Vec::new(),
        );
        assert!(item_of(&item).is_err(), "{request}");
    }
}

#[test]
fn null_connection_nodes_preserve_known_facts_and_cannot_establish_readiness() -> Result<()> {
    let mut wrongly_ready = Vec::new();
    for connection in ["reviewRequests", "timelineItems"] {
        let mut raw = ready_pull();
        raw.pointer_mut(&format!("/{connection}/nodes"))
            .and_then(Value::as_array_mut)
            .context("item connection")?
            .push(Value::Null);
        let item = item_of(&raw)?;
        assert_eq!(item.requests.len(), 1);
        assert_eq!(item.request_events.len(), 1);
        assert_eq!(item.head.as_deref(), Some(HEAD));
        if kind(&item, Some(&head_of(&ready_head())?), &people()?) != Kind::UnreadFacts
            || needs_head(&item, PERSON)
        {
            wrongly_ready.push(connection);
        }
    }
    for path in [
        "/latestOpinionatedReviews/nodes",
        "/commits/nodes/0/commit/statusCheckRollup/contexts/nodes",
    ] {
        let mut raw = ready_head();
        raw.pointer_mut(path)
            .and_then(Value::as_array_mut)
            .context("head connection")?
            .push(Value::Null);
        let facts = head_of(&raw)?;
        assert_eq!(facts.reviews.len(), 1);
        assert_eq!(facts.required.len(), 2);
        if facts.complete
            || why(&kind(&item_of(&ready_pull())?, Some(&facts), &people()?))
                != Some(Wait::IncompleteFacts)
        {
            wrongly_ready.push(path);
        }
    }
    assert!(wrongly_ready.is_empty(), "{wrongly_ready:?}");
    Ok(())
}

#[test]
fn a_null_review_event_reviewer_cannot_replace_the_known_request_event() -> Result<()> {
    let item = pull(
        &actor("Bot", "example-implementer"),
        vec![user(PERSON, true)],
        vec![
            asked(&actor("Bot", "example-implementer"), REQUESTED),
            json!({
                "__typename": "ReviewRequestedEvent",
                "createdAt": "2026-10-25T11:00:00Z",
                "actor": actor("User", "ada"),
                "requestedReviewer": null,
            }),
        ],
    );
    let facts = item_of(&item)?;
    assert_eq!(facts.request_events.len(), 1);
    let found = kind(&facts, Some(&head_of(&ready_head())?), &people()?);
    assert!(matches!(found, Kind::Ready { .. }), "{found:?}");
    Ok(())
}

#[test]
fn only_the_exact_optional_classic_rule_path_can_ignore_a_permission_error() {
    for (path, allowed) in [
        (
            json!(["repository", "i0", "baseRef", "branchProtectionRule"]),
            true,
        ),
        (json!(["repository", "i0", "reviewDecision"]), false),
        (
            json!(["repository", "i0", 0, "baseRef", "branchProtectionRule"]),
            false,
        ),
    ] {
        let answer = json!({"data":{"repository":{"i0": ready_pull()}},
            "errors":[{"type":"FORBIDDEN", "path":path}]});
        assert_eq!(parse_items(&answer, &[58]).is_ok(), allowed, "{answer}");
    }
}

#[test]
fn required_legacy_contexts_obey_the_per_pull_requirement_and_state() -> Result<()> {
    for (required, state, expected) in [
        (json!(true), "FAILURE", Some(Wait::Checks)),
        (json!(true), "ERROR", Some(Wait::Checks)),
        (json!(true), "PENDING", Some(Wait::Checks)),
        (json!(true), "EXPECTED", Some(Wait::Checks)),
        (json!(true), "SUCCESS", None),
        (json!(false), "FAILURE", None),
        (Value::Null, "SUCCESS", Some(Wait::IncompleteFacts)),
    ] {
        let mut facts = ready_head();
        facts
            .pointer_mut("/commits/nodes/0/commit/statusCheckRollup/contexts/nodes")
            .and_then(Value::as_array_mut)
            .context("contexts")?
            .push(json!({
                "__typename":"StatusContext", "context":"legacy-ci", "state":state,
                "isRequired":required, "createdAt":"2026-10-25T11:00:00Z"}));
        let (found, _) = judged(&ready_pull(), Some(&facts))?;
        assert_eq!(why(&found), expected, "{state} {required}: {found:?}");
        if expected.is_none() {
            assert!(matches!(found, Kind::Ready { .. }), "{found:?}");
        }
    }
    Ok(())
}

#[test]
fn review_records_distinguish_absent_and_unreadable_classic_protection() -> Result<()> {
    let person_request = pull(
        &actor("User", "ada"),
        vec![user(PERSON, false)],
        vec![asked(&actor("User", "ada"), REQUESTED)],
    );
    for (denied, expected) in [(false, "absent"), (true, "unreadable")] {
        let mut node = person_request.clone();
        *node
            .pointer_mut("/baseRef/branchProtectionRule")
            .context("classic rule")? = Value::Null;
        let mut response = answer(&node);
        if denied {
            response.as_object_mut().context("answer")?.insert("errors".into(), json!([{
                "type":"FORBIDDEN", "path":["repository", "i0", "baseRef", "branchProtectionRule"]}]));
        }
        let item = parse_items(&response, &[58])?
            .into_iter()
            .next()
            .flatten()
            .context("item")?;
        let verdict = kind(&item, None, &people()?);
        let record = super::super::records::review_request_built(
            &item,
            &verdict,
            &repo("example-org", "tasks"),
            "github",
            PERSON,
            at("2026-10-26T00:00:00Z")?,
        );
        let super::super::records::Built::Record(record) = record else {
            return Err(anyhow!("expected a direct request"));
        };
        assert_eq!(record.raw.get("classic_protection"), Some(&json!(expected)));
    }
    Ok(())
}
