//! Review-request and assigned records, and the helpers the watch-list and request-log tests
//! share.

use super::fixtures::*;
use crate::record::Record;

use super::super::facts::MERGE_STATE_PAUSE;
use super::super::seed_watch;

pub(super) const PERSON: &str = "example-person";
pub(super) const HEAD: &str = "1111111111111111111111111111111111111111";
pub(super) const OLDER: &str = "2222222222222222222222222222222222222222";
pub(super) const REQUESTED: &str = "2026-10-25T10:00:00Z";
pub(super) const UPDATED: &str = "2026-10-25T10:00:00Z";

pub(super) fn ruled(budget: u32) -> GithubConfig {
    GithubConfig {
        person_login: Some(PERSON.to_owned()),
        agent_logins: vec!["*-agent".to_owned()],
        facts_query_budget: budget,
        ..config(vec![1], 600, 2000)
    }
}

pub(super) fn tasks() -> Repo {
    repo("example-org", "tasks")
}

/// A pull request as the REST issues feed lists it.
pub(super) fn rest_pull(number: u64) -> Value {
    json!({
        "number": number,
        "title": format!("Change {number}"),
        "body": "a change",
        "state": "open",
        "user": {"login": "example-implementer[bot]", "type": "Bot"},
        "assignees": [],
        "updated_at": UPDATED,
        "html_url": format!("https://github.com/example-org/tasks/pull/{number}"),
        "pull_request": {"url": format!("https://api.github.com/repos/example-org/tasks/pulls/{number}")},
    })
}

/// An issue as the REST issues feed lists it.
pub(super) fn rest_issue(number: u64, assignees: &[&str]) -> Value {
    let assignees: Vec<Value> = assignees
        .iter()
        .map(|login| json!({"login": login}))
        .collect();
    json!({
        "number": number,
        "title": format!("Task {number}"),
        "body": "a task",
        "state": "open",
        "user": {"login": "example-implementer[bot]", "type": "Bot"},
        "assignees": assignees,
        "updated_at": UPDATED,
        "html_url": format!("https://github.com/example-org/tasks/issues/{number}"),
    })
}

/// The feed lists `items` since the cursor, each with no follow-up.
pub(super) fn feed(fake: &FakeGithub, items: Vec<Value>) {
    feed_since(fake, SINCE, items);
}

/// The feed lists `items` since `since`, each with no follow-up.
pub(super) fn feed_since(fake: &FakeGithub, since: &str, items: Vec<Value>) {
    let base = api_base();
    let subject = tasks();
    for item in &items {
        let number = item
            .get("number")
            .and_then(Value::as_u64)
            .unwrap_or_default();
        fake.page(
            &issue_comments_url(&base, &subject, number),
            page(Vec::new()),
        );
        if item.get("pull_request").is_some() {
            fake.page(&pull_reviews_url(&base, &subject, number), page(Vec::new()));
            fake.page(
                &pull_review_comments_url(&base, &subject, number),
                page(Vec::new()),
            );
        }
    }
    fake.page(&issues_url(&base, &subject, since), page(items));
}

pub(super) fn fake() -> FakeGithub {
    FakeGithub {
        repos: BTreeMap::from([(1, vec![tasks()])]),
        ..FakeGithub::default()
    }
}

pub(super) fn actor(kind: &str, login: &str) -> Value {
    json!({"__typename": kind, "login": login})
}

pub(super) fn to_person(code_owner: bool) -> Value {
    json!({"asCodeOwner": code_owner, "requestedReviewer": {"__typename": "User", "login": PERSON}})
}

pub(super) fn to_team(slug: &str) -> Value {
    json!({"asCodeOwner": true, "requestedReviewer": {"__typename": "Team", "slug": slug}})
}

pub(super) fn asked(by: &Value) -> Value {
    json!({
        "__typename": "ReviewRequestedEvent",
        "createdAt": REQUESTED,
        "actor": by,
        "requestedReviewer": {"__typename": "User", "login": PERSON},
    })
}

/// A pull request's facts as the GraphQL API answers them.
pub(super) fn fact_pull(
    number: u64,
    state: &str,
    requests: Vec<Value>,
    events: Vec<Value>,
) -> Value {
    json!({
        "__typename": "PullRequest",
        "number": number,
        "state": state,
        "isDraft": false,
        "title": format!("Change {number}"),
        "url": format!("https://github.com/example-org/tasks/pull/{number}"),
        "headRefOid": HEAD,
        "baseRefName": "main",
        "baseRef": {"branchProtectionRule": {"requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}},
        "reviewDecision": "REVIEW_REQUIRED",
        "author": actor("Bot", "example-implementer"),
        "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": []},
        "reviewRequests": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(requests)},
        "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": Value::Array(events)},
    })
}

/// A code-owner request to the person on a change an agent wrote.
pub(super) fn owner_pull(number: u64) -> Value {
    fact_pull(
        number,
        "OPEN",
        vec![to_person(true)],
        vec![asked(&actor("Bot", "example-implementer"))],
    )
}

/// A head approved by an agent on `approved_on`, whose one required check is `status`.
pub(super) fn fact_head(approved_on: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "headRefOid": HEAD,
        "mergeStateStatus": "BLOCKED",
        "latestOpinionatedReviews": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "state": "APPROVED",
            "submittedAt": "2026-10-25T10:30:00Z",
            "author": actor("Bot", "example-reviewer"),
            "commit": {"oid": approved_on},
        }]},
        "commits": {"nodes": [{"commit": {"oid": HEAD, "statusCheckRollup": {"contexts": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
            "__typename": "CheckRun",
            "name": "test",
            "status": status,
            "conclusion": conclusion,
            "completedAt": "2026-10-25T11:00:00Z",
            "isRequired": true,
        }]}}}}]},
    })
}

pub(super) fn knows(fake: &FakeGithub, number: u64, item: Value, head: Option<Value>) {
    let key = format!("example-org/tasks#{number}");
    fake.items.borrow_mut().insert(key.clone(), item);
    if let Some(head) = head {
        fake.heads.borrow_mut().insert(key, head);
    }
}

pub(super) fn first_request() -> Result<TestRequest> {
    request(BTreeMap::from([(stream_id(&tasks()), CURSOR.to_owned())]))
}

pub(super) fn labelled<'a>(outcome: &'a SourceOutcome, label: &str) -> Vec<&'a Record> {
    outcome
        .records
        .iter()
        .filter(|record| record.label.as_deref() == Some(label))
        .collect()
}

