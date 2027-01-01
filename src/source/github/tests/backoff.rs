//! The retry wait never holds a run for a spent primary limit or a long pause.
use super::super::collect::{held_after_limit, secondary_wait, Collected, Hold, Reader, Stop};
use super::super::events::{Event, Unread, UnreadReason};
use super::super::facts::{follow_items, FactsBudget, FactsRun};
use super::super::watch::Watch;
use super::fixtures::*;
use crate::api::github::Throttled;
use std::time::Duration;

#[test]
fn secondary_wait_distinguishes_primary_and_long_limits() {
    for (retry, remaining, expected) in [
        (Some(30), Some(4000), Some(30)),
        (None, Some(4000), Some(60)),
        (None, Some(0), None),
        (Some(120), Some(4000), None),
    ] {
        assert_eq!(
            secondary_wait(retry.map(Duration::from_secs), remaining),
            expected.map(Duration::from_secs)
        );
    }
}

#[test]
fn a_fact_retry_spends_the_remaining_fact_budget() -> Result<()> {
    for (budget, expected_calls) in [(1, 1), (2, 2)] {
        let subject = repo("example-org", "tasks");
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        fake.page(
            &issues_url(&api_base(), &subject, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(
            &issue_comments_url(&api_base(), &subject, 1),
            page(Vec::new()),
        );
        fake.fact_throttles.borrow_mut().push(Throttled {
            status: 403,
            retry_after: Some(Duration::from_secs(3)),
            remaining: Some(4000),
            resource: None,
        });
        let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let mut configured = config(vec![1], 600, 2000);
        configured.person_login = Some("example-person".into());
        configured.facts_query_budget = budget;
        run(&fake, &request, &configured)?;
        // A second unit pays for the retry, sent after the refusal's wait; with none left the
        // refusal is not retried, and the governor waits for nothing.
        let waits: &[Duration] = if budget == 1 {
            &[]
        } else {
            &[Duration::from_secs(3)]
        };
        assert_eq!(
            *fake.slept.borrow(),
            waits,
            "budget {budget}: the governor's waits"
        );
        assert_eq!(fake.fact_queries(), expected_calls, "budget {budget}");
        if budget == 1 {
            let watch: Value =
                serde_json::from_slice(&std::fs::read(request.state_dir.join("watch.json"))?)?;
            assert!(watch
                .pointer("/items/github:example-org~1tasks")
                .and_then(Value::as_array)
                .is_some_and(|items| items.contains(&json!(1))));
            let unread = unread_events(&fake);
            assert!(
                unread.contains(&Unread::new(
                    Some("github:example-org/tasks"),
                    UnreadReason::GraphqlBudget,
                    Some(1)
                )),
                "{unread:?}"
            );
            assert_eq!(
                watch.get("resume"),
                Some(&json!(["github:example-org/tasks", 1]))
            );
        }
    }
    Ok(())
}

#[test]
fn a_primary_limit_on_the_last_rest_request_is_not_retryable() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    fake.page(
        &issues_url(&api_base(), &subject, SINCE),
        Page {
            kind: PageKind::Throttled(Throttled {
                status: 403,
                retry_after: None,
                remaining: Some(0),
                resource: None,
            }),
            ..Page::default()
        },
    );
    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let mut configured = config(vec![1], 1, 0);
    configured.person_login = Some("example-person".into());
    run(&fake, &request, &configured)?;
    let events = unread_events(&fake);
    let line = events
        .iter()
        .find(|event| event.reason == UnreadReason::RestThrottled)
        .context(format!("missing rest-throttled event: {events:?}"))?;
    assert!(!line.retryable, "{line:?}");
    assert!(Event::FactsUnread(line.clone())
        .line()
        .contains(r#""reason":"rest-throttled","count":null,"retryable":false"#));
    assert_eq!(
        *fake.slept.borrow(),
        NO_WAIT,
        "a spent primary limit was waited for"
    );
    Ok(())
}

#[test]
fn a_secondary_limit_is_waited_out_only_within_the_runs_longest_wait() -> Result<()> {
    // A retry-after over the 60 s a run waits stops the reads at once; one within it is waited
    // out once, and its request sent again.
    for (retry_after, waits) in [(3600, Vec::new()), (30, vec![Duration::from_secs(30)])] {
        let fake = FakeGithub::default();
        fake.page(
            "first",
            Page {
                kind: PageKind::Throttled(Throttled {
                    status: 403,
                    retry_after: Some(Duration::from_secs(retry_after)),
                    remaining: Some(4000),
                    resource: None,
                }),
                ..Page::default()
            },
        );
        let mut governor = fake.governor(10, 0);
        let mut reader = Reader::new(&fake, 1, &mut governor);
        assert!(matches!(
            reader.page("first", 0, false)?,
            Err(Stop::Throttled)
        ));
        assert_eq!(*fake.slept.borrow(), waits, "retry-after {retry_after} s");
        assert_eq!(fake.get_log.borrow().len(), 1 + waits.len());
    }
    Ok(())
}

#[test]
fn a_secondary_limit_with_no_rest_budget_stops_a_later_fact_limit() -> Result<()> {
    for retry_after in [Some(Duration::from_secs(3)), None] {
        let fake = FakeGithub::default();
        fake.page(
            "first",
            Page {
                kind: PageKind::Throttled(Throttled {
                    status: 403,
                    retry_after: Some(Duration::from_secs(3)),
                    remaining: Some(4000),
                    resource: None,
                }),
                ..Page::default()
            },
        );
        fake.fact_throttles.borrow_mut().push(Throttled {
            status: 403,
            retry_after,
            remaining: Some(4000),
            resource: None,
        });
        let mut governor = fake.governor(1, 0);
        let mut reader = Reader::new(&fake, 1, &mut governor);
        assert!(matches!(reader.page("first", 0, false)?, Err(Stop::Budget)));
        let result =
            reader.graphql_fact(&json!({"variables":{"o":"example"}}), &mut FactsBudget(1));
        assert_eq!(*fake.slept.borrow(), NO_WAIT, "later fact limit waited");
        assert!(result.is_err());
        assert_eq!(reader.stop_reason(), Some(UnreadReason::RestThrottled));
        assert_eq!(fake.fact_queries(), 1);
    }
    Ok(())
}

#[test]
fn a_secondary_limit_on_the_last_repository_request_pauses_before_the_next_repository() -> Result<()>
{
    let fake = FakeGithub::default();
    fake.page(
        "limited",
        Page {
            kind: PageKind::Throttled(Throttled {
                status: 403,
                retry_after: Some(Duration::from_secs(30)),
                remaining: Some(4000),
                resource: None,
            }),
            ..Page::default()
        },
    );
    fake.page("next", page(Vec::new()));
    let mut governor = fake.governor(10, 2000);
    let mut reader = Reader::for_repository(&fake, 1, &mut governor, 1);
    assert!(matches!(
        reader.page("limited", 0, false)?,
        Err(Stop::RepositoryBudget)
    ));
    assert_eq!(*fake.slept.borrow(), [Duration::from_secs(30)]);
    let mut next = Reader::for_repository(&fake, 1, &mut governor, 1);
    assert!(next.page("next", 0, false)?.is_ok());
    assert_eq!(*fake.get_log.borrow(), ["limited", "next"]);
    Ok(())
}

#[test]
fn a_floor_blocked_refusal_still_stops_the_next_limit() -> Result<()> {
    let fake = FakeGithub::default();
    fake.page(
        "first",
        Page {
            kind: PageKind::Throttled(Throttled {
                status: 403,
                retry_after: Some(Duration::from_secs(3)),
                remaining: Some(1999),
                resource: None,
            }),
            ..Page::default()
        },
    );
    fake.fact_throttles.borrow_mut().push(Throttled {
        status: 403,
        retry_after: None,
        remaining: Some(4000),
        resource: None,
    });
    let mut governor = fake.governor(10, 2000);
    let mut reader = Reader::new(&fake, 1, &mut governor);
    assert!(matches!(
        reader.page("first", 0, false)?,
        Err(Stop::RateLimit)
    ));
    assert_eq!(*fake.slept.borrow(), NO_WAIT, "floor-blocked refusal slept");
    assert!(reader
        .graphql_fact(&json!({"variables":{"o":"example"}}), &mut FactsBudget(2))
        .is_err());
    assert_eq!(*fake.slept.borrow(), NO_WAIT, "the next limit slept");
    assert_eq!(reader.stop_reason(), Some(UnreadReason::RestThrottled));
    assert_eq!(fake.fact_queries(), 1);
    Ok(())
}

#[test]
fn a_secondary_limit_with_no_fact_budget_stops_a_later_fact_limit() {
    for retry_after in [Some(Duration::from_secs(3)), None] {
        let fake = FakeGithub::default();
        fake.fact_throttles.borrow_mut().extend([
            Throttled {
                status: 403,
                retry_after: Some(Duration::from_secs(3)),
                remaining: Some(4000),
                resource: None,
            },
            Throttled {
                status: 403,
                retry_after,
                remaining: Some(4000),
                resource: None,
            },
        ]);
        let mut governor = fake.governor(10, 0);
        let mut reader = Reader::new(&fake, 1, &mut governor);
        let query = json!({"variables":{"o":"example"}});
        assert!(reader.graphql_fact(&query, &mut FactsBudget(1)).is_err());
        let result = reader.graphql_fact(&query, &mut FactsBudget(1));
        assert_eq!(*fake.slept.borrow(), NO_WAIT, "later fact limit waited");
        assert!(result.is_err());
        assert_eq!(reader.stop_reason(), Some(UnreadReason::RestThrottled));
        assert_eq!(fake.fact_queries(), 2);
    }
}

#[test]
fn a_primary_limit_on_the_last_fact_query_stays_a_throttle() {
    let fake = FakeGithub::default();
    fake.fact_throttles.borrow_mut().push(Throttled {
        status: 403,
        retry_after: None,
        remaining: Some(0),
        resource: None,
    });
    let mut governor = fake.governor(10, 0);
    let mut reader = Reader::new(&fake, 1, &mut governor);
    let error = reader.graphql_fact(&json!({"variables":{"o":"example"}}), &mut FactsBudget(1));
    assert!(
        error.is_err_and(|error| error.downcast_ref::<Throttled>().is_some()
            && !error.to_string().contains("budget")),
        "primary refusal was hidden by the budget"
    );
    assert_eq!(
        *fake.slept.borrow(),
        NO_WAIT,
        "a spent primary limit was waited for"
    );
}

struct FactObservation {
    unread: Vec<Unread>,
    budget: u32,
    resume: Option<(String, u64)>,
    watched: Vec<u64>,
    queries: usize,
}

fn facts_after_stop(stopped: bool, budget: u32) -> Result<FactObservation> {
    let fake = FakeGithub::default();
    let subject = repo("example-org", "tasks");
    let stream = stream_id(&subject);
    let request = request(BTreeMap::new())?;
    let config = config(vec![1], 600, 0);
    let mut configured = config;
    configured.person_login = Some("example-person".into());
    let rule = configured.rule()?.context("missing rule")?;
    let mut facts = FactsRun {
        rule: &rule,
        budget: FactsBudget(budget),
        watch: Watch::load(&request.state_dir)?,
        points: BTreeMap::new(),
        reached: Vec::new(),
        start: None,
        rules: BTreeMap::new(),
        marks: super::super::marks::RunMarks::default(),
    };
    let mut governor = fake.governor(600, 0);
    let mut reader = Reader::new(&fake, 1, &mut governor);
    if stopped {
        fake.fact_throttles
            .borrow_mut()
            .extend([limited_facts(), limited_facts()]);
        assert!(reader
            .graphql_fact(&json!({"variables":{"o":"example"}}), &mut FactsBudget(2))
            .is_err());
        assert!(reader.globally_stopped());
    }
    let numbers: Vec<_> = (1..=20).collect();
    let followed = follow_items(
        &subject,
        "github",
        super::super::facts::ItemReads {
            active: &numbers,
            parents: &[],
            event_only: false,
            watch_tail: false,
        },
        &mut facts,
        at(WINDOW_END)?,
        &mut reader,
    );
    let watched = facts.watch.items(&stream).collect();
    Ok(FactObservation {
        unread: followed.unread,
        budget: facts.budget.0,
        resume: facts.next_start(),
        watched,
        queries: fake.fact_queries(),
    })
}

#[test]
fn stopped_fact_chunks_are_throttled_without_consuming_budget_or_moving_resume() -> Result<()> {
    let FactObservation {
        unread,
        budget,
        resume,
        watched,
        queries,
    } = facts_after_stop(true, 1)?;
    assert_eq!(
        unread,
        vec![Unread::new(
            Some("github:example-org/tasks"),
            UnreadReason::RestThrottled,
            Some(20)
        )]
    );
    assert_eq!(
        Event::FactsUnread(unread.first().context("missing unread line")?.clone()).line(),
        r#"{"event":"facts-unread","stream":"github:example-org/tasks","reason":"rest-throttled","count":20,"retryable":false}"#
    );
    assert_eq!(budget, 1, "unsent fact queries consumed budget");
    assert_eq!(resume, None);
    assert_eq!(watched, (1..=20).collect::<Vec<_>>());
    assert_eq!(queries, 2);
    Ok(())
}

#[test]
fn exhausted_fact_budget_still_holds_chunks_and_sets_resume() -> Result<()> {
    let FactObservation {
        unread,
        budget,
        resume,
        watched,
        queries,
    } = facts_after_stop(false, 0)?;
    assert_eq!(
        unread,
        vec![Unread::new(
            Some("github:example-org/tasks"),
            UnreadReason::GraphqlBudget,
            Some(20)
        )]
    );
    assert_eq!(budget, 0);
    assert_eq!(resume, Some(("github:example-org/tasks".to_owned(), 1)));
    assert_eq!(watched, (1..=20).collect::<Vec<_>>());
    assert_eq!(queries, 0);
    Ok(())
}

#[test]
fn a_fact_retry_after_a_401_is_charged_before_sending() -> Result<()> {
    for (budget, expected_calls) in [(1, 1), (2, 2)] {
        let subject = repo("example-org", "tasks");
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        fake.page(
            &issues_url(&api_base(), &subject, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(
            &issue_comments_url(&api_base(), &subject, 1),
            page(Vec::new()),
        );
        *fake.fact_unauthorized.borrow_mut() = 1;
        let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let mut configured = config(vec![1], 600, 2000);
        configured.person_login = Some("example-person".into());
        configured.facts_query_budget = budget;
        run(&fake, &request, &configured)?;
        assert_eq!(fake.fact_queries(), expected_calls, "budget {budget}");
        assert_eq!(
            fake.tokens_read_at.borrow().len(),
            usize::from(budget == 2) + 1
        );
        if budget == 1 {
            let watch: Value =
                serde_json::from_slice(&std::fs::read(request.state_dir.join("watch.json"))?)?;
            assert!(watch
                .pointer("/items/github:example-org~1tasks")
                .and_then(Value::as_array)
                .is_some_and(|items| items.contains(&json!(1))));
            let unread = unread_events(&fake);
            assert!(
                unread.contains(&Unread::new(
                    Some("github:example-org/tasks"),
                    UnreadReason::GraphqlBudget,
                    Some(1)
                )),
                "{unread:?}"
            );
            assert_eq!(
                watch.get("resume"),
                Some(&json!(["github:example-org/tasks", 1]))
            );
        }
    }
    Ok(())
}

#[test]
fn a_prepass_401_retries_without_spending_the_fact_budget() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = public_github(&[&subject]);
    quiet(&fake, &subject);
    fake.changed(&subject, "2026-10-20T00:00:00Z");
    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let mut configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    configured.person_login = Some("example-person".into());
    configured.facts_query_budget = 0;
    let first = run(&fake, &request, &configured)?;
    *fake.prepass_unauthorized.borrow_mut() = 1;
    let second = run(&fake, &next_request(&request, &first)?, &configured)?;
    assert_eq!(fake.asked(), vec![1, 1]);
    assert_eq!(fake.fact_queries(), 0);
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?.as_deref(),
        Some(LATER_END)
    );
    Ok(())
}

#[test]
fn a_failed_token_refresh_does_not_spend_an_unsent_fact_query() -> Result<()> {
    let first = repo("example-org", "first");
    let second = repo("example-org", "second");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone()]), (2, vec![second.clone()])]),
        token_read_failures: BTreeSet::from([2]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second] {
        fake.page(
            &issues_url(&api_base(), subject, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(
            &issue_comments_url(&api_base(), subject, 1),
            page(Vec::new()),
        );
    }
    *fake.fact_unauthorized.borrow_mut() = 1;
    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let mut configured = config(vec![1, 2], 600, 2000);
    configured.person_login = Some("example-person".into());
    configured.facts_query_budget = 2;
    run(&fake, &request, &configured)?;
    assert_eq!(
        fake.fact_queries(),
        2,
        "the second installation's fact query must still be sent"
    );
    Ok(())
}

#[test]
fn a_primary_limit_on_public_metadata_holds_only_its_installation() -> Result<()> {
    let first = repo("example-org", "first");
    let second = repo("example-org", "second");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone()]), (2, vec![second.clone()])]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second] {
        quiet(&fake, subject);
    }
    fake.public_throttles.borrow_mut().insert(
        "example-org/public".into(),
        Throttled {
            status: 403,
            retry_after: None,
            remaining: Some(0),
            resource: None,
        },
    );
    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let mut configured = config(vec![1, 2], 600, 2000);
    configured.person_login = Some("example-person".into());
    configured
        .public_repositories
        .push(super::super::public::Named::parse("example-org/public")?);
    let outcome = run(&fake, &request, &configured)?;
    assert!(!fake
        .get_log
        .borrow()
        .contains(&issues_url(&api_base(), &first, SINCE)));
    assert!(fake
        .get_log
        .borrow()
        .contains(&issues_url(&api_base(), &second, SINCE)));
    assert_eq!(
        cursor_of(&outcome, &stream_id(&first))?.as_deref(),
        Some(CURSOR)
    );
    assert_eq!(
        cursor_of(&outcome, &stream_id(&second))?.as_deref(),
        Some(WINDOW_END)
    );
    Ok(())
}

