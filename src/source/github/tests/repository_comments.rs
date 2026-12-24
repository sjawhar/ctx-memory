use super::fixtures::*;
use super::requests::{fake, feed, first_request, rest_pull, tasks};

const FIRST: &str = "2026-09-30T23%3A59%3A59Z";
const SECOND: &str = "2026-10-25T09%3A59%3A59Z";
const TIE: &str = "2026-10-25T10:00:00Z";

fn listing_url(kind: &str, since: &str) -> String {
    format!("{}/repos/example-org/tasks/{kind}/comments?sort=updated&direction=asc&since={since}&per_page=100", api_base())
}

fn row(id: u64, time: &str, kind: &str, parent: u64) -> Value {
    let mut row = comment(id, time);
    let (field, collection) = if kind == "issues" {
        ("issue_url", "issues")
    } else {
        ("pull_request_url", "pulls")
    };
    if let Some(fields) = row.as_object_mut() {
        fields.insert(
            field.to_owned(),
            json!(format!(
                "{}/repos/example-org/tasks/{collection}/{parent}",
                api_base()
            )),
        );
    }
    row
}

fn mode(budget: u32) -> Result<GithubConfig> {
    parse_config(&json!({"installations":[1], "request_budget": budget,
            "repository_comment_reads":["example-org/tasks"]}))
}

fn subject() -> FakeGithub {
    let fake = fake();
    feed(&fake, vec![rest_pull(58)]);
    fake.page(&head_url(&api_base(), &tasks()), page(Vec::new()));
    fake.page(&listing_url("pulls", FIRST), page(Vec::new()));
    fake
}

#[test]
fn a_comment_moved_by_an_edit_does_not_hide_the_next_row() -> Result<()> {
    let fake = subject();
    let first = listing_url("issues", FIRST);
    let mut opening = page(vec![
        row(1, "2026-10-25T09:00:00Z", "issues", 58),
        row(2, TIE, "issues", 58),
    ]);
    let offset = format!("{first}&page=2");
    opening.next = Some(offset.clone());
    fake.page(&first, opening);
    // Editing row 2 after the opening page shifts untouched row 3 onto that earlier page.
    let edited = row(2, "2026-10-25T11:00:00Z", "issues", 58);
    fake.page(&offset, page(vec![edited.clone()]));
    let untouched = row(3, TIE, "issues", 58);
    fake.page(
        &listing_url("issues", SECOND),
        page(vec![untouched, edited]),
    );
    let outcome = run(&fake, &first_request()?, &mode(20)?)?;
    assert!(pointers(&outcome).contains("github:example-org/tasks#58/comment/3"));
    assert!(pointers(&outcome).contains("github:example-org/tasks#58/comment/2"));
    assert!(!fake.get_log.borrow().contains(&offset));
    assert!(!stopped_of(&outcome, &stream_id(&tasks()))?);
    Ok(())
}

#[test]
fn subsequent_reads_replay_the_stored_second() -> Result<()> {
    let fake = subject();
    let second = "2026-10-01T00:00:00Z";
    fake.page(
        &listing_url("issues", FIRST),
        page(vec![
            row(3, "2026-09-30T23:59:59Z", "issues", 58),
            row(1, second, "issues", 58),
            row(2, second, "issues", 58),
        ]),
    );
    let outcome = run(&fake, &first_request()?, &mode(20)?)?;
    let pointers = pointers(&outcome);
    assert!(pointers.contains("github:example-org/tasks#58/comment/1"));
    assert!(pointers.contains("github:example-org/tasks#58/comment/2"));
    assert!(!pointers.contains("github:example-org/tasks#58/comment/3"));
    Ok(())
}

fn paged_subject() -> FakeGithub {
    let fake = subject();
    let first = listing_url("issues", FIRST);
    let mut opening = page(vec![
        row(1, "2026-10-25T09:00:00Z", "issues", 58),
        row(2, TIE, "issues", 58),
    ]);
    opening.next = Some(format!("{first}&page=2"));
    fake.page(&first, opening);
    fake
}

