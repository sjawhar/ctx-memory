//! Review-request and assigned records, the watch list, and the review-request log.

use super::fixtures::*;
use crate::record::Record;

use super::super::events::{RequestLine, Unread, UnreadReason};
use super::super::{github_item, seed_watch, RequestTo, RequestVerdict, Wait, Why};

#[test]
fn each_why_is_named_as_json_names_it_and_reads_back() -> Result<()> {
    let waits = [
        Wait::Closed,
        Wait::Draft,
        Wait::Approved,
        Wait::OtherCodeOwner,
        Wait::HiddenCodeOwnerReviewer,
        Wait::NoHeadFacts,
        Wait::Checks,
        Wait::RequiredCheckPending,
        Wait::UnreviewedHead,
        Wait::ChangesRequested,
        Wait::BranchRules,
        Wait::CodeOwnerNotRequired,
        Wait::IncompleteFacts,
        Wait::RequiredStatuses,
        Wait::GraphqlBudget,
        Wait::RestBudget,
        Wait::RestRateLimit,
        Wait::RestThrottled,
    ];
    let whys = [
        Why::ByName,
        Why::Ready,
        Why::AgentRequest,
        Why::Team,
        Why::NoRequestEvent,
    ]
    .into_iter()
    .chain(waits.map(Why::Waiting));
    for why in whys {
        let named = serde_json::to_value(why)?;
        assert_eq!(named, json!(why.name()), "{why:?}");
        assert_eq!(serde_json::from_value::<Why>(named)?, why);
    }
    Ok(())
}

const PERSON: &str = "example-person";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
const REQUESTED: &str = "2026-10-25T10:00:00Z";
const UPDATED: &str = "2026-10-25T10:00:00Z";

fn ruled(budget: u32) -> GithubConfig {
    GithubConfig {
        person_login: Some(PERSON.to_owned()),
        agent_logins: vec!["*-agent".to_owned()],
        facts_query_budget: budget,
        ..config(vec![1], 600, 2000)
    }
}

fn tasks() -> Repo {
    repo("example-org", "tasks")
}