fn limited_facts() -> Throttled {
    Throttled {
        status: 403,
        retry_after: Some(Duration::ZERO),
        remaining: Some(4000),
        resource: None,
    }
}

fn unread_events(fake: &FakeGithub) -> Vec<Unread> {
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

fn stopped_read(graphql: bool, ruled: bool) -> Result<Vec<Unread>> {
    let first = repo("example-org", "first");
    let second = repo("example-org", "second");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone(), second.clone()])]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second] {
        quiet(&fake, subject);
    }
    if graphql {
        fake.page(
            &issues_url(&api_base(), &first, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(
            &issue_comments_url(&api_base(), &first, 1),
            page(Vec::new()),
        );
        fake.fact_throttles
            .borrow_mut()
            .extend([limited_facts(), limited_facts()]);
    } else {
        fake.page(
            &issues_url(&api_base(), &first, SINCE),
            Page {
                kind: PageKind::Throttled(Throttled {
                    status: 403,
                    retry_after: Some(Duration::ZERO),
                    remaining: Some(4000),
                    resource: None,
                }),
                ..Page::default()
            },
        );
    }
    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let mut configured = config(vec![1], 600, 2000);
    if ruled {
        configured.person_login = Some("example-person".into());
    }
    run(&fake, &request, &configured)?;
    Ok(unread_events(&fake))
}

#[test]
fn a_rest_stop_logs_unread_for_each_held_stream_only_under_the_rule() -> Result<()> {
    let unread = stopped_read(false, true)?;
    for name in ["first", "second"] {
        let stream = format!("github:example-org/{name}");
        assert!(
            unread.contains(&Unread::new(
                Some(&stream),
                UnreadReason::RestThrottled,
                None
            )),
            "{unread:?}"
        );
    }
    assert_eq!(stopped_read(false, false)?, Vec::<Unread>::new());
    Ok(())
}

/// A stream GitHub's throttle stopped, and each stream the run held after it, ends `stopped`:
/// none of them read to the window end.
#[test]
fn a_throttled_run_ends_each_stream_it_held_stopped() -> Result<()> {
    let first = repo("example-org", "first");
    let second = repo("example-org", "second");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone(), second.clone()])]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second] {
        quiet(&fake, subject);
    }
    fake.page(
        &issues_url(&api_base(), &first, SINCE),
        Page {
            kind: PageKind::Throttled(Throttled {
                status: 403,
                retry_after: Some(Duration::ZERO),
                remaining: Some(4000),
                resource: None,
            }),
            ..Page::default()
        },
    );
    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    for subject in [&first, &second] {
        assert_eq!(
            cursor_of(&outcome, &stream_id(subject))?.as_deref(),
            Some(CURSOR)
        );
        assert!(stopped_of(&outcome, &stream_id(subject))?);
    }
    Ok(())
}