fn assert_cursor_held(fake: &FakeGithub, budget: u32) -> Result<()> {
    let stream = stream_id(&tasks());
    let outcome = run(fake, &first_request()?, &mode(budget)?)?;
    assert!(stopped_of(&outcome, &stream)?);
    assert_eq!(cursor_of(&outcome, &stream)?.as_deref(), Some(CURSOR));
    Ok(())
}

#[test]
fn budget_cuts_keep_the_cursor_before_unread_comments() -> Result<()> {
    for scope in ["run", "repository"] {
        let fake = paged_subject();
        let first = listing_url("issues", FIRST);
        let next = listing_url("issues", SECOND);
        fake.page(&next, page(vec![row(2, TIE, "issues", 58)]));
        let stream = stream_id(&tasks());
        let request = first_request()?;
        let mut config = mode(if scope == "run" { 2 } else { 20 })?;
        config.repo_budget = 2;
        config.person_login = Some("example-person".to_owned());
        for _ in 0..2 {
            fake.logged.borrow_mut().clear();
            let outcome = run(&fake, &request, &config)?;
            assert!(stopped_of(&outcome, &stream)?);
            assert_eq!(cursor_of(&outcome, &stream)?.as_deref(), Some(CURSOR));
            assert_eq!(stop_label(&fake, &stream)?, Some("comment-scan-limit"));
            assert!(fake.logged.borrow().iter().any(|event| matches!(
                event, super::super::Event::FactsUnread(gap)
                    if gap.reason == super::super::UnreadReason::CommentScanLimit && gap.retryable
            )));
            let counts: Vec<_> = fake
                .logged
                .borrow()
                .iter()
                .filter_map(|event| match event {
                    super::super::Event::CommentScanLimit {
                        requests,
                        scope,
                        retryable,
                        ..
                    } => Some((*requests, *scope, *retryable)),
                    _ => None,
                })
                .collect();
            assert_eq!(counts, [(1, scope, true)]);
            assert!(!pointers(&outcome).contains("github:example-org/tasks#58/comment/1"));
        }
        assert_eq!(
            fake.get_log
                .borrow()
                .iter()
                .filter(|url| **url == first)
                .count(),
            2
        );
        assert!(!fake.get_log.borrow().contains(&next));
    }
    Ok(())
}

#[test]
fn missing_continuations_keep_the_cursor_before_unread_comments() -> Result<()> {
    let next = listing_url("issues", SECOND);
    for reply in [
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
        page(Vec::new()),
    ] {
        let fake = paged_subject();
        fake.page(&next, reply);
        assert_cursor_held(&fake, 20)?;
        assert!(fake.get_log.borrow().contains(&next));
    }
    Ok(())
}

#[test]
fn a_terminal_continuation_error_fails_the_stream() -> Result<()> {
    let next = listing_url("issues", SECOND);
    let fake = paged_subject();
    fake.failures
        .borrow_mut()
        .insert(next.clone(), "503 Service Unavailable".to_owned());
    let outcome = run(&fake, &first_request()?, &mode(20)?)?;
    let stream = outcome
        .streams
        .get(&stream_id(&tasks()))
        .context("repository outcome")?;
    assert_eq!(stream.status, StreamStatus::Error);
    assert_eq!(stream.cursor, None);
    assert!(stream
        .error
        .as_deref()
        .is_some_and(|error| error.contains("503")));
    assert!(fake.get_log.borrow().contains(&next));
    Ok(())
}

#[test]
fn an_overfull_second_falls_back_without_skipping_comments() -> Result<()> {
    let fake = subject();
    let first = listing_url("issues", FIRST);
    let mut opening = page((1..=100).map(|id| row(id, TIE, "issues", 58)).collect());
    opening.next = Some(format!("{first}&page=2"));
    fake.page(&first, opening.clone());
    let tie = listing_url("issues", SECOND);
    opening.next = Some(format!("{tie}&page=2"));
    fake.page(&tie, opening);
    fake.page(
        &format!("{tie}&page=2"),
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );
    let legacy = issue_comments_url(&api_base(), &tasks(), 58);
    let second = format!("{legacy}&page=2");
    let mut whole = page((1..=100).map(|id| comment(id, TIE)).collect());
    whole.next = Some(second.clone());
    whole.last = Some(second.clone());
    fake.page(&legacy, whole.clone());
    fake.page(&format!("{legacy}&since={FIRST}"), whole);
    fake.page(&second, page(vec![comment(101, TIE)]));
    let outcome = run(&fake, &first_request()?, &mode(30)?)?;
    assert!(pointers(&outcome).contains("github:example-org/tasks#58/comment/101"));
    assert!(fake
        .logged
        .borrow()
        .iter()
        .any(|event| event.line().contains("repository-comment-fallback")));
    // The item fallback cannot prove an unlisted parent did not also contribute to this second.
    assert_eq!(
        cursor_of(&outcome, &stream_id(&tasks()))?.as_deref(),
        Some(CURSOR)
    );
    Ok(())
}

