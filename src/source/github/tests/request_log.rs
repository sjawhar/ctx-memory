//! The lines the source logs beside its warnings: each pending review request with its
//! verdict, and each set of facts a run left unread.

use super::fixtures::*;
use super::requests::*;

use super::super::collect::Stop;
use super::super::events::{Gates, RequestLine, Unread, UnreadReason};
use super::super::{RequestTo, RequestVerdict, Wait, Why};

#[test]
fn each_stop_waits_and_leaves_facts_unread_under_the_same_name() {
    for (stop, wait, reason) in [
        (Stop::Budget, Wait::RestBudget, UnreadReason::RestBudget),
        (
            Stop::RepositoryBudget,
            Wait::RestBudget,
            UnreadReason::RestBudget,
        ),
        (
            Stop::Truncated { repository: false },
            Wait::RestBudget,
            UnreadReason::RestBudget,
        ),
        (
            Stop::Truncated { repository: true },
            Wait::RestBudget,
            UnreadReason::RestBudget,
        ),
        (
            Stop::RateLimit,
            Wait::RestRateLimit,
            UnreadReason::RestRateLimit,
        ),
        (
            Stop::Throttled,
            Wait::RestThrottled,
            UnreadReason::RestThrottled,
        ),
    ] {
        // The request a stop leaves waiting, and the facts-unread line it writes, name the
        // same reason.
        assert_eq!(Wait::from(stop), wait);
        assert_eq!(wait.unread(), Some(reason));
        assert_eq!(wait.name(), reason.name());
    }
}

#[test]
fn each_why_is_named_as_json_names_it_and_reads_back() -> Result<()> {
    let waits = [
        Wait::Closed,
        Wait::Draft,
        Wait::Approved,
        Wait::OtherCodeOwner,
        Wait::HiddenCodeOwnerReviewer,
        Wait::NoHeadFacts,
        Wait::UnreadGate,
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
        Wait::MergeConflict,
        Wait::BehindBase,
    ];
    let whys = [
        Why::ByName,
        Why::Ready,
        Why::AgentRequest,
        Why::Team,
        Why::NoRequestEvent,
        Why::UnreadGate(Gates(vec!["code_scanning".to_owned()])),
        Why::UnreadGate(Gates(vec![
            "code_scanning".to_owned(),
            "workflows".to_owned(),
        ])),
    ]
    .into_iter()
    .chain(waits.map(Why::Waiting));
    for why in whys {
        let named = serde_json::to_value(&why)?;
        assert_eq!(named, json!(why.name()), "{why:?}");
        assert_eq!(serde_json::from_value::<Why>(named)?, why);
    }
    assert_eq!(
        Why::UnreadGate(Gates(vec![
            "code_scanning".to_owned(),
            "workflows".to_owned()
        ]))
        .name(),
        "unread-gate:code_scanning,workflows"
    );
    // A gate line with no rule type names none: it reads as no reason the source writes.
    assert!(serde_json::from_value::<Why>(json!("unread-gate:")).is_err());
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
            .map(|line| (
                line.item.as_str(),
                line.to,
                line.verdict,
                line.why.to_string()
            ))
            .collect::<Vec<_>>(),
        vec![
            (
                "github:example-org/tasks#58",
                RequestTo::Person,
                RequestVerdict::Ready,
                "ready".to_owned()
            ),
            (
                "github:example-org/tasks#59",
                RequestTo::Team,
                RequestVerdict::NotEligible,
                "team".to_owned()
            ),
            (
                "github:example-org/tasks#60",
                RequestTo::Person,
                RequestVerdict::Waiting,
                "unreviewed-head".to_owned()
            ),
        ]
    );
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

/// The facts-unread lines the source logged.
fn unread_lines(fake: &FakeGithub) -> Vec<Unread> {
    fake.logged
        .borrow()
        .iter()
        .filter_map(|event| match event {
            Event::FactsUnread(unread) => Some(unread.clone()),
            Event::ReviewRequest(_)
            | Event::RepositoryRetired { .. }
            | Event::RepositoryCommentFallback { .. }
            | Event::RepositoryCommentSecondHeld { .. }
            | Event::CommentScanLimit { .. }
            | Event::RequestCounts { .. }
            | Event::RestFeed { .. }
            | Event::CursorHeld { .. } => None,
        })
        .collect()
}