pub(super) fn watch_file(request: &FetchRequest) -> Result<Value> {
    let path = request.state_dir.join("watch.json");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

pub(super) fn watched_numbers(request: &FetchRequest) -> Result<Vec<u64>> {
    Ok(watch_file(request)?
        .pointer("/items/github:example-org~1tasks")
        .and_then(Value::as_array)
        .map_or_default(|numbers| numbers.iter().filter_map(Value::as_u64).collect()))
}

pub(super) fn requested_seconds() -> Result<i64> {
    Ok(at(REQUESTED)?.timestamp())
}

/// The review-request lines the source logged, each as standard error carries it.
pub(super) fn take_logged_lines(fake: &FakeGithub) -> Vec<String> {
    fake.logged
        .borrow()
        .iter()
        .filter(|event| matches!(event, Event::ReviewRequest(_)))
        .map(Event::line)
        .collect()
}

pub(super) fn take_logged(fake: &FakeGithub) -> Result<Vec<Value>> {
    take_logged_lines(fake)
        .iter()
        .map(|line| serde_json::from_str(line).context("a logged line is JSON"))
        .collect()
}

/// The warnings the run gave for the repository's stream.
pub(super) fn stream_warnings(outcome: &SourceOutcome) -> Vec<String> {
    let stream = stream_id(&tasks());
    outcome
        .warnings
        .iter()
        .filter(|warning| warning.stream.as_deref() == Some(stream.as_str()))
        .map(|warning| warning.message.clone())
        .collect()
}

#[test]
fn a_ready_code_owner_request_becomes_a_review_request_record() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let outcome = run(&fake, &first_request()?, &ruled(60))?;

    let requests = labelled(&outcome, "review-request");
    assert_eq!(requests.len(), 1, "{:?}", outcome.records);
    let record = requests.first().context("one review-request record")?;
    assert_eq!(
        record.pointer,
        format!(
            "github:example-org/tasks#58/review-request/{}",
            requested_seconds()?
        )
    );
    assert_eq!(record.raw.get("kind"), Some(&json!("ready")));
    assert_eq!(record.author.as_deref(), Some("example-implementer[bot]"));
    assert!(
        record
            .text
            .starts_with("Ready for @example-person's review at 111111111111: "),
        "{}",
        record.text
    );
    assert_eq!(record.ts, at("2026-10-25T11:00:00Z")?);
    assert_eq!(fake.fact_queries(), 2);
    Ok(())
}

#[test]
fn a_not_ready_code_owner_request_is_watched_and_emitted_once_ready() -> Result<()> {
    let fake = public_github(&[&tasks()]);
    let configured = reading_public(ruled(60), &[&tasks()])?;
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "IN_PROGRESS", None)),
    );
    let first = first_request()?;
    let waiting = run(&fake, &first, &configured)?;
    assert!(labelled(&waiting, "review-request").is_empty());
    assert_eq!(
        watch_file(&first)?,
        json!({"version": 1, "items": {"github:example-org/tasks": [58]},
            "pulls": {"github:example-org/tasks": {"58": {"head": HEAD, "base": "main"}}}})
    );

    // GitHub moves no `updatedAt` for a check result, so the pre-pass finds the repository
    // unchanged; only the watch list brings the pull request back.
    fake.changed(&tasks(), "2026-10-26T00:00:00Z");
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    fake.get_log.borrow_mut().clear();
    let second_request = next_request(&first, &waiting)?;
    let ready = run(&fake, &second_request, &configured)?;

    assert!(
        fake.get_log
            .borrow()
            .iter()
            .all(|url| url.contains("/rules/branches/")),
        "{:?}",
        fake.get_log.borrow()
    );
    let requests = labelled(&ready, "review-request");
    assert_eq!(requests.len(), 1, "{:?}", ready.records);
    assert_eq!(
        cursor_of(&ready, &stream_id(&tasks()))?.as_deref(),
        Some(LATER_END)
    );
    Ok(())
}

#[test]
fn a_persons_request_by_name_becomes_a_record_at_once() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(61)]);
    knows(
        &fake,
        61,
        fact_pull(
            61,
            "OPEN",
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
        None,
    );
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(60))?;

    let requests = labelled(&outcome, "review-request");
    let record = requests.first().context("one review-request record")?;
    assert_eq!(requests.len(), 1);
    assert_eq!(
        record.text,
        "ada asked @example-person to review this pull request."
    );
    assert_eq!(
        record.raw,
        json!({
            "kind": "by_name",
            "actor": "ada",
            "actor_type": "User",
            "requested": PERSON,
            "as_code_owner": false,
            "head": HEAD,
            "code_owner_required": true,
            "classic_protection": "present",
            "review_requests": [{"reviewer": PERSON, "team": false, "as_code_owner": false}],
            "reviews": null,
        })
    );
    assert_eq!(record.ts, at(REQUESTED)?);
    assert_eq!(
        fake.fact_queries(),
        1,
        "no head is read for a request by name"
    );
    assert_eq!(watched_numbers(&first)?, vec![61]);
    Ok(())
}

#[test]
fn an_assignment_to_the_person_becomes_an_assigned_record() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_issue(7, &[PERSON])]);
    knows(
        &fake,
        7,
        json!({
            "__typename": "Issue",
            "number": 7,
            "state": "OPEN",
            "title": "Task 7",
            "url": "https://github.com/example-org/tasks/issues/7",
            "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{"login": PERSON}]},
            "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
                "__typename": "AssignedEvent",
                "createdAt": REQUESTED,
                "actor": actor("Bot", "example-implementer"),
                "assignee": {"__typename": "User", "login": PERSON},
            }]},
        }),
        None,
    );
    let outcome = run(&fake, &first_request()?, &ruled(60))?;

    let assigned = labelled(&outcome, "assigned");
    let record = assigned.first().context("one assigned record")?;
    assert_eq!(assigned.len(), 1);
    assert_eq!(
        record.pointer,
        format!(
            "github:example-org/tasks#7/assigned/{}",
            requested_seconds()?
        )
    );
    assert_eq!(
        record.text,
        "example-implementer[bot] assigned @example-person."
    );
    assert_eq!(
        record.raw,
        json!({"assignee": PERSON, "actor": "example-implementer[bot]", "actor_type": "Bot"})
    );
    Ok(())
}

#[test]
fn a_team_request_makes_no_record_and_no_watch_entry() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(59)]);
    knows(
        &fake,
        59,
        fact_pull(59, "OPEN", vec![to_team("research")], Vec::new()),
        None,
    );
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(60))?;

    assert!(labelled(&outcome, "review-request").is_empty());
    assert_eq!(watched_numbers(&first)?, Vec::<u64>::new());
    Ok(())
}

#[test]
fn a_closed_pull_request_leaves_the_watch_list() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    knows(
        &fake,
        58,
        fact_pull(
            58,
            "MERGED",
            vec![to_person(true)],
            vec![asked(&actor("Bot", "example-implementer"))],
        ),
        None,
    );
    let first = first_request()?;
    seed_watch(
        &first.state_dir,
        &BTreeMap::from([("github:example-org/tasks".to_owned(), BTreeSet::from([58]))]),
    )?;
    let outcome = run(&fake, &first, &ruled(60))?;

    assert!(labelled(&outcome, "review-request").is_empty());
    assert_eq!(fake.fact_queries(), 1);
    assert_eq!(watched_numbers(&first)?, Vec::<u64>::new());
    // Control: every watched item's facts were read, so the stream read to its end.
    assert!(!stopped_of(&outcome, &stream_id(&tasks()))?);
    Ok(())
}

#[test]
fn a_spent_facts_budget_leaves_the_rest_in_the_watch_list() -> Result<()> {
    let fake = fake();
    feed(
        &fake,
        (1..=12).map(|number| rest_issue(number, &[])).collect(),
    );
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(1))?;

    assert_eq!(fake.fact_queries(), 1);
    assert_eq!(watched_numbers(&first)?, vec![11, 12]);
    let warned = stream_warnings(&outcome);
    assert!(
        warned.contains(
            &"github:example-org/tasks: GitHub facts unread: 2 item(s); reason=graphql-budget; the run's GraphQL fact budget ran out"
                .to_owned()
        ),
        "{warned:?}"
    );
    // Items 11 and 12 wait on the watch list for a later run: the stream stopped short.
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    Ok(())
}

#[test]
fn an_unanswered_fact_query_keeps_its_items_in_the_watch_list() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    *fake.fact_errors.borrow_mut() =
        Some(json!([{"type": "RATE_LIMITED", "message": "slow down"}]));
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(60))?;

    assert_eq!(watched_numbers(&first)?, vec![58]);
    let warned = stream_warnings(&outcome);
    assert!(
        warned.contains(
            &"github:example-org/tasks: GitHub facts unread: 1 item(s); reason=unanswered-query; GitHub's GraphQL API did not answer the facts"
                .to_owned()
        ),
        "{warned:?}"
    );
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    Ok(())
}