#[test]
fn a_stable_overfull_second_requires_two_complete_reads() -> Result<()> {
    let fake = subject();
    let mut full = page((1..=100).map(|id| row(id, TIE, "issues", 58)).collect());
    let first = listing_url("issues", FIRST);
    let tie = listing_url("issues", SECOND);
    let next = format!("{tie}&page=2");
    full.next = Some(format!("{first}&page=2"));
    fake.page(&first, full.clone());
    full.next = Some(next.clone());
    fake.page(&tie, full);
    fake.page(&next, page(vec![row(101, TIE, "issues", 58)]));
    fake.page(
        &listing_url("issues", "2026-10-25T10%3A00%3A00Z"),
        page(Vec::new()),
    );
    let outcome = run(&fake, &first_request()?, &mode(30)?)?;
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|url| **url == next)
            .count(),
        2
    );
    assert!(pointers(&outcome).contains("github:example-org/tasks#58/comment/101"));
    assert!(!stopped_of(&outcome, &stream_id(&tasks()))?);
    Ok(())
}

#[test]
fn quiet_allowlisted_repository_finds_an_edit_without_a_parent_feed_change() -> Result<()> {
    let repo = tasks();
    let fake = public_github(&[&repo]);
    quiet(&fake, &repo);
    fake.changed(&repo, "2026-10-20T00:00:00Z");
    let old = reading_public(config(vec![1], 600, 2000), &[&repo])?;
    let first_window = || -> Result<TestRequest> {
        let request = first_request()?;
        let first = run(&fake, &request, &old)?;
        next_request(&request, &first)
    };
    let old_next = first_window()?;
    let unselected_next = first_window()?;
    let repository_next = first_window()?;
    let cursor_query = "2026-10-26T23%3A59%3A59Z";
    fake.page(
        &issues_url(&api_base(), &repo, WINDOW_END),
        page(Vec::new()),
    );
    fake.page(&listing_url("issues", cursor_query), page(Vec::new()));
    fake.page(
        &listing_url("pulls", cursor_query),
        page(vec![row(888, "2026-10-27T00:05:00Z", "pulls", 58)]),
    );
    let parent = format!("{}/repos/example-org/tasks/issues/58", api_base());
    fake.page(&parent, page(vec![rest_pull(58)]));
    fake.get_log.borrow_mut().clear();
    let old_result = run(&fake, &old_next, &old)?;
    assert!(!pointers(&old_result).contains("github:example-org/tasks#58/review-comment/888"));
    let old_reads = fake.get_log.take();
    let unselected = reading_public(
        parse_config(&json!({"installations":[1],
            "repository_comment_reads":["example-org/another"]}))?,
        &[&repo],
    )?;
    run(&fake, &unselected_next, &unselected)?;
    assert_eq!(fake.get_log.take(), old_reads);

    let result = run(
        &fake,
        &repository_next,
        &reading_public(mode(30)?, &[&repo])?,
    )?;
    assert!(pointers(&result).contains("github:example-org/tasks#58/review-comment/888"));
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|url| **url == parent)
            .count(),
        1
    );
    assert_eq!(
        *fake.get_log.borrow(),
        [
            listing_url("issues", cursor_query),
            listing_url("pulls", cursor_query),
            parent,
        ]
    );
    Ok(())
}