#[test]
fn a_fact_query_stop_logs_throttled_for_each_held_stream() -> Result<()> {
    let unread = stopped_read(true, true)?;
    assert!(
        unread.contains(&Unread::new(
            Some("github:example-org/first"),
            UnreadReason::UnansweredQuery,
            Some(1)
        )),
        "{unread:?}"
    );
    for name in ["first", "second"] {
        let stream = format!("github:example-org/{name}");
        assert!(
            unread.contains(&Unread::new(
                Some(&stream),
                UnreadReason::RestThrottled,
                None
            )),
            "{unread:?}"
        );
    }
    Ok(())
}

#[test]
fn a_prepass_stop_logs_throttled_for_each_held_stream() -> Result<()> {
    let first = repo("example-org", "first");
    let second = repo("example-org", "second");
    let fake = public_github(&[&first, &second]);
    for subject in [&first, &second] {
        quiet(&fake, subject);
        fake.changed(subject, "2026-10-20T00:00:00Z");
    }
    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let mut configured = reading_public(config(vec![1], 600, 2000), &[&first, &second])?;
    configured.person_login = Some("example-person".into());
    let initial = run(&fake, &request, &configured)?;
    fake.prepass_throttles
        .borrow_mut()
        .extend([limited_facts(), limited_facts()]);
    fake.logged.borrow_mut().clear();
    let outcome = run(&fake, &next_request(&request, &initial)?, &configured)?;
    assert!(
        outcome.warnings.iter().any(|warning| warning
            .message
            .contains("did not say when 2 repositories last changed")),
        "{:?}",
        outcome.warnings
    );
    let unread = unread_events(&fake);
    for name in ["first", "second"] {
        let stream = format!("github:example-org/{name}");
        assert!(
            unread.contains(&Unread::new(
                Some(&stream),
                UnreadReason::RestThrottled,
                None
            )),
            "{unread:?}"
        );
        assert_eq!(
            stop_label(&fake, &stream)?,
            Some(UnreadReason::RestThrottled.name())
        );
    }
    Ok(())
}