#[test]
fn facts_merge_into_the_pull_request_records_raw() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    let mut facts = fact_pull(
        58,
        "OPEN",
        vec![to_person(true), to_team("research")],
        vec![asked(&actor("Bot", "example-implementer"))],
    );
    if let Some(fields) = facts.as_object_mut() {
        fields.insert("reviewDecision".to_owned(), json!("REVIEW_REQUIRED"));
    }
    knows(&fake, 58, facts, None);
    let outcome = run(&fake, &first_request()?, &ruled(60))?;

    let pull = outcome
        .records
        .iter()
        .find(|record| record.pointer == "github:example-org/tasks#58")
        .context("the pull request's own record")?;
    assert_eq!(
        pull.raw,
        json!({
            "author_type": "Bot",
            "state": "open",
            "assignees": [],
            "draft": false,
            "head": HEAD,
            "review_decision": "REVIEW_REQUIRED",
            "classic_protection": "present",
            "review_requests": [
                {"reviewer": PERSON, "team": false, "as_code_owner": true},
                {"reviewer": "research", "team": true, "as_code_owner": true},
            ],
        })
    );
    Ok(())
}

#[test]
fn a_ruleset_can_establish_the_required_code_owner_review() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58), rest_pull(59)]);
    for number in [58, 59] {
        let mut item = owner_pull(number);
        *item.get_mut("baseRef").context("base ref")? = Value::Null;
        *item.get_mut("baseRefName").context("base name")? = json!("release/topic");
        knows(
            &fake,
            number,
            item,
            Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
        );
    }
    let url = format!(
        "{}/repos/example-org/tasks/rules/branches/release%2Ftopic?per_page=100",
        api_base()
    );
    fake.page(&url, page(vec![
        json!({"type":"pull_request","parameters":{"require_code_owner_review":true}}),
        json!({"type":"required_status_checks","parameters":{"required_status_checks":[{"context":"test"}]}}),
    ]));
    let outcome = run(&fake, &first_request()?, &ruled(60))?;
    assert_eq!(
        labelled(&outcome, "review-request").len(),
        2,
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|read| **read == url)
            .count(),
        1
    );
    Ok(())
}

#[test]
fn a_truncated_ruleset_answer_does_not_fall_back_to_an_incomplete_rule() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let url = format!(
        "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
        api_base()
    );
    let mut answer = page(vec![
        json!({"type":"pull_request","parameters":{"require_code_owner_review":true}}),
    ]);
    answer.next = Some(format!("{url}&page=2"));
    fake.page(&url, answer);
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(60))?;
    assert!(labelled(&outcome, "review-request").is_empty());
    assert_eq!(watched_numbers(&first)?, vec![58]);
    Ok(())
}

#[test]
fn branch_rule_reads_do_not_exceed_the_paid_rest_budget() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    let first = first_request()?;
    seed_watch(
        &first.state_dir,
        &BTreeMap::from([("github:example-org/tasks".to_owned(), BTreeSet::from([58]))]),
    )?;
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let mut configured = ruled(60);
    configured.request_budget = 1;
    let outcome = run(&fake, &first, &configured)?;
    assert!(
        fake.get_log.borrow().len() <= 1,
        "{:?}",
        fake.get_log.borrow()
    );
    assert!(labelled(&outcome, "review-request").is_empty());
    assert_eq!(watched_numbers(&first)?, vec![58]);
    assert!(stopped_of(&outcome, "github:example-org/tasks")?);
    Ok(())
}

#[test]
fn a_busy_repository_reads_watched_readiness_even_while_its_backlog_continues() -> Result<()> {
    let fake = fake();
    for since in [SINCE, UPDATED] {
        feed_since(&fake, since, (58..=65).map(rest_pull).collect());
    }
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let mut request = first_request()?;
    let stream = stream_id(&tasks());
    seed_watch(
        &request.state_dir,
        &BTreeMap::from([(stream.clone(), BTreeSet::from([58]))]),
    )?;
    let mut configured = ruled(60);
    configured.repo_budget = 10;
    for _ in 0..2 {
        fake.get_log.borrow_mut().clear();
        let outcome = run(&fake, &request, &configured)?;
        assert!(stopped_of(&outcome, &stream)?);
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            1,
            "{:?}",
            outcome.warnings
        );
        assert!(fake.get_log.borrow().len() <= 10);
        let next = cursor_of(&outcome, &stream)?.context("busy repository cursor")?;
        let previous = request.cursors.insert(stream.clone(), next.clone());
        assert_ne!(previous.as_deref(), Some(next.as_str()));
    }
    Ok(())
}

#[test]
fn a_multi_page_feed_keeps_its_last_repository_slot_for_watched_readiness() -> Result<()> {
    let fake = fake();
    let first = issues_url(&api_base(), &tasks(), SINCE);
    let second = format!("{first}&after=70");
    let third = format!("{first}&after=71");
    for (url, number, next) in [(&first, 70, &second), (&second, 71, &third)] {
        let mut answer = page(vec![rest_issue(number, &[])]);
        answer.next = Some(next.clone());
        fake.page(url, answer);
    }
    fake.page(&third, page(vec![rest_issue(72, &[])]));
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let request = first_request()?;
    let stream = stream_id(&tasks());
    seed_watch(
        &request.state_dir,
        &BTreeMap::from([(stream.clone(), BTreeSet::from([58]))]),
    )?;
    let mut configured = ruled(60);
    configured.repo_budget = 3;
    let outcome = run(&fake, &request, &configured)?;

    assert_eq!(
        labelled(&outcome, "review-request").len(),
        1,
        "{:?}",
        outcome.warnings
    );
    assert!(stopped_of(&outcome, &stream)?);
    let sent = fake.get_log.borrow();
    assert_eq!(sent.len(), 3);
    assert!(!sent.contains(&third), "{sent:?}");
    Ok(())
}

#[test]
fn a_failed_ruleset_read_leaves_the_request_waiting() -> Result<()> {
    let url = format!(
        "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
        api_base()
    );
    let forbidden = format!(
        r#"GitHub answered 403 Forbidden {{"message":"Resource not accessible by integration"}}, to GET {url}"#
    );
    let bad_gateway = format!("GitHub answered 502 Bad Gateway <html>, to GET {url}");
    for failure in [None, Some("403"), Some("5xx"), Some("network")] {
        let fake = fake();
        feed(&fake, vec![rest_pull(58)]);
        knows(
            &fake,
            58,
            owner_pull(58),
            Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
        );
        match failure {
            Some("403") => {
                fake.failures
                    .borrow_mut()
                    .insert(url.clone(), forbidden.clone());
            }
            Some("5xx") => {
                fake.failures
                    .borrow_mut()
                    .insert(url.clone(), bad_gateway.clone());
            }
            Some(_) => {
                fake.no_answer.borrow_mut().insert(url.clone(), 3);
            }
            None => {}
        }
        let first = first_request()?;
        let outcome = run(&fake, &first, &ruled(60))?;
        let records = labelled(&outcome, "review-request").len();
        let warned = stream_warnings(&outcome)
            .iter()
            .any(|warning| warning.contains("1 item(s); reason=unread-branch-rules"));
        if failure.is_none() {
            // The control: the same request with the ruleset read is ready.
            assert_eq!((records, warned), (1, false), "{:?}", outcome.warnings);
            continue;
        }
        assert_eq!(
            (records, warned),
            (0, true),
            "{failure:?}: {:?}",
            outcome.warnings
        );
        assert_eq!(watched_numbers(&first)?, vec![58], "{failure:?}");
    }
    Ok(())
}