/// A pull request as the REST issues feed lists it.
fn rest_pull(number: u64) -> Value {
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
fn rest_issue(number: u64, assignees: &[&str]) -> Value {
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
fn feed(fake: &FakeGithub, items: Vec<Value>) {
    feed_since(fake, SINCE, items);
}

/// The feed lists `items` since `since`, each with no follow-up.
fn feed_since(fake: &FakeGithub, since: &str, items: Vec<Value>) {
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

fn fake() -> FakeGithub {
    FakeGithub {
        repos: BTreeMap::from([(1, vec![tasks()])]),
        ..FakeGithub::default()
    }
}

fn actor(kind: &str, login: &str) -> Value {
    json!({"__typename": kind, "login": login})
}

fn to_person(code_owner: bool) -> Value {
    json!({"asCodeOwner": code_owner, "requestedReviewer": {"__typename": "User", "login": PERSON}})
}

fn to_team(slug: &str) -> Value {
    json!({"asCodeOwner": true, "requestedReviewer": {"__typename": "Team", "slug": slug}})
}

fn asked(by: &Value) -> Value {
    json!({
        "__typename": "ReviewRequestedEvent",
        "createdAt": REQUESTED,
        "actor": by,
        "requestedReviewer": {"__typename": "User", "login": PERSON},
    })
}

/// A pull request's facts as the GraphQL API answers them.
fn fact_pull(number: u64, state: &str, requests: Vec<Value>, events: Vec<Value>) -> Value {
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
fn owner_pull(number: u64) -> Value {
    fact_pull(
        number,
        "OPEN",
        vec![to_person(true)],
        vec![asked(&actor("Bot", "example-implementer"))],
    )
}

/// A head approved by an agent on `approved_on`, whose one required check is `status`.
fn fact_head(approved_on: &str, status: &str, conclusion: Option<&str>) -> Value {
    json!({
        "headRefOid": HEAD,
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

fn knows(fake: &FakeGithub, number: u64, item: Value, head: Option<Value>) {
    let key = format!("example-org/tasks#{number}");
    fake.items.borrow_mut().insert(key.clone(), item);
    if let Some(head) = head {
        fake.heads.borrow_mut().insert(key, head);
    }
}

fn first_request() -> Result<FetchRequest> {
    request(BTreeMap::from([(stream_id(&tasks()), CURSOR.to_owned())]))
}

fn labelled<'a>(outcome: &'a SourceOutcome, label: &str) -> Vec<&'a Record> {
    outcome
        .records
        .iter()
        .filter(|record| record.label.as_deref() == Some(label))
        .collect()
}

fn watch_file(request: &FetchRequest) -> Result<Value> {
    let path = request.state_dir.join("watch.json");
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    Ok(serde_json::from_str(&text)?)
}

fn watched_numbers(request: &FetchRequest) -> Result<Vec<u64>> {
    Ok(watch_file(request)?
        .pointer("/items/github:example-org~1tasks")
        .and_then(Value::as_array)
        .map(|numbers| numbers.iter().filter_map(Value::as_u64).collect())
        .unwrap_or_default())
}

fn requested_seconds() -> Result<i64> {
    Ok(at(REQUESTED)?.timestamp())
}

/// The review-request lines the source logged, each as standard error carries it.
fn take_logged_lines(fake: &FakeGithub) -> Vec<String> {
    fake.logged
        .borrow()
        .iter()
        .filter(|event| matches!(event, Event::ReviewRequest(_)))
        .map(Event::line)
        .collect()
}

fn take_logged(fake: &FakeGithub) -> Result<Vec<Value>> {
    take_logged_lines(fake)
        .iter()
        .map(|line| serde_json::from_str(line).context("a logged line is JSON"))
        .collect()
}

/// The warnings the run gave for the repository's stream.
fn stream_warnings(outcome: &SourceOutcome) -> Vec<String> {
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
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "IN_PROGRESS", None)),
    );
    let first = first_request()?;
    let waiting = run(&fake, &first, &ruled(60))?;
    assert!(labelled(&waiting, "review-request").is_empty());
    assert_eq!(
        watch_file(&first)?,
        json!({"version": 1, "items": {"github:example-org/tasks": [58]}})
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
    let ready = run(&fake, &second_request, &ruled(60))?;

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
    Ok(())
}

#[test]
fn seed_watch_merges_items_and_the_next_run_reads_their_facts() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let first = first_request()?;
    let items = BTreeMap::from([
        ("github:example-org/tasks".to_owned(), BTreeSet::from([58])),
        ("github:example-org/other".to_owned(), BTreeSet::from([3])),
    ]);
    assert_eq!(seed_watch(&first.state_dir, &items)?, 2);
    assert_eq!(seed_watch(&first.state_dir, &items)?, 0);
    let outcome = run(&fake, &first, &ruled(60))?;

    assert_eq!(labelled(&outcome, "review-request").len(), 1);
    // A repository the app does not read leaves the list once every installation answered.
    assert_eq!(
        watch_file(&first)?,
        json!({"version": 1, "items": {"github:example-org/tasks": [58]}})
    );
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
fn each_pending_request_is_logged_with_its_verdict() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58), rest_pull(59), rest_pull(60)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    knows(
        &fake,
        59,
        fact_pull(59, "OPEN", vec![to_team("research")], Vec::new()),
        None,
    );
    knows(
        &fake,
        60,
        owner_pull(60),
        Some(fact_head(OLDER, "COMPLETED", Some("SUCCESS"))),
    );
    run(&fake, &first_request()?, &ruled(60))?;

    let lines = take_logged_lines(&fake);
    let line = |item: &str, to: &str, verdict: &str, why: &str| json!({"event": "review-request", "item": item, "to": to, "verdict": verdict, "why": why});
    assert_eq!(
        lines
            .iter()
            .map(|logged| serde_json::from_str(logged).context("a logged line is JSON"))
            .collect::<Result<Vec<Value>>>()?,
        vec![
            line("github:example-org/tasks#58", "person", "ready", "ready"),
            line(
                "github:example-org/tasks#59",
                "team",
                "not-eligible",
                "team"
            ),
            line(
                "github:example-org/tasks#60",
                "person",
                "waiting",
                "unreviewed-head"
            ),
        ]
    );
    // scripts/eligibility-check keeps the lines that start so, and `ctx eligible --check`
    // reads each back as the line the source logged.
    assert!(
        lines
            .iter()
            .all(|logged| logged.starts_with(r#"{"event":"review-request""#)),
        "{lines:?}"
    );
    let read: Vec<RequestLine> = lines
        .iter()
        .map(|logged| serde_json::from_str(logged).context("a logged line is a request line"))
        .collect::<Result<_>>()?;
    assert_eq!(
        read.iter()
            .map(|line| (line.item.as_str(), line.to, line.verdict, line.why.name()))
            .collect::<Vec<_>>(),
        vec![
            (
                "github:example-org/tasks#58",
                RequestTo::Person,
                RequestVerdict::Ready,
                "ready"
            ),
            (
                "github:example-org/tasks#59",
                RequestTo::Team,
                RequestVerdict::NotEligible,
                "team"
            ),
            (
                "github:example-org/tasks#60",
                RequestTo::Person,
                RequestVerdict::Waiting,
                "unreviewed-head"
            ),
        ]
    );
    Ok(())
}

#[test]
fn github_item_names_the_repository_and_number_of_an_item_pointer() {
    assert_eq!(
        github_item("github:example-org/tasks#58/comment/1"),
        Some(("github:example-org/tasks".to_owned(), 58))
    );
    assert_eq!(
        github_item("github:example-org/tasks#58"),
        Some(("github:example-org/tasks".to_owned(), 58))
    );
    assert_eq!(github_item("github:example-org/tasks@d56570d"), None);
    assert_eq!(github_item("slack:C0EXAMPLE01/1"), None);
}

#[test]
fn a_later_watched_request_is_reached_while_earlier_requests_stay_open() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    let first = first_request()?;
    seed_watch(
        &first.state_dir,
        &BTreeMap::from([("github:example-org/tasks".to_owned(), (1..=31).collect())]),
    )?;
    for number in 1..=31 {
        knows(
            &fake,
            number,
            fact_pull(
                number,
                "OPEN",
                vec![to_person(true)],
                vec![asked(&actor("Bot", "example-implementer"))],
            ),
            Some(fact_head(
                HEAD,
                if number == 31 {
                    "COMPLETED"
                } else {
                    "IN_PROGRESS"
                },
                Some("SUCCESS"),
            )),
        );
    }
    let mut seen = BTreeSet::new();
    let mut request = first.clone();
    for _ in 0..4 {
        let outcome = run(&fake, &request, &ruled(2))?;
        seen.extend(
            labelled(&outcome, "review-request")
                .into_iter()
                .map(|record| record.pointer.clone()),
        );
        request = next_request(&request, &outcome)?;
        request.window_end += chrono::Duration::minutes(15);
        fake.changed(&tasks(), "2026-10-25T00:00:00Z");
    }
    assert!(
        seen.iter()
            .any(|pointer| pointer.starts_with("github:example-org/tasks#31/review-request/")),
        "{seen:?}"
    );
    assert_eq!(watched_numbers(&first)?.len(), 31);
    Ok(())
}

#[test]
fn an_item_listed_while_the_watch_file_is_unreadable_is_read_once_it_is_readable() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(61)]);
    feed_since(&fake, WINDOW_END, Vec::new());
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
    std::fs::create_dir_all(&first.state_dir)?;
    let path = first.state_dir.join("watch.json");
    std::fs::write(&path, b"{unreadable")?;
    let unread = run(&fake, &first, &ruled(60))?;
    assert!(labelled(&unread, "review-request").is_empty());
    assert!(
        unread.warnings.iter().any(|warning| warning
            .message
            .contains("GitHub facts unread: item count unknown; reason=unread-watch-list")),
        "{:?}",
        unread.warnings
    );
    assert_eq!(
        cursor_of(&unread, &stream_id(&tasks()))?.as_deref(),
        Some(CURSOR),
        "the stream holds its cursor"
    );

    std::fs::remove_file(&path)?;
    let readable = run(&fake, &next_request(&first, &unread)?, &ruled(60))?;
    let requests = labelled(&readable, "review-request");
    assert_eq!(requests.len(), 1, "{:?}", readable.warnings);
    assert!(
        requests
            .iter()
            .all(|record| record.pointer.starts_with("github:example-org/tasks#61/")),
        "{requests:?}"
    );
    Ok(())
}