#[test]
fn an_unlisted_parents_metadata_does_not_start_readiness_or_a_watch() -> Result<()> {
    use super::requests::{knows, owner_pull, PERSON};

    let fake = fake();
    feed(&fake, Vec::new());
    fake.page(&listing_url("issues", FIRST), page(Vec::new()));
    fake.page(
        &listing_url("pulls", FIRST),
        page(vec![row(101, TIE, "pulls", 60)]),
    );
    fake.page(
        &format!("{}/repos/example-org/tasks/issues/60", api_base()),
        page(vec![rest_pull(60)]),
    );
    knows(&fake, 60, owner_pull(60), None);
    let mut config = mode(30)?;
    config.person_login = Some(PERSON.to_owned());
    let request = first_request()?;
    let outcome = run(&fake, &request, &config)?;
    assert!(pointers(&outcome).contains("github:example-org/tasks#60/review-comment/101"));
    assert_eq!(
        *fake.get_log.borrow(),
        [
            issues_url(&api_base(), &tasks(), SINCE),
            listing_url("issues", FIRST),
            listing_url("pulls", FIRST),
            format!("{}/repos/example-org/tasks/issues/60", api_base()),
        ],
        "repair-only parents must not read branch rules, statuses or submitted reviews",
    );
    assert_eq!(super::requests::take_logged_lines(&fake), [] as [String; 0]);
    assert_eq!(super::requests::watched_numbers(&request)?, [] as [u64; 0]);
    Ok(())
}

#[test]
fn the_repository_allowlist_is_the_only_comment_setting() -> Result<()> {
    let configured = parse_config(&json!({"repository_comment_reads":["Example-Org/Tasks"]}))?;
    assert!(configured.reads_repository_comments(&tasks()));
    assert!(!parse_config(&json!({}))?.reads_repository_comments(&tasks()));
    assert!(parse_config(&json!({"comment_reads":"repository"})).is_err());
    Ok(())
}