#[test]
fn readable_classic_protection_is_used_when_the_rules_endpoint_is_missing() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let url = format!(
        "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
        api_base()
    );
    let mut answer = page(Vec::new());
    answer.kind = PageKind::Missing;
    fake.page(&url, answer);
    let outcome = run(&fake, &first_request()?, &ruled(60))?;
    assert_eq!(
        labelled(&outcome, "review-request").len(),
        1,
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

#[test]
fn a_hidden_reviewer_warns_once_without_poisoning_its_ten_item_query() -> Result<()> {
    let fake = fake();
    feed(&fake, (58..68).map(rest_pull).collect());
    for number in 58..68 {
        let mut item = owner_pull(number);
        if number == 58 {
            item.pointer_mut("/reviewRequests/nodes")
                .and_then(Value::as_array_mut)
                .context("pending requests")?
                .extend([
                    json!({"asCodeOwner": true, "requestedReviewer": null}),
                    json!({"asCodeOwner": false, "requestedReviewer": null}),
                ]);
        }
        knows(
            &fake,
            number,
            item,
            Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
        );
    }
    let first = first_request()?;
    let outcome = run(&fake, &first, &ruled(60))?;
    let pulls = labelled(&outcome, "pull_request");
    assert_eq!(pulls.len(), 10);
    for number in 58..68 {
        let pointer = format!("github:example-org/tasks#{number}");
        let pull = pulls
            .iter()
            .find(|record| record.pointer == pointer)
            .context("each item retains its facts")?;
        assert_eq!(pull.raw.get("head"), Some(&json!(HEAD)), "{pointer}");
    }
    let hidden = pulls
        .iter()
        .find(|record| record.pointer == "github:example-org/tasks#58")
        .context("item with hidden reviewer")?;
    let pending = hidden
        .raw
        .get("review_requests")
        .and_then(Value::as_array)
        .context("stored pending requests")?;
    assert_eq!(pending.len(), 3);
    assert_eq!(
        pending.get(1),
        Some(&json!({"reviewer": null, "team": null, "as_code_owner": true}))
    );
    let requests = labelled(&outcome, "review-request");
    assert_eq!(requests.len(), 9);
    assert!(requests
        .iter()
        .all(|record| !record.pointer.starts_with("github:example-org/tasks#58/")));
    let warnings = stream_warnings(&outcome);
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    let warning = warnings.first().context("hidden reviewer warning")?;
    assert!(warning.contains("github:example-org/tasks#58"), "{warning}");
    assert!(
        warning.contains("2 pending review request(s) with a hidden reviewer"),
        "{warning}"
    );
    let log = take_logged(&fake)?;
    assert!(
        log.iter().any(
            |line| line.get("item") == Some(&json!("github:example-org/tasks#58"))
                && line.get("verdict") == Some(&json!("waiting"))
                && line.get("why") == Some(&json!("hidden-code-owner-reviewer"))
        ),
        "{log:?}"
    );
    assert_eq!(watched_numbers(&first)?.len(), 10);
    assert_eq!(fake.fact_queries(), 2);
    Ok(())
}

#[test]
fn a_persons_direct_request_keeps_hidden_code_owner_facts() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        fact_pull(
            58,
            "OPEN",
            vec![
                to_person(false),
                json!({"asCodeOwner": true, "requestedReviewer": null}),
            ],
            vec![asked(&actor("User", "ada"))],
        ),
        None,
    );
    let outcome = run(&fake, &first_request()?, &ruled(60))?;
    let requests = labelled(&outcome, "review-request");
    let record = requests.first().context("direct request is kept")?;
    assert_eq!(requests.len(), 1);
    assert_eq!(record.raw.get("kind"), Some(&json!("by_name")));
    assert_eq!(
        record.raw.pointer("/review_requests/1"),
        Some(&json!({
            "reviewer": null, "team": null, "as_code_owner": true,
        }))
    );
    assert_eq!(stream_warnings(&outcome).len(), 1);
    Ok(())
}

/// `value` with the field at `path` replaced.
pub(super) fn changed(mut value: Value, path: &str, replacement: Value) -> Result<Value> {
    *value.pointer_mut(path).context("fixture field")? = replacement;
    Ok(value)
}

#[test]
fn a_head_with_no_checks_is_ready_when_the_rules_require_none() -> Result<()> {
    let no_contexts = |item: Value| {
        changed(
            item,
            "/baseRef/branchProtectionRule/requiredStatusCheckContexts",
            json!([]),
        )
    };
    let rollup = "/commits/nodes/0/commit/statusCheckRollup";
    let approved = || fact_head(HEAD, "COMPLETED", Some("SUCCESS"));
    let null_rollup = changed(approved(), rollup, Value::Null)?;
    let empty_rollup = changed(approved(), &format!("{rollup}/contexts/nodes"), json!([]))?;
    // Control: classic protection GitHub would not show, so a ruleset alone names the rules,
    // and a check the classic rule requires could still be missing from the head.
    let unreadable_classic = changed(owner_pull(58), "/baseRef", json!({}))?;
    let ruleset = format!(
        "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
        api_base()
    );
    let cases = [
        (no_contexts(owner_pull(58))?, null_rollup.clone(), false, 1),
        (no_contexts(owner_pull(58))?, empty_rollup, false, 1),
        (unreadable_classic, null_rollup.clone(), true, 0),
        // Control: the rules name a check, which the head does not report yet.
        (owner_pull(58), null_rollup, false, 0),
    ];
    for (index, (item, head, with_ruleset, expected)) in cases.into_iter().enumerate() {
        let fake = fake();
        feed(&fake, vec![rest_pull(58)]);
        knows(&fake, 58, item, Some(head));
        if with_ruleset {
            fake.page(
                &ruleset,
                page(vec![json!({
                    "type": "pull_request",
                    "parameters": {"require_code_owner_review": true},
                })]),
            );
        }
        let first = first_request()?;
        let outcome = run(&fake, &first, &ruled(60))?;
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            expected,
            "case {index}: {:?}",
            outcome.warnings
        );
        if expected == 0 {
            assert!(
                stream_warnings(&outcome)
                    .iter()
                    .any(|warning| warning.contains("1 item(s); reason=incomplete-facts")),
                "case {index}: {:?}",
                outcome.warnings
            );
            assert_eq!(watched_numbers(&first)?, vec![58], "case {index}");
        }
    }
    Ok(())
}

#[test]
fn a_limited_token_cannot_tell_a_head_with_no_checks() -> Result<()> {
    for limited in [false, true] {
        let fake = FakeGithub {
            readiness_limited: limited,
            ..fake()
        };
        feed(&fake, vec![rest_pull(58)]);
        let item = changed(
            owner_pull(58),
            "/baseRef/branchProtectionRule/requiredStatusCheckContexts",
            json!([]),
        )?;
        let head = changed(
            fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
            "/commits/nodes/0/commit/statusCheckRollup",
            Value::Null,
        )?;
        knows(&fake, 58, item, Some(head));
        let outcome = run(&fake, &first_request()?, &ruled(60))?;
        let warned = stream_warnings(&outcome)
            .iter()
            .any(|warning| warning.contains("1 item(s); reason=unread-required-statuses"));
        assert_eq!(
            (labelled(&outcome, "review-request").len(), warned),
            if limited { (0, true) } else { (1, false) },
            "{:?}",
            outcome.warnings
        );
    }
    Ok(())
}