#[test]
fn an_unreadable_watch_file_is_preserved_and_disables_fact_reads() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        fact_pull(
            58,
            "OPEN",
            vec![to_person(true)],
            vec![asked(&actor("Bot", "example-implementer"))],
        ),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    let first = first_request()?;
    std::fs::create_dir_all(&first.state_dir)?;
    let path = first.state_dir.join("watch.json");
    let bytes = b"{unreadable";
    std::fs::write(&path, bytes)?;
    let outcome = run(&fake, &first, &ruled(60))?;
    assert_eq!(std::fs::read(&path)?, bytes);
    assert_eq!(fake.fact_queries(), 0);
    assert!(
        fake.get_log
            .borrow()
            .iter()
            .all(|url| !url.contains("/commits")),
        "{:?}",
        fake.get_log.borrow()
    );
    assert!(labelled(&outcome, "review-request").is_empty());
    assert!(
        outcome.warnings.iter().any(|warning| {
            warning
                .message
                .contains("GitHub facts unread: item count unknown; reason=unread-watch-list")
                && warning.message.contains("could not be read")
        }),
        "{:?}",
        outcome.warnings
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
fn changed(mut value: Value, path: &str, replacement: Value) -> Result<Value> {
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
fn unread_item_rules_and_head_facts_are_counted_without_counting_ready_items() -> Result<()> {
    let head = || fact_head(HEAD, "COMPLETED", Some("SUCCESS"));
    let cases = [
        (
            changed(
                owner_pull(58),
                "/reviewRequests/pageInfo/hasNextPage",
                json!(true),
            )?,
            Some(head()),
            "incomplete-facts",
        ),
        (
            changed(owner_pull(58), "/reviewDecision", Value::Null)?,
            Some(head()),
            "incomplete-facts",
        ),
        (
            changed(owner_pull(58), "/timelineItems/nodes", json!([]))?,
            Some(head()),
            "no-request-event",
        ),
        (
            changed(owner_pull(58), "/baseRef", Value::Null)?,
            Some(head()),
            "unread-branch-rules",
        ),
        (
            owner_pull(58),
            Some(changed(
                head(),
                "/latestOpinionatedReviews/pageInfo/hasNextPage",
                json!(true),
            )?),
            "incomplete-facts",
        ),
        (
            owner_pull(58),
            Some(changed(
                head(),
                "/commits/nodes/0/commit/statusCheckRollup",
                Value::Null,
            )?),
            "incomplete-facts",
        ),
        (
            owner_pull(58),
            Some(changed(
                head(),
                "/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0/name",
                json!("unrelated"),
            )?),
            "unread-required-statuses",
        ),
        (
            owner_pull(58),
            Some(changed(head(), "/headRefOid", json!(OLDER))?),
            "no-head-facts",
        ),
        (owner_pull(58), None, "unanswered-query"),
    ];
    let mut missing = Vec::new();
    for (item, head, reason) in cases {
        let fake = fake();
        feed(&fake, vec![rest_pull(58), rest_pull(59)]);
        knows(&fake, 58, item, head);
        knows(
            &fake,
            59,
            owner_pull(59),
            Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
        );
        let outcome = run(&fake, &first_request()?, &ruled(60))?;
        assert_eq!(labelled(&outcome, "review-request").len(), 1, "{reason}");
        let counted: Vec<String> = stream_warnings(&outcome)
            .into_iter()
            .filter(|warning| warning.contains("GitHub facts unread:"))
            .collect();
        if counted.len() != 1
            || !counted
                .iter()
                .any(|warning| warning.contains(&format!("1 item(s); reason={reason}")))
        {
            missing.push((reason, counted));
        }
    }
    assert!(missing.is_empty(), "{missing:?}");
    Ok(())
}

#[test]
fn fully_read_waiting_requests_are_not_counted_as_unread_facts() -> Result<()> {
    for (commit, status, conclusion) in [
        (HEAD, "QUEUED", None),
        (HEAD, "COMPLETED", Some("FAILURE")),
        (OLDER, "COMPLETED", Some("SUCCESS")),
    ] {
        let fake = fake();
        feed(&fake, vec![rest_pull(58)]);
        knows(
            &fake,
            58,
            owner_pull(58),
            Some(fact_head(commit, status, conclusion)),
        );
        let outcome = run(&fake, &first_request()?, &ruled(60))?;
        assert!(labelled(&outcome, "review-request").is_empty());
        assert!(stream_warnings(&outcome)
            .iter()
            .all(|warning| !warning.contains("GitHub facts unread:")));
    }
    Ok(())
}

/// Run one reads the watched items 20 to 31 with a budget of one fact query, which reaches the
/// first ten, and leaves the run after it to go on from #30 when `resume` is set, or watches
/// nothing otherwise; run two's feed lists pull request #5, which a person asked the person to
/// review by name. Returns run two.
fn fresh_request_after_run_one(resume: bool) -> Result<SourceOutcome> {
    let fake = fake();
    feed(&fake, Vec::new());
    let first = first_request()?;
    if resume {
        seed_watch(
            &first.state_dir,
            &BTreeMap::from([(stream_id(&tasks()), (20..=31).collect())]),
        )?;
    }
    let earlier = run(&fake, &first, &ruled(1))?;
    let expected = if resume {
        json!({
            "version": 1,
            "items": {"github:example-org/tasks": [30, 31]},
            "resume": ["github:example-org/tasks", 30],
        })
    } else {
        json!({"version": 1, "items": {}})
    };
    assert_eq!(watch_file(&first)?, expected);

    let mut fresh = rest_pull(5);
    *fresh.get_mut("updated_at").context("updated_at")? = json!("2026-10-27T00:05:00Z");
    feed_since(&fake, WINDOW_END, vec![fresh]);
    knows(
        &fake,
        5,
        fact_pull(
            5,
            "OPEN",
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
        None,
    );
    run(&fake, &next_request(&first, &earlier)?, &ruled(1))
}

#[test]
fn a_fresh_request_below_the_resume_point_is_read() -> Result<()> {
    let outcome = fresh_request_after_run_one(true)?;
    let requests = labelled(&outcome, "review-request");
    assert_eq!(requests.len(), 1, "{:?}", outcome.warnings);
    assert!(
        requests
            .iter()
            .all(|record| record.pointer.starts_with("github:example-org/tasks#5/")),
        "{requests:?}"
    );
    Ok(())
}

#[test]
fn a_fresh_request_is_read_without_a_resume_point() -> Result<()> {
    let outcome = fresh_request_after_run_one(false)?;
    assert_eq!(
        labelled(&outcome, "review-request").len(),
        1,
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// The facts-unread lines the source logged.
fn unread_lines(fake: &FakeGithub) -> Vec<Unread> {
    fake.logged
        .borrow()
        .iter()
        .filter_map(|event| match event {
            Event::FactsUnread(unread) => Some(unread.clone()),
            Event::ReviewRequest(_) => None,
        })
        .collect()
}

#[test]
fn each_unread_reason_is_named_as_json_names_it_and_only_the_fact_budget_is_retried() -> Result<()>
{
    for reason in [
        UnreadReason::GraphqlBudget,
        UnreadReason::IncompleteFacts,
        UnreadReason::MissingRepositoryId,
        UnreadReason::NoHeadFacts,
        UnreadReason::NoRequestEvent,
        UnreadReason::RestBudget,
        UnreadReason::RestRateLimit,
        UnreadReason::RestThrottled,
        UnreadReason::UnansweredQuery,
        UnreadReason::UnreadBranchRules,
        UnreadReason::UnreadRepositoryListing,
        UnreadReason::UnreadRequiredStatuses,
        UnreadReason::UnreadWatchList,
    ] {
        assert_eq!(serde_json::to_value(reason)?, json!(reason.name()));
        assert_eq!(
            reason.retryable(),
            reason == UnreadReason::GraphqlBudget,
            "{reason:?}"
        );
    }
    Ok(())
}

#[test]
fn a_facts_unread_line_names_its_stream_reason_count_and_retry() {
    // scripts/eligibility-check reads these lines by this exact shape.
    let counted = Unread::new(
        Some("github:example-org/tasks"),
        UnreadReason::GraphqlBudget,
        Some(2),
    );
    assert_eq!(
        Event::FactsUnread(counted).line(),
        r#"{"event":"facts-unread","stream":"github:example-org/tasks","reason":"graphql-budget","count":2,"retryable":true}"#
    );
    let uncounted = Unread::new(None, UnreadReason::UnreadWatchList, None);
    assert_eq!(
        Event::FactsUnread(uncounted).line(),
        r#"{"event":"facts-unread","stream":null,"reason":"unread-watch-list","count":null,"retryable":false}"#
    );
}

#[test]
fn each_unread_facts_warning_is_logged_beside_it() -> Result<()> {
    let stream = stream_id(&tasks());
    // A spent fact budget: twelve items, ten a query, one query.
    let budget = fake();
    feed(
        &budget,
        (1..=12).map(|number| rest_issue(number, &[])).collect(),
    );
    run(&budget, &first_request()?, &ruled(1))?;
    assert_eq!(
        unread_lines(&budget),
        vec![Unread::new(
            Some(&stream),
            UnreadReason::GraphqlBudget,
            Some(2)
        )]
    );

    // A feed the REST budget stopped, which leaves the facts of the items not listed unread.
    let stop = fake();
    feed(&stop, vec![rest_issue(7, &[]), rest_issue(8, &[])]);
    let mut stopped = ruled(60);
    stopped.request_budget = 2;
    let outcome = run(&stop, &first_request()?, &stopped)?;
    assert!(
        stream_warnings(&outcome)
            .iter()
            .any(|warning| warning.contains("the run's request budget ran out")),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        unread_lines(&stop),
        vec![Unread::new(Some(&stream), UnreadReason::RestBudget, None)]
    );
    // Control: the same stop with the rule off reads no facts and logs nothing.
    let unruled = fake();
    feed(&unruled, vec![rest_issue(7, &[]), rest_issue(8, &[])]);
    run(&unruled, &first_request()?, &config(vec![1], 2, 2000))?;
    assert_eq!(unread_lines(&unruled), Vec::new());

    // A watch list that cannot be read.
    let unreadable = fake();
    feed(&unreadable, Vec::new());
    let first = first_request()?;
    std::fs::create_dir_all(&first.state_dir)?;
    std::fs::write(first.state_dir.join("watch.json"), b"{unreadable")?;
    run(&unreadable, &first, &ruled(60))?;
    assert_eq!(
        unread_lines(&unreadable),
        vec![Unread::new(None, UnreadReason::UnreadWatchList, None)]
    );

    // A repository listing GitHub refused.
    let refused = FakeGithub {
        throttled: BTreeSet::from([1]),
        ..fake()
    };
    run(&refused, &first_request()?, &ruled(60))?;
    assert_eq!(
        unread_lines(&refused),
        vec![Unread::new(
            None,
            UnreadReason::UnreadRepositoryListing,
            None
        )]
    );
    Ok(())
}