#[test]
fn each_unread_reason_is_named_as_json_names_it_and_only_a_spent_budget_is_retried() -> Result<()> {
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
        UnreadReason::UnreadGate,
        UnreadReason::UnreadRepositoryListing,
        UnreadReason::UnreadRequiredStatuses,
        UnreadReason::UnreadWatchList,
        UnreadReason::UnreadableRepository,
    ] {
        assert_eq!(serde_json::to_value(reason)?, json!(reason.name()));
        assert_eq!(
            reason.retryable(),
            matches!(
                reason,
                UnreadReason::GraphqlBudget | UnreadReason::RestBudget
            ),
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

fn request_counts(fake: &FakeGithub) -> Result<Vec<Value>> {
    let events = fake
        .logged
        .borrow()
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.line()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(events
        .into_iter()
        .filter(|event| event["event"] == "request-counts")
        .collect())
}

#[test]
fn request_counts_include_retries_and_exclude_unsent_pages() -> Result<()> {
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![tasks(), repo("example-org", "z-second")])]),
        ..fake()
    };
    feed(&fake, vec![rest_pull(58)]);
    knows(&fake, 58, owner_pull(58), None);
    fake.unauthorized
        .borrow_mut()
        .insert(issues_url(&api_base(), &tasks(), SINCE), 1);
    fake.fact_unauthorized.replace(1);
    let mut config = ruled(60);
    config.request_budget = 5;
    let outcome = run(&fake, &first_request()?, &config)?;
    assert!(stopped_of(&outcome, "github:example-org/tasks")?);
    assert!(stopped_of(&outcome, "github:example-org/z-second")?);

    assert_eq!(
        request_counts(&fake)?,
        vec![
            json!({
                "event": "request-counts", "stream": "github:example-org/tasks",
                "rest": {"issue-feed": 2, "issue-comments": 1, "reviews": 1, "review-comments": 1},
                "graphql-items": 2, "stopped": "facts-unread"
            }),
            json!({
                "event": "request-counts", "stream": "github:example-org/z-second",
                "rest": {}, "graphql-items": 0, "stopped": "run-budget"
            }),
        ]
    );
    assert_eq!(fake.get_log.borrow().len(), 5);
    Ok(())
}

#[test]
fn counts_follow_prefixed_and_numeric_repository_urls() -> Result<()> {
    let mut rest = super::super::RestCounts::default();
    for url in [
        "https://example.invalid/api/v3/repos/example-org/tasks/issues?per_page=100",
        "https://example.invalid/api/v3/repositories/41/issues?after=abc",
        "https://example.invalid/api/v3/repositories/41/issues/7/comments?page=2",
        "https://example.invalid/api/v3/repositories/41/other",
    ] {
        rest.charge(url);
    }
    assert_eq!(
        serde_json::to_value(rest)?,
        json!({"issue-feed":2,"issue-comments":1,"other":1})
    );
    Ok(())
}

#[test]
fn a_failed_stream_still_logs_the_requests_it_spent() -> Result<()> {
    let fake = fake();
    let url = issues_url(&api_base(), &tasks(), SINCE);
    fake.failures
        .borrow_mut()
        .insert(url, "503 Service Unavailable".to_owned());
    let outcome = run(&fake, &first_request()?, &ruled(60))?;
    assert_eq!(
        outcome
            .streams
            .get("github:example-org/tasks")
            .context("repository result")?
            .status,
        StreamStatus::Error
    );
    assert_eq!(
        request_counts(&fake)?,
        vec![json!({
            "event": "request-counts", "stream": "github:example-org/tasks",
            "rest": {"issue-feed": 1}, "graphql-items": 0, "stopped": "repository-error"
        })]
    );
    Ok(())
}

#[test]
fn a_read_that_expires_before_sending_is_not_counted() -> Result<()> {
    let url = issues_url(&api_base(), &tasks(), SINCE);
    let fake = FakeGithub {
        expired_before_send: [url].into_iter().collect(),
        ..fake()
    };
    let mut config = ruled(60);
    config.request_budget = 1;
    let outcome = run(&fake, &first_request()?, &config)?;
    let stream = outcome
        .streams
        .get("github:example-org/tasks")
        .context("repository result")?;
    assert_eq!(stream.status, StreamStatus::Error);
    assert!(stream
        .error
        .as_deref()
        .is_some_and(|error| error.contains("deadline expired")));
    assert!(fake.get_log.borrow().is_empty());
    assert_eq!(
        request_counts(&fake)?,
        vec![json!({
            "event": "request-counts", "stream": "github:example-org/tasks",
            "rest": {}, "graphql-items": 0, "stopped": "repository-error"
        })]
    );
    Ok(())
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