#[test]
fn a_ruleset_gate_the_source_does_not_read_keeps_a_head_with_no_checks_waiting() -> Result<()> {
    let pull_rule = json!({
        "type": "pull_request",
        "parameters": {"require_code_owner_review": true},
    });
    let status_rule = json!({
        "type": "required_status_checks",
        "parameters": {"required_status_checks": [{"context": "test"}]},
    });
    let workflow_rule = json!({
        "type": "workflows",
        "parameters": {"workflows": [{
            "path": ".github/workflows/required.yml", "repository_id": 1, "ref": "refs/heads/main",
        }]},
    });
    let ruleset = format!(
        "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
        api_base()
    );
    // Each case: the rules, then why the request waits, or `None` when it is ready.
    for (name, rules, waits) in [
        // Controls: a ruleset with no check, or with a rule that never waits on a result.
        ("no required check", vec![pull_rule.clone()], None),
        (
            "a deletion rule",
            vec![pull_rule.clone(), json!({"type": "deletion"})],
            None,
        ),
        (
            "a required status",
            vec![pull_rule.clone(), status_rule],
            Some("incomplete-facts"),
        ),
        // A required workflow blocks the merge until it runs, and names no status context.
        (
            "a required workflow",
            vec![pull_rule.clone(), workflow_rule],
            Some("unread-gate:workflows"),
        ),
        // A rule type this build does not know fails closed.
        (
            "an unknown rule",
            vec![pull_rule, json!({"type": "some_new_gate"})],
            Some("unread-gate:some_new_gate"),
        ),
    ] {
        let fake = fake();
        feed(&fake, vec![rest_pull(58)]);
        let item = changed(owner_pull(58), "/baseRef", Value::Null)?;
        let head = changed(
            fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
            "/commits/nodes/0/commit/statusCheckRollup",
            Value::Null,
        )?;
        knows(&fake, 58, item, Some(head));
        fake.page(&ruleset, page(rules));
        let first = first_request()?;
        let outcome = run(&fake, &first, &ruled(60))?;
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            usize::from(waits.is_none()),
            "{name}: {:?}",
            outcome.warnings
        );
        let Some(why) = waits else {
            continue;
        };
        assert_eq!(
            whys(&fake)?,
            vec![("github:example-org/tasks#58".to_owned(), why.to_owned())],
            "{name}"
        );
        let warned = if why == "incomplete-facts" {
            "1 item(s); reason=incomplete-facts"
        } else {
            "item count unknown; reason=unread-gate"
        };
        assert!(
            stream_warnings(&outcome)
                .iter()
                .any(|warning| warning.contains(warned)),
            "{name}: {:?}",
            outcome.warnings
        );
        assert_eq!(watched_numbers(&first)?, vec![58], "{name}");
    }
    Ok(())
}

/// The facts-unread lines the source logged, as standard error carries them.
fn facts_unread_lines(fake: &FakeGithub) -> Result<Vec<Value>> {
    fake.logged
        .borrow()
        .iter()
        .map(Event::line)
        .map(|line| serde_json::from_str::<Value>(&line).context("a logged line is JSON"))
        .filter(|line| {
            line.as_ref().map_or(true, |line| {
                line.get("event") == Some(&json!("facts-unread"))
            })
        })
        .collect()
}

/// Pull requests `numbers` on `main`, each a code-owner request whose head has one passing
/// required check, under a ruleset that requires code-owner review and holds `gates` too.
/// Returns the run and the fake it read.
fn passing_heads_under(numbers: &[u64], gates: &[Value]) -> Result<(FakeGithub, SourceOutcome)> {
    let fake = fake();
    feed(
        &fake,
        numbers.iter().map(|number| rest_pull(*number)).collect(),
    );
    for number in numbers {
        knows(
            &fake,
            *number,
            owner_pull(*number),
            Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
        );
    }
    let mut rules = vec![json!({
        "type": "pull_request",
        "parameters": {"require_code_owner_review": true},
    })];
    rules.extend(gates.iter().cloned());
    fake.page(
        &format!(
            "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
            api_base()
        ),
        page(rules),
    );
    let outcome = run(&fake, &first_request()?, &ruled(60))?;
    Ok((fake, outcome))
}

/// The `why` of each logged review-request line, by item.
fn whys(fake: &FakeGithub) -> Result<Vec<(String, String)>> {
    Ok(take_logged(fake)?
        .iter()
        .filter(|line| line.get("to") == Some(&json!("person")))
        .map(|line| {
            (
                line.get("item")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                line.get("why")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
            )
        })
        .collect())
}

#[test]
fn a_head_with_a_passing_check_waits_on_a_required_workflow() -> Result<()> {
    let (fake, outcome) = passing_heads_under(
        &[58],
        &[json!({
            "type": "workflows",
            "parameters": {"workflows": [{
                "path": ".github/workflows/required.yml", "repository_id": 1, "ref": "refs/heads/main",
            }]},
        })],
    )?;
    assert!(
        labelled(&outcome, "review-request").is_empty(),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        whys(&fake)?,
        vec![(
            "github:example-org/tasks#58".to_owned(),
            "unread-gate:workflows".to_owned()
        )]
    );
    Ok(())
}

#[test]
fn a_head_with_a_passing_check_is_ready_under_a_deletion_rule() -> Result<()> {
    // Control: a rule that never waits on a result leaves the request ready.
    let (fake, outcome) = passing_heads_under(&[58], &[json!({"type": "deletion"})])?;
    assert_eq!(
        labelled(&outcome, "review-request").len(),
        1,
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        whys(&fake)?,
        vec![("github:example-org/tasks#58".to_owned(), "ready".to_owned())]
    );
    assert_eq!(facts_unread_lines(&fake)?, Vec::<Value>::new());
    Ok(())
}

#[test]
fn an_unknown_ruleset_gate_keeps_requests_waiting_and_is_logged_once_per_branch() -> Result<()> {
    let (fake, outcome) = passing_heads_under(
        &[58, 59],
        &[
            json!({"type": "some_new_gate"}),
            json!({"type": "code_scanning", "parameters": {"code_scanning_tools": []}}),
        ],
    )?;
    assert!(
        labelled(&outcome, "review-request").is_empty(),
        "{:?}",
        outcome.warnings
    );
    let gate = "unread-gate:code_scanning,some_new_gate".to_owned();
    assert_eq!(
        whys(&fake)?,
        vec![
            ("github:example-org/tasks#58".to_owned(), gate.clone()),
            ("github:example-org/tasks#59".to_owned(), gate),
        ]
    );
    // One line for the repository's base branch, however many requests wait on it.
    assert_eq!(
        facts_unread_lines(&fake)?,
        vec![json!({
            "event": "facts-unread", "stream": "github:example-org/tasks",
            "reason": "unread-gate", "count": null, "retryable": false,
        })]
    );
    // GitHub's names of the branch and its rules reach only the job log.
    let warnings = outcome
        .warnings
        .iter()
        .filter(|warning| warning.stream.as_deref() == Some("github:example-org/tasks"))
        .filter(|warning| warning.message.contains("reason=unread-gate"))
        .collect::<Vec<_>>();
    let [warning] = warnings.as_slice() else {
        anyhow::bail!("want one unread-gate warning: {:?}", outcome.warnings);
    };
    for name in ["main", "some_new_gate", "code_scanning"] {
        assert!(!warning.message.contains(name), "{warning:?}");
    }
    assert!(
        warning.detail.as_deref().is_some_and(|detail| detail
            .contains("GitHub facts unread: item count unknown; reason=unread-gate; branch main")
            && detail.contains("code_scanning,some_new_gate")),
        "{warning:?}"
    );
    Ok(())
}