#[test]
fn the_fourth_continuation_hold_warns_and_a_complete_scan_resets_it() -> Result<()> {
    let fake = paged_subject();
    let request = first_request()?;
    let next = listing_url("issues", SECOND);
    fake.page(
        &next,
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );
    let configured = mode(30)?;
    for attempt in 1..=4 {
        fake.logged.borrow_mut().clear();
        let outcome = run(&fake, &request, &configured)?;
        assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
        let count = fake
            .logged
            .borrow()
            .iter()
            .filter_map(|event| match event {
                super::super::Event::RepositoryCommentSecondHeld { runs_held, .. } => {
                    Some(*runs_held)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(count, if attempt == 4 { vec![4] } else { Vec::new() });
    }
    fake.page(&next, page(vec![row(2, TIE, "issues", 58)]));
    let outcome = run(&fake, &request, &configured)?;
    assert!(!stopped_of(&outcome, &stream_id(&tasks()))?);
    let request = next_request(&request, &outcome)?;
    let next = listing_url("issues", "2026-10-26T23%3A59%3A59Z");
    fake.page(
        &issues_url(&api_base(), &tasks(), WINDOW_END),
        page(Vec::new()),
    );
    fake.page(
        &next,
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );
    fake.logged.borrow_mut().clear();
    let outcome = run(&fake, &request, &configured)?;
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    assert!(!fake
        .logged
        .borrow()
        .iter()
        .any(|event| event.line().contains("repository-comment-second-held")));
    Ok(())
}

#[test]
fn a_capped_backlog_finishes_its_feed_and_then_looks_up_the_missing_parents() -> Result<()> {
    let fake = subject();
    let subject = tasks();
    let base = api_base();
    let mut items = Vec::new();
    for (index, number) in (58..64).enumerate() {
        let time = format!("2026-10-25T10:0{index}:00Z");
        let mut item = rest_pull(number);
        item.as_object_mut()
            .context("fixture issue")?
            .insert("updated_at".to_owned(), json!(time));
        items.push(item);
        fake.page(
            &super::super::records::pull_reviews_url(&base, &subject, number),
            page(Vec::new()),
        );
    }
    fake.page(&issues_url(&base, &subject, SINCE), page(items.clone()));
    for (offset, item) in items.iter().enumerate() {
        let time = item
            .get("updated_at")
            .and_then(Value::as_str)
            .context("fixture item time")?;
        fake.page(
            &issues_url(&base, &subject, time),
            page(items.iter().skip(offset).cloned().collect()),
        );
    }
    let mut comments: Vec<_> = (58..64).map(|n| row(n, TIE, "issues", n)).collect();
    for orphan in [80, 81, 82, 83] {
        comments.push(row(orphan, TIE, "issues", orphan));
        fake.page(
            &format!("{base}/repos/example-org/tasks/issues/{orphan}"),
            page(vec![rest_pull(orphan)]),
        );
    }
    fake.page(&listing_url("issues", FIRST), page(comments));
    let mut request = first_request()?;
    let config = mode(6)?;
    let stream = stream_id(&subject);
    let mut complete = false;
    let mut final_pointers = BTreeSet::new();
    for index in 0..6 {
        let outcome = run(&fake, &request, &config)?;
        let current = cursor_of(&outcome, &stream)?.context("proposed cursor")?;
        final_pointers.extend(outcome.records.iter().map(|record| record.pointer.clone()));
        if index == 0 {
            assert!(
                current.starts_with("feed=") && current.ends_with(CURSOR),
                "{current}"
            );
            assert!(!fake
                .get_log
                .borrow()
                .iter()
                .any(|url| url.contains("/issues/80")));
        }
        if !stopped_of(&outcome, &stream)? {
            complete = true;
            break;
        }
        request.cursors.insert(stream.clone(), current);
    }
    assert!(complete, "the capped stream did not catch up");
    for number in (58..64).chain(80..=83) {
        assert!(final_pointers.contains(&format!(
            "github:example-org/tasks#{number}/comment/{number}"
        )));
    }
    for number in 80..=83 {
        let url = format!("{base}/repos/example-org/tasks/issues/{number}");
        assert_eq!(
            fake.get_log
                .borrow()
                .iter()
                .filter(|sent| **sent == url)
                .count(),
            1
        );
    }
    Ok(())
}

#[test]
fn an_edit_between_tie_passes_cannot_certify_a_second() -> Result<()> {
    assert_tie_held(false)
}

#[test]
fn repeating_a_comment_id_cannot_certify_an_overfull_second() -> Result<()> {
    assert_tie_held(true)
}

fn assert_tie_held(duplicate: bool) -> Result<()> {
    let fake = subject();
    let first = listing_url("issues", FIRST);
    let tie = listing_url("issues", SECOND);
    let next = format!("{tie}&page=2");
    let mut opening = page((1..=100).map(|id| row(id, TIE, "issues", 58)).collect());
    opening.next = Some(format!("{first}&page=2"));
    fake.page(&first, opening.clone());
    opening.next = Some(next.clone());
    fake.page(&tie, opening);
    fake.queued.borrow_mut().insert(
        next,
        vec![
            page(vec![row(
                if duplicate { 1 } else { 101 },
                TIE,
                "issues",
                58,
            )]),
            page(vec![row(
                if duplicate { 1 } else { 102 },
                TIE,
                "issues",
                58,
            )]),
        ],
    );
    fake.page(
        &listing_url("issues", "2026-10-25T10%3A00%3A00Z"),
        page(Vec::new()),
    );
    assert_cursor_held(&fake, 30)?;
    assert!(fake
        .logged
        .borrow()
        .iter()
        .any(|event| event.line().contains("repository-comment-fallback")));
    Ok(())
}

#[test]
fn a_fractional_first_fetch_can_pass_an_overfull_second() -> Result<()> {
    let fake = subject();
    let mut request = request(BTreeMap::new())?;
    request.window_end = at("2026-10-27T00:00:00.500Z")?;
    let first_query = "2026-10-25T23%3A59%3A59Z";
    let first = listing_url("issues", first_query);
    let tie = "2026-10-26T00:00:00.750Z";
    let next = format!("{first}&page=2");
    let mut opening = page((1..=100).map(|id| row(id, tie, "issues", 58)).collect());
    // Since can include the requested second, even when it is just before a
    // fractional cursor. That row participates in proof but is never published.
    if let Some(first_row) = opening.items.first_mut() {
        *first_row = row(1, "2026-10-25T23:59:59Z", "issues", 58);
    }
    opening.next = Some(next.clone());
    fake.page(&first, opening);
    fake.page(&next, page(vec![row(101, tie, "issues", 58)]));
    fake.page(
        &listing_url("issues", "2026-10-26T00%3A00%3A00Z"),
        page(vec![row(102, "2026-10-26T00:00:01Z", "issues", 58)]),
    );
    fake.page(&listing_url("pulls", first_query), page(Vec::new()));
    let mut parent = rest_pull(58);
    parent
        .as_object_mut()
        .context("fixture parent")?
        .insert("updated_at".to_owned(), json!("2026-10-26T01:00:00Z"));
    fake.page(
        &issues_url(&api_base(), &tasks(), "2026-10-26T00:00:00Z"),
        page(vec![parent]),
    );
    let outcome = run(&fake, &request, &mode(30)?)?;
    assert!(!stopped_of(&outcome, &stream_id(&tasks()))?);
    let pointers = pointers(&outcome);
    assert!(!pointers.contains("github:example-org/tasks#58/comment/1"));
    assert!(pointers.contains("github:example-org/tasks#58/comment/101"));
    assert!(pointers.contains("github:example-org/tasks#58/comment/102"));
    Ok(())
}

#[test]
fn a_comment_edited_past_the_window_is_held_instead_of_publishing_its_old_copy() -> Result<()> {
    let fake = paged_subject();
    fake.page(
        &listing_url("issues", SECOND),
        page(vec![
            row(2, TIE, "issues", 58),
            row(1, "2026-10-27T00:00:01Z", "issues", 58),
        ]),
    );
    let outcome = run(&fake, &first_request()?, &mode(20)?)?;
    assert!(!pointers(&outcome).contains("github:example-org/tasks#58/comment/1"));
    let warnings: Vec<_> = outcome
        .warnings
        .iter()
        .filter(|warning| {
            warning.message.contains("1 item(s)")
                && warning.message.contains("changed after the window ended")
        })
        .collect();
    assert_eq!(warnings.len(), 1, "{:?}", outcome.warnings);
    Ok(())
}

#[test]
fn an_incomplete_page_cannot_certify_comment_coverage() -> Result<()> {
    assert_retryable_hold(Page {
        incomplete_listing: true,
        ..page(vec![row(1, TIE, "issues", 58)])
    })
}

#[test]
fn a_row_before_the_requested_range_cannot_certify_comment_coverage() -> Result<()> {
    assert_retryable_hold(page(vec![row(1, "2026-09-30T23:59:58Z", "issues", 58)]))
}

#[test]
fn a_skipped_offset_cannot_certify_comment_coverage() -> Result<()> {
    assert_retryable_hold(Page {
        next: Some(format!("{}&page=3", listing_url("issues", FIRST))),
        ..page(vec![row(1, "2026-10-27T00:00:01Z", "issues", 58)])
    })
}

fn assert_retryable_hold(page: Page) -> Result<()> {
    let fake = subject();
    fake.page(&listing_url("issues", FIRST), page);
    let mut configured = mode(20)?;
    configured.person_login = Some("example-person".to_owned());
    let outcome = run(&fake, &first_request()?, &configured)?;
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    assert_eq!(
        cursor_of(&outcome, &stream_id(&tasks()))?.as_deref(),
        Some(CURSOR)
    );
    assert!(fake.logged.borrow().iter().any(|event| matches!(
        event, super::super::Event::FactsUnread(gap)
            if gap.reason == super::super::UnreadReason::CommentCoverage && gap.retryable
    )));
    Ok(())
}

#[test]
fn a_quiet_repository_still_reads_its_issue_feed_on_overload_fallback() -> Result<()> {
    let fake = fake();
    let repo = tasks();
    quiet(&fake, &repo);
    fake.changed(&repo, "2026-10-20T00:00:00Z");
    let request = first_request()?;
    let first = run(&fake, &request, &config(vec![1], 600, 2000))?;
    let request = next_request(&request, &first)?;
    let since = "2026-10-26T23%3A59%3A59Z";
    let tie = "2026-10-27T00:00:00Z";
    let bulk = listing_url("issues", since);
    let bulk_next = format!("{bulk}&page=2");
    let mut opening = page((1..=100).map(|id| row(id, tie, "issues", 58)).collect());
    opening.next = Some(bulk_next.clone());
    fake.page(&bulk, opening);
    fake.page(
        &bulk_next,
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );

    let base = api_base();
    let feed = issues_url(&base, &repo, WINDOW_END);
    let mut item = rest_pull(58);
    item.as_object_mut()
        .context("pull fixture")?
        .insert("updated_at".to_owned(), json!(tie));
    fake.page(&feed, page(vec![item]));
    let single = issue_comments_url(&base, &repo, 58);
    fake.page(
        &format!("{single}&since={since}"),
        page(vec![comment(101, tie)]),
    );
    fake.page(
        &super::super::records::pull_reviews_url(&base, &repo, 58),
        page(Vec::new()),
    );
    fake.page(
        &format!(
            "{}&since={since}",
            super::super::records::pull_review_comments_url(&base, &repo, 58)
        ),
        page(Vec::new()),
    );
    fake.get_log.borrow_mut().clear();
    let outcome = run(&fake, &request, &mode(30)?)?;
    assert!(stopped_of(&outcome, &stream_id(&repo))?);
    assert!(pointers(&outcome).contains("github:example-org/tasks#58/comment/101"));
    assert!(fake.get_log.borrow().contains(&feed));
    Ok(())
}

#[test]
fn unconfirmed_parents_cannot_publish_their_comments() -> Result<()> {
    let fake = subject();
    feed(&fake, Vec::new());
    fake.page(
        &listing_url("issues", FIRST),
        page(vec![row(101, TIE, "issues", 60)]),
    );
    let url = format!("{}/repos/example-org/tasks/issues/60", api_base());
    fake.page(
        &url,
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );
    let outcome = run(&fake, &first_request()?, &mode(20)?)?;
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    assert!(!pointers(&outcome).contains("github:example-org/tasks#60/comment/101"));
    assert!(fake.get_log.borrow().contains(&url));
    Ok(())
}

#[test]
fn a_truncated_feed_defers_parent_gets_even_with_a_request_left() -> Result<()> {
    let fake = subject();
    let repo = tasks();
    let base = api_base();
    let mut ten = rest_pull(10);
    let mut eleven = rest_pull(11);
    for (item, time) in [
        (&mut ten, "2026-10-02T00:00:00Z"),
        (&mut eleven, "2026-10-03T00:00:00Z"),
    ] {
        item.as_object_mut()
            .context("feed item")?
            .insert("updated_at".to_owned(), json!(time));
    }
    let feed = issues_url(&base, &repo, SINCE);
    let mut opening = page(vec![ten, eleven]);
    opening.next = Some(format!("{feed}&after=tail"));
    fake.page(&feed, opening);
    fake.page(
        &super::super::records::pull_reviews_url(&base, &repo, 10),
        page(Vec::new()),
    );
    fake.page(
        &listing_url("issues", FIRST),
        page(vec![row(1, TIE, "issues", 10), row(2, TIE, "issues", 12)]),
    );
    let parent = format!("{base}/repos/example-org/tasks/issues/12");
    fake.page(&parent, page(vec![rest_pull(12)]));
    let result = run(&fake, &first_request()?, &mode(5)?)?;
    assert!(stopped_of(&result, &stream_id(&repo))?);
    assert_eq!(fake.get_log.borrow().len(), 4);
    assert!(!fake.get_log.borrow().contains(&parent));
    assert!(pointers(&result).contains("github:example-org/tasks#10/comment/1"));
    Ok(())
}

#[test]
fn a_second_that_has_not_ended_cannot_use_offset_certification() -> Result<()> {
    use super::super::cursor_state::rfc3339;
    use chrono::{SubsecRound as _, TimeDelta, Utc};
    let fake = subject();
    let mut request = first_request()?;
    let second = (Utc::now() + TimeDelta::hours(1)).trunc_subsecs(0);
    let after = second + TimeDelta::seconds(1);
    let since = |time| crate::api::client::percent_encode(&rfc3339(time));
    request.window_end = second + TimeDelta::hours(1);
    let first = listing_url("issues", FIRST);
    let boundary = listing_url("issues", &since(second - TimeDelta::seconds(1)));
    let tail = format!("{boundary}&page=2");
    let mut opening = page(
        (1..=100)
            .map(|id| row(id, &rfc3339(second), "issues", 58))
            .collect(),
    );
    opening.next = Some(format!("{first}&page=2"));
    fake.page(&first, opening.clone());
    opening.next = Some(tail.clone());
    fake.page(&boundary, opening);
    fake.page(&tail, page(vec![row(101, &rfc3339(second), "issues", 58)]));
    fake.page(
        &listing_url("issues", &since(after - TimeDelta::seconds(1))),
        page(Vec::new()),
    );
    let outcome = run(&fake, &request, &mode(20)?)?;
    assert!(stopped_of(&outcome, &stream_id(&tasks()))?);
    assert!(!fake.get_log.borrow().contains(&tail));
    Ok(())
}

#[test]
fn a_second_that_cannot_fit_the_request_budget_is_named_and_held() -> Result<()> {
    let fake = subject();
    let first = listing_url("issues", FIRST);
    let next = listing_url("issues", SECOND);
    let mut full = page((1..=100).map(|id| row(id, TIE, "issues", 58)).collect());
    full.next = Some(format!("{first}&page=2"));
    fake.page(&first, full.clone());
    full.next = Some(format!("{next}&page=2"));
    fake.page(&next, full);
    let outcome = run(&fake, &first_request()?, &mode(4)?)?;
    let stream = stream_id(&tasks());
    assert!(stopped_of(&outcome, &stream)?);
    assert_eq!(cursor_of(&outcome, &stream)?.as_deref(), Some(CURSOR));
    assert_eq!(stop_label(&fake, &stream)?, Some("comment-scan-limit"));
    assert!(outcome.warnings.iter().any(|warning| warning
        .message
        .contains("3 paid comment requests")
        && warning.message.contains("one comment second")));
    Ok(())
}

#[test]
fn raising_the_request_budgets_finishes_the_scan_from_the_same_cursor() -> Result<()> {
    let fake = paged_subject();
    for (since, minute) in [(SECOND, 0_u64), ("2026-10-25T10%3A00%3A59Z", 1)] {
        let url = listing_url("issues", since);
        let mut reply = page(vec![
            row(
                minute + 2,
                &format!("2026-10-25T10:{minute:02}:00Z"),
                "issues",
                58,
            ),
            row(
                minute + 3,
                &format!("2026-10-25T10:{:02}:00Z", minute + 1),
                "issues",
                58,
            ),
        ]);
        reply.next = Some(format!("{url}&page=2"));
        fake.page(&url, reply);
    }
    let tail = listing_url("issues", "2026-10-25T10%3A01%3A59Z");
    fake.page(
        &tail,
        page(vec![row(4, "2026-10-25T10:02:00Z", "issues", 58)]),
    );
    let request = first_request()?;
    let stream = stream_id(&tasks());
    let mut constrained = mode(4)?;
    constrained.repo_budget = 4;
    let stopped = run(&fake, &request, &constrained)?;
    assert!(stopped_of(&stopped, &stream)?);
    assert_eq!(cursor_of(&stopped, &stream)?.as_deref(), Some(CURSOR));
    assert_eq!(stop_label(&fake, &stream)?, Some("comment-scan-limit"));
    assert!(!fake.get_log.borrow().contains(&tail));

    fake.logged.borrow_mut().clear();
    let mut larger = mode(12)?;
    larger.repo_budget = 12;
    let finished = run(&fake, &request, &larger)?;
    assert!(!stopped_of(&finished, &stream)?);
    assert_eq!(cursor_of(&finished, &stream)?.as_deref(), Some(WINDOW_END));
    assert_eq!(stop_label(&fake, &stream)?, None);
    assert!(fake.get_log.borrow().contains(&tail));
    let pointers = pointers(&finished);
    for id in 1..=4 {
        assert!(pointers.contains(&format!("github:example-org/tasks#58/comment/{id}")));
    }
    Ok(())
}