/// An early stop holds only the names the query before the hello was to ask about. A name with
/// no cursor, which it does not ask about, is read as the stop refuses a read, with no request
/// sent, so the stream of one the deployment excludes by id is named nowhere, as when the stop
/// comes after its `GET /repos`.
#[test]
fn an_early_stop_names_no_stream_of_a_name_it_did_not_ask() -> Result<()> {
    let settled = repo("example-org", "settled");
    let cold = repo("example-org", "cold");
    let fake = public_github(&[&settled, &cold]);
    quiet(&fake, &settled);
    fake.changed(&settled, "2026-10-20T00:00:00Z");
    let request = request(BTreeMap::from([(stream_id(&settled), CURSOR.to_owned())]))?;
    let mut first = reading_public(config(vec![1], 600, 2000), &[&settled])?;
    first.person_login = Some("example-person".into());
    let initial = run(&fake, &request, &first)?;
    let mut configured = reading_public(config(vec![1], 600, 2000), &[&settled, &cold])?;
    configured.person_login = Some("example-person".into());
    configured.exclude_repository_ids = vec![5002];
    fake.prepass_throttles
        .borrow_mut()
        .extend([limited_facts(), limited_facts()]);
    fake.logged.borrow_mut().clear();
    let outcome = run(&fake, &next_request(&request, &initial)?, &configured)?;
    assert!(
        !outcome.streams.contains_key(&stream_id(&cold)),
        "{:?}",
        outcome.streams.keys()
    );
    assert_eq!(
        stop_label(&fake, &stream_id(&settled))?,
        Some(UnreadReason::RestThrottled.name())
    );
    Ok(())
}