/// One reviewer's latest opinion of a head.
fn head_review(state: &str, login: &str, commit: &str) -> Value {
    json!({
        "state": state,
        "submittedAt": "2026-10-25T10:30:00Z",
        "author": actor("Bot", login),
        "commit": {"oid": commit},
    })
}

/// A `pull_request` ruleset rule that requires code-owner review and `count` approving reviews.
fn owner_rule(count: u64) -> Value {
    json!({"type": "pull_request", "parameters": {
        "require_code_owner_review": true,
        "required_approving_review_count": count,
    }})
}

/// What GitHub answers as the `baseRef` of a branch with no classic protection.
fn unprotected() -> Value {
    json!({"branchProtectionRule": null})
}

/// Pull request 58 with `base_ref` as GitHub's `baseRef` and no review decision, as GitHub
/// answers for a branch without classic protection whose ruleset requires no approving
/// review. `rules` are the branch's ruleset rules; `reviews` the latest opinionated reviews
/// of its head, whose one required check passed; and `merge_state` the head's
/// `mergeStateStatus`, null when `None`.
fn ruleset_only(
    base_ref: Value,
    merge_state: Option<&str>,
    rules: Vec<Value>,
    reviews: &[Value],
) -> Result<(FakeGithub, SourceOutcome)> {
    ruleset_only_with(base_ref, HeadReads::answering(merge_state), rules, reviews)
}

/// What the head reads of a ruleset-only run answer, and what the run may spend on them.
#[derive(Clone, Copy)]
struct HeadReads<'a> {
    /// The merge state the first head read answers, absent from the answer when `None`.
    first: Option<&'a str>,
    /// The merge state every later read answers, as GitHub does once it has worked out
    /// whether the change merges.
    later: Option<&'a str>,
    /// The commit the head read answers for.
    oid: &'a str,
    /// The run's fact-query budget.
    budget: u32,
}

impl<'a> HeadReads<'a> {
    /// A head read at the pull request's head answering `first`, in a run that can pay for
    /// every read.
    const fn answering(first: Option<&'a str>) -> Self {
        Self {
            first,
            later: None,
            oid: HEAD,
            budget: 60,
        }
    }
}

/// As [`ruleset_only`], with the head reads `reads` describes.
fn ruleset_only_with(
    base_ref: Value,
    reads: HeadReads<'_>,
    rules: Vec<Value>,
    reviews: &[Value],
) -> Result<(FakeGithub, SourceOutcome)> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    let mut item = changed(owner_pull(58), "/baseRef", base_ref)?;
    item.as_object_mut()
        .context("the fixture is an object")?
        .insert("reviewDecision".to_owned(), Value::Null);
    let with_state = |state: Option<&str>| -> Result<Value> {
        let mut head = changed(
            fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
            "/latestOpinionatedReviews/nodes",
            Value::Array(reviews.to_vec()),
        )?;
        head = changed(head, "/headRefOid", json!(reads.oid))?;
        head = changed(head, "/commits/nodes/0/commit/oid", json!(reads.oid))?;
        changed(head, "/mergeStateStatus", json!(state))
    };
    knows(&fake, 58, item, Some(with_state(reads.first)?));
    if let Some(later) = reads.later {
        fake.heads_again
            .borrow_mut()
            .insert("example-org/tasks#58".to_owned(), with_state(Some(later))?);
    }
    fake.page(
        &format!(
            "{}/repos/example-org/tasks/rules/branches/main?per_page=100",
            api_base()
        ),
        page(rules),
    );
    let outcome = run(&fake, &first_request()?, &ruled(reads.budget))?;
    Ok((fake, outcome))
}

/// One ruleset-only case: its name, the `baseRef`, the merge state, the ruleset rules, the
/// head's reviews, and the reason the request is logged with.
type RulesetCase<'a> = (
    &'a str,
    Value,
    Option<&'a str>,
    Vec<Value>,
    Vec<Value>,
    &'a str,
);

/// Runs each case, and checks the request's logged reason, and that a record is made only for
/// `ready`.
fn ruleset_only_cases(cases: Vec<RulesetCase<'_>>) -> Result<()> {
    for (name, base_ref, merge_state, rules, reviews, why) in cases {
        let (fake, outcome) = ruleset_only(base_ref, merge_state, rules, &reviews)?;
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            usize::from(why == "ready"),
            "{name}: {:?}",
            outcome.warnings
        );
        assert_eq!(
            whys(&fake)?,
            vec![("github:example-org/tasks#58".to_owned(), why.to_owned())],
            "{name}"
        );
    }
    Ok(())
}

#[test]
fn a_ruleset_only_change_blocked_on_the_persons_review_is_ready() -> Result<()> {
    // The shape of a real change: no classic protection, a ruleset that requires code-owner
    // review and no approving review, so GitHub answers no review decision; the merge is
    // blocked, someone else approved the head, and the required check passed.
    ruleset_only_cases(vec![(
        "blocked, approved at the head",
        unprotected(),
        Some("BLOCKED"),
        vec![owner_rule(0)],
        vec![head_review("APPROVED", "example-reviewer", HEAD)],
        "ready",
    )])
}

#[test]
fn a_ruleset_only_change_github_would_merge_does_not_need_the_person() -> Result<()> {
    // A code-owner request GitHub keeps pending after the rule is met: another owner of the
    // path approved, or the owned file left the diff. Only the merge state tells.
    let approved = || vec![head_review("APPROVED", "example-reviewer", HEAD)];
    ruleset_only_cases(vec![
        (
            "another code owner approved",
            unprotected(),
            Some("CLEAN"),
            vec![owner_rule(0)],
            vec![head_review("APPROVED", "example-other-owner", HEAD)],
            "approved",
        ),
        (
            "the owned file left the diff",
            unprotected(),
            Some("CLEAN"),
            vec![owner_rule(0)],
            approved(),
            "approved",
        ),
        (
            "mergeable with hooks",
            unprotected(),
            Some("HAS_HOOKS"),
            vec![owner_rule(0)],
            approved(),
            "approved",
        ),
        (
            "mergeable with a failing optional check",
            unprotected(),
            Some("UNSTABLE"),
            vec![owner_rule(0)],
            approved(),
            "approved",
        ),
    ])
}

#[test]
fn a_change_that_cannot_merge_waits_with_the_reason_its_merge_state_gives() -> Result<()> {
    let approved = || vec![head_review("APPROVED", "example-reviewer", HEAD)];
    let case = |name, merge_state, why| {
        (
            name,
            unprotected(),
            merge_state,
            vec![owner_rule(0)],
            approved(),
            why,
        )
    };
    ruleset_only_cases(vec![
        // No review merges a change that conflicts with its base, or one the branch requires
        // to take its base first, so neither is an unread fact.
        case("conflicting", Some("DIRTY"), "merge-conflict"),
        case("behind its base", Some("BEHIND"), "behind-base"),
        // A state the source cannot read, and a head read that answered none at all.
        case(
            "a state this build does not know",
            Some("DRAFT"),
            "incomplete-facts",
        ),
        case("no merge state", None, "incomplete-facts"),
        // Control: a blocked merge still derives.
        case("blocked", Some("BLOCKED"), "ready"),
    ])
}

#[test]
fn a_merge_state_github_has_not_worked_out_is_asked_for_once_more() -> Result<()> {
    let approved = || vec![head_review("APPROVED", "example-reviewer", HEAD)];
    // GitHub answers UNKNOWN while it has not worked out whether the change merges, and the
    // question starts the work, so the run asks once more a moment later.
    let (answered, outcome) = ruleset_only_with(
        unprotected(),
        HeadReads {
            later: Some("BLOCKED"),
            ..HeadReads::answering(Some("UNKNOWN"))
        },
        vec![owner_rule(0)],
        &approved(),
    )?;
    assert_eq!(
        labelled(&outcome, "review-request").len(),
        1,
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        whys(&answered)?,
        vec![("github:example-org/tasks#58".to_owned(), "ready".to_owned())]
    );
    assert_eq!(merge_state_queries(&answered), 2);
    assert_eq!(*answered.slept.borrow(), [MERGE_STATE_PAUSE]);

    // One that still does not know leaves the facts incomplete.
    let (unknown, outcome) = ruleset_only_with(
        unprotected(),
        HeadReads {
            later: Some("UNKNOWN"),
            ..HeadReads::answering(Some("UNKNOWN"))
        },
        vec![owner_rule(0)],
        &approved(),
    )?;
    assert!(labelled(&outcome, "review-request").is_empty());
    assert_eq!(
        whys(&unknown)?,
        vec![(
            "github:example-org/tasks#58".to_owned(),
            "incomplete-facts".to_owned()
        )]
    );
    assert_eq!(merge_state_queries(&unknown), 2);
    assert_eq!(*unknown.slept.borrow(), [MERGE_STATE_PAUSE]);
    Ok(())
}

#[test]
fn the_second_read_of_an_uncomputed_merge_state_is_paid_from_the_fact_budget() -> Result<()> {
    let approved = [head_review("APPROVED", "example-reviewer", HEAD)];
    // The item query and the head read cost one fact query each, so a budget of 2 leaves
    // nothing for the second head read and the merge state stays unknown; 3 pays for it.
    for (budget, why, merge_reads) in [(2, "incomplete-facts", 1), (3, "ready", 2)] {
        let (fake, outcome) = ruleset_only_with(
            unprotected(),
            HeadReads {
                later: Some("BLOCKED"),
                budget,
                ..HeadReads::answering(Some("UNKNOWN"))
            },
            vec![owner_rule(0)],
            &approved,
        )?;
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            usize::from(why == "ready"),
            "budget {budget}: {:?}",
            outcome.warnings
        );
        assert_eq!(
            whys(&fake)?,
            vec![("github:example-org/tasks#58".to_owned(), why.to_owned())],
            "budget {budget}"
        );
        assert_eq!(
            (merge_state_queries(&fake), fake.fact_queries()),
            (merge_reads, merge_reads + 1),
            "budget {budget}"
        );
        // The run pauses only before a second read it can pay for.
        assert_eq!(
            *fake.slept.borrow(),
            vec![MERGE_STATE_PAUSE; merge_reads - 1],
            "budget {budget}"
        );
    }
    Ok(())
}

#[test]
fn a_head_read_at_another_commit_decides_nothing() -> Result<()> {
    // GitHub answered the head read for a commit the pull request no longer points at: how
    // mergeable it says that commit is says nothing of the change.
    let (fake, outcome) = ruleset_only_with(
        unprotected(),
        HeadReads {
            oid: OLDER,
            ..HeadReads::answering(Some("CLEAN"))
        },
        vec![owner_rule(0)],
        &[head_review("APPROVED", "example-reviewer", OLDER)],
    )?;
    assert!(
        labelled(&outcome, "review-request").is_empty(),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        whys(&fake)?,
        vec![(
            "github:example-org/tasks#58".to_owned(),
            "no-head-facts".to_owned()
        )]
    );
    Ok(())
}

/// How many of the run's GraphQL queries asked for a merge state: GitHub works out a merge
/// to answer one.
fn merge_state_queries(fake: &FakeGithub) -> usize {
    fake.graphql_log
        .borrow()
        .iter()
        .filter(|request| {
            request
                .get("query")
                .and_then(Value::as_str)
                .is_some_and(|query| query.contains("mergeStateStatus"))
        })
        .count()
}

#[test]
fn a_review_decision_cannot_make_a_conflicting_change_ready() -> Result<()> {
    for (state, expected, reads) in [
        (Some("DIRTY"), "merge-conflict", 1),
        (Some("BLOCKED"), "ready", 1),
        (Some("UNKNOWN"), "incomplete-facts", 2),
        (None, "incomplete-facts", 1),
    ] {
        let fake = fake();
        feed(&fake, vec![rest_pull(58)]);
        let head = changed(
            fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
            "/mergeStateStatus",
            json!(state),
        )?;
        knows(&fake, 58, owner_pull(58), Some(head));
        let outcome = run(&fake, &first_request()?, &ruled(60))?;
        assert_eq!(
            whys(&fake)?,
            vec![(
                "github:example-org/tasks#58".to_owned(),
                expected.to_owned()
            )],
        );
        assert_eq!(
            labelled(&outcome, "review-request").len(),
            usize::from(expected == "ready")
        );
        assert_eq!(merge_state_queries(&fake), reads, "{state:?}");
    }
    Ok(())
}

#[test]
fn only_an_item_whose_readiness_turns_on_the_merge_state_costs_a_merge() -> Result<()> {
    // The derived item's head read asks GitHub for its merge state.
    let (derived, _) = ruleset_only(
        unprotected(),
        Some("BLOCKED"),
        vec![owner_rule(0)],
        &[head_review("APPROVED", "example-reviewer", HEAD)],
    )?;
    assert_eq!(merge_state_queries(&derived), 1);
    // An item the source cannot derive gets no head read, so GitHub tries no merge for it.
    let (undecided, _) = ruleset_only(
        unprotected(),
        Some("BLOCKED"),
        vec![owner_rule(1)],
        &[head_review("APPROVED", "example-reviewer", HEAD)],
    )?;
    assert_eq!(merge_state_queries(&undecided), 0);
    Ok(())
}

#[test]
fn review_rules_the_source_cannot_judge_leave_the_review_state_unknown() -> Result<()> {
    let approved = || vec![head_review("APPROVED", "example-reviewer", HEAD)];
    let rule = |parameters: Value| {
        let mut rule = owner_rule(0);
        if let (Some(into), Some(from)) = (
            rule.pointer_mut("/parameters")
                .and_then(Value::as_object_mut),
            parameters.as_object(),
        ) {
            into.extend(from.clone());
        }
        rule
    };
    let team = json!({"minimum_approvals": 1, "file_patterns": ["*"],
        "reviewer": {"id": 1, "type": "Team"}});
    ruleset_only_cases(vec![
        // GitHub answers a review decision when the ruleset requires approvals, so a null one
        // with a count is no state the source knows.
        (
            "one approving review required",
            unprotected(),
            Some("BLOCKED"),
            vec![owner_rule(1)],
            approved(),
            "incomplete-facts",
        ),
        (
            "a count-0 rule beside a count-2 rule",
            unprotected(),
            Some("BLOCKED"),
            vec![owner_rule(0), owner_rule(2)],
            approved(),
            "incomplete-facts",
        ),
        (
            "a count-2 rule beside a count-0 rule",
            unprotected(),
            Some("BLOCKED"),
            vec![owner_rule(2), owner_rule(0)],
            approved(),
            "incomplete-facts",
        ),
        (
            "no approving review count",
            unprotected(),
            Some("BLOCKED"),
            vec![json!({"type": "pull_request",
                "parameters": {"require_code_owner_review": true}})],
            approved(),
            "incomplete-facts",
        ),
        // A merge blocked by a reviewer team or by unresolved threads is no sign the person
        // is needed.
        (
            "a required reviewer team",
            unprotected(),
            Some("BLOCKED"),
            vec![rule(json!({"required_reviewers": [team]}))],
            approved(),
            "incomplete-facts",
        ),
        (
            "review threads must be resolved",
            unprotected(),
            Some("BLOCKED"),
            vec![rule(json!({"required_review_thread_resolution": true}))],
            approved(),
            "incomplete-facts",
        ),
        // Control: the same rules switched off still derive.
        (
            "a reviewer team with no minimum, threads not required",
            unprotected(),
            Some("BLOCKED"),
            vec![rule(json!({
                "required_reviewers": [{"minimum_approvals": 0, "file_patterns": ["*"],
                    "reviewer": {"id": 1, "type": "Team"}}],
                "required_review_thread_resolution": false,
            }))],
            approved(),
            "ready",
        ),
    ])
}