#[test]
fn a_held_stream_preserves_earlier_unread_reasons() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let stream = stream_id(&subject);
    let request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
    let prior = Unread::new(Some(&stream), UnreadReason::UnreadGate, Some(2));
    let mut previous = Collected::new(WINDOW_END.to_owned());
    previous.unread.push(prior.clone());
    let held = held_after_limit(
        &Hold {
            request: &request,
            exclusion: &crate::exclude::Exclusion::default(),
            ruled: true,
        },
        &subject,
        None,
        UnreadReason::UnansweredQuery,
        Some(previous),
    )?;
    assert!(held.unread.contains(&prior), "{:?}", held.unread);
    assert!(held.unread.contains(&Unread::new(
        Some(&stream),
        UnreadReason::UnansweredQuery,
        None
    )));
    assert_eq!(held.cursor, CURSOR);
    assert!(held.records.is_empty());
    Ok(())
}

#[test]
fn a_throttle_on_another_resource_does_not_hold_rest_reads() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    quiet(&fake, &subject);
    let url = issues_url(&api_base(), &subject, SINCE);
    fake.queued.borrow_mut().insert(
        url.clone(),
        vec![
            Page {
                kind: PageKind::Throttled(Throttled {
                    status: 403,
                    retry_after: Some(Duration::ZERO),
                    remaining: Some(100),
                    resource: Some("graphql".to_owned()),
                }),
                ..Page::default()
            },
            page(Vec::new()),
        ],
    );
    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|read| **read == url)
            .count(),
        2
    );
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some(WINDOW_END)
    );
    Ok(())
}