#[test]
fn a_rule_that_blocks_a_merge_for_another_reason_leaves_the_review_state_unknown() -> Result<()> {
    // A branch rule can keep the merge state BLOCKED with every review in place, so BLOCKED
    // then says nothing about the code-owner review.
    let approved = || vec![head_review("APPROVED", "example-reviewer", HEAD)];
    let case = |name, rules, why| (name, unprotected(), Some("BLOCKED"), rules, approved(), why);
    ruleset_only_cases(vec![
        case(
            "the base branch may not be updated",
            vec![owner_rule(0), json!({"type": "update"})],
            "incomplete-facts",
        ),
        case(
            "commits must be signed",
            vec![owner_rule(0), json!({"type": "required_signatures"})],
            "incomplete-facts",
        ),
        case(
            "the branch has a merge queue",
            vec![owner_rule(0), json!({"type": "merge_queue"})],
            "incomplete-facts",
        ),
        // Control: the rule types a real guarded branch uses today, where BLOCKED does mean
        // the code-owner review is missing.
        case(
            "rules that block no merge of their own",
            vec![
                owner_rule(0),
                json!({"type": "deletion"}),
                json!({"type": "non_fast_forward"}),
                json!({"type": "required_linear_history"}),
                json!({"type": "copilot_code_review"}),
                json!({"type": "required_status_checks",
                    "parameters": {"required_status_checks": [{"context": "test"}]}}),
            ],
            "ready",
        ),
    ])
}

#[test]
fn a_ruleset_only_change_counts_only_another_reviewers_approval_of_the_head() -> Result<()> {
    let case = |name, reviews, why| {
        (
            name,
            unprotected(),
            Some("BLOCKED"),
            vec![owner_rule(0)],
            reviews,
            why,
        )
    };
    ruleset_only_cases(vec![
        case(
            "changes requested at the head",
            vec![
                head_review("APPROVED", "example-reviewer", HEAD),
                head_review("CHANGES_REQUESTED", "example-other", HEAD),
            ],
            "changes-requested",
        ),
        case(
            "an approval of an older commit",
            vec![head_review("APPROVED", "example-reviewer", OLDER)],
            "unreviewed-head",
        ),
        case(
            "a dismissed review",
            vec![head_review("DISMISSED", "example-reviewer", HEAD)],
            "unreviewed-head",
        ),
        case(
            "the person's own approval",
            vec![json!({
                "state": "APPROVED",
                "submittedAt": "2026-10-25T10:30:00Z",
                "author": actor("User", PERSON),
                "commit": {"oid": HEAD},
            })],
            "unreviewed-head",
        ),
    ])
}

#[test]
fn a_change_whose_classic_protection_is_unreadable_stays_incomplete() -> Result<()> {
    // Control: GitHub would not say whether the base has classic protection, so no rule the
    // source read is the whole rule, and no review state can be derived.
    ruleset_only_cases(vec![(
        "classic protection unreadable",
        json!({}),
        Some("BLOCKED"),
        vec![owner_rule(0)],
        vec![head_review("APPROVED", "example-reviewer", HEAD)],
        "incomplete-facts",
    )])
}

fn held_assignment_counts(limit: bool, status_limit: bool) -> Result<Vec<usize>> {
    let fake = fake();
    let mut feed_items = vec![rest_issue(7, &[PERSON])];
    let pulls = if status_limit { 20..21 } else { 20..30 };
    for number in pulls {
        feed_items.push(rest_pull(number));
        let item = if status_limit {
            owner_pull(number)
        } else {
            fact_pull(
                number,
                "OPEN",
                vec![to_person(false)],
                vec![asked(&actor("Bot", "example-implementer"))],
            )
        };
        let head = if status_limit {
            Some(changed(
                fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
                "/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0/name",
                json!("other"),
            )?)
        } else {
            None
        };
        knows(&fake, number, item, head);
    }
    feed(&fake, feed_items);
    knows(
        &fake,
        7,
        json!({
            "__typename": "Issue", "number": 7, "state": "OPEN", "title": "Task 7",
            "url": "https://github.com/example-org/tasks/issues/7",
            "assignees": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{"login": PERSON}]},
            "timelineItems": {"pageInfo": {"hasNextPage": false, "hasPreviousPage": false}, "nodes": [{
                "__typename": "AssignedEvent", "createdAt": REQUESTED,
                "actor": actor("Bot", "example-implementer"),
                "assignee": {"__typename": "User", "login": PERSON}
            }]}
        }),
        None,
    );
    let first_request = first_request()?;
    let first = run(&fake, &first_request, &ruled(0))?;
    assert!(watched_numbers(&first_request)?.contains(&7));
    feed_since(&fake, WINDOW_END, Vec::new());
    fake.changed(&tasks(), "2026-10-26T00:00:00Z");
    let status_url = format!(
        "{}/repos/example-org/tasks/commits/{HEAD}/status?per_page=100",
        api_base()
    );
    fake.page(
        &status_url,
        Page {
            combined_status: true,
            total: Some(0),
            ..Page::default()
        },
    );
    if limit && status_limit {
        let throttled = Page {
            kind: PageKind::Throttled(crate::api::github::Throttled {
                status: 403,
                retry_after: Some(std::time::Duration::ZERO),
                remaining: Some(4000),
                resource: None,
            }),
            ..Page::default()
        };
        fake.queued
            .borrow_mut()
            .insert(status_url.clone(), vec![throttled.clone(), throttled]);
    } else if limit {
        for ordinal in [2, 3] {
            fake.fact_throttle_ordinals.borrow_mut().insert(
                ordinal,
                crate::api::github::Throttled {
                    status: 403,
                    retry_after: Some(std::time::Duration::ZERO),
                    remaining: Some(4000),
                    resource: None,
                },
            );
        }
    }
    let second_request = next_request(&first_request, &first)?;
    let second = run(&fake, &second_request, &ruled(60))?;
    fake.queued.borrow_mut().remove(&status_url);
    let mut third_request = next_request(&second_request, &second)?;
    third_request.window_end = at("2026-10-27T00:30:00Z")?;
    let third = run(&fake, &third_request, &ruled(60))?;
    Ok([first, second, third]
        .iter()
        .map(|outcome| labelled(outcome, "assigned").len())
        .collect())
}

#[test]
fn a_held_stream_keeps_watched_assignments_after_a_later_fact_limit() -> Result<()> {
    assert_eq!(held_assignment_counts(false, false)?, vec![0, 1, 0]);
    assert_eq!(held_assignment_counts(true, false)?, vec![0, 0, 1]);
    Ok(())
}

#[test]
fn a_held_stream_keeps_watched_assignments_after_a_later_status_limit() -> Result<()> {
    assert_eq!(held_assignment_counts(false, true)?, vec![0, 1, 0]);
    assert_eq!(held_assignment_counts(true, true)?, vec![0, 0, 1]);
    Ok(())
}
