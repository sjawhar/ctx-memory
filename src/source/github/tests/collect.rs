//! GitHub collection and request-governance tests.

use super::fixtures::*;

#[test]
fn the_eligibility_keys_parse() -> Result<()> {
    let config = parse_config(&json!({
        "person_login": "example-person",
        "agent_logins": ["*-agent"],
        "agent_signatures": ["-- an agent"],
    }))?;
    assert_eq!(config.person_login.as_deref(), Some("example-person"));
    assert_eq!(config.agent_logins, vec!["*-agent".to_owned()]);
    assert_eq!(config.agent_signatures, vec!["-- an agent".to_owned()]);
    assert!(parse_config(&json!({"person": "example-person"})).is_err());
    Ok(())
}

#[test]
fn a_repository_budget_cannot_disable_all_repository_reads() {
    let result = parse_config(&json!({"repository_request_budget": 0}));
    assert!(result.is_err_and(|error| error.to_string().contains("repository_request_budget")));
}

#[test]
fn fetches_issues_prs_comments_reviews_and_default_branch_commits() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    fake.page(
        &issues_url(&base, &subject, SINCE),
        page(vec![
            json!({
                "number": 1,
                "title": "Fix the parser",
                "body": "ship the GitHub source",
                "user": {"login": "ada", "id": 1},
                "updated_at": "2026-10-25T10:00:00Z",
                "html_url": "https://github.com/example-org/example-repo/issues/1"
            }),
            json!({
                "number": 2,
                "title": "Add the source",
                "body": "the pull request body",
                "pull_request": {"url": "https://api.github.com/repos/example-org/example-repo/pulls/2"},
                "user": {"login": "ada", "id": 1},
                "updated_at": "2026-10-25T11:00:00Z",
                "html_url": "https://github.com/example-org/example-repo/pull/2"
            }),
        ]),
    );
    fake.page(
        &issue_comments_url(&base, &subject, 1),
        page(vec![json!({
            "id": 9001,
            "body": "a comment on the issue",
            "user": {"login": "bob", "id": 2},
            "updated_at": "2026-10-25T12:00:00Z"
        })]),
    );
    fake.page(
        &issue_comments_url(&base, &subject, 2),
        page(vec![json!({
            "id": 9002,
            "body": "a comment on the pull request",
            "user": {"login": "bob", "id": 2},
            "updated_at": "2026-10-25T12:30:00Z"
        })]),
    );
    fake.page(
        &pull_reviews_url(&base, &subject, 2),
        page(vec![json!({
            "id": 7001,
            "body": "looks good to me",
            "state": "APPROVED",
            "user": {"login": "carol", "id": 3},
            "submitted_at": "2026-10-25T13:00:00Z"
        })]),
    );
    fake.page(
        &pull_review_comments_url(&base, &subject, 2),
        page(vec![json!({
            "id": 8001,
            "body": "one inline note",
            "user": {"login": "carol", "id": 3},
            "updated_at": "2026-10-25T13:30:00Z"
        })]),
    );
    branch_at_a_merge(&fake, &base, &subject);

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    assert_eq!(outcome.verbatim, Some(true));
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        pointers(&outcome),
        BTreeSet::from([
            "github:example-org/example-repo#1".to_owned(),
            "github:example-org/example-repo#2".to_owned(),
            "github:example-org/example-repo#1/comment/9001".to_owned(),
            "github:example-org/example-repo#2/comment/9002".to_owned(),
            "github:example-org/example-repo#2/review/7001".to_owned(),
            "github:example-org/example-repo#2/review-comment/8001".to_owned(),
            "github:example-org/example-repo@d56570d1234567".to_owned(),
        ])
    );
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some("feed=2026-10-27T00:00:00Z,head=d56570d1234567@2026-10-27T00:00:00Z")
    );
    Ok(())
}

fn branch_at_a_merge(fake: &FakeGithub, base: &str, subject: &Repo) {
    let merge = json!({
        "sha": "d56570d1234567",
        "commit": {
            "message": "Merge the lease work",
            "author": {"name": "Ada", "date": "2026-10-25T09:00:00Z"},
            "committer": {"date": "2026-10-25T09:00:00Z"}
        },
        "author": {"login": "ada", "id": 1}
    });
    branch_at(fake, subject, &merge);
    fake.page(
        &commits_url(base, subject, "d56570d1234567", SINCE),
        page(vec![merge]),
    );
}

/// The rule drops every commit, so a source under it reads none: no head, no history and no
/// comparison, and the cursor names no head. Control: the same run without `person_login`
/// reads the head and stores the commit.
#[test]
fn commits_are_not_read_while_the_rule_is_on() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "tasks");
    let merge = commit("d56570d1234567", "2026-10-25T09:00:00Z");
    let read_once = |ruled: bool| -> Result<(FakeGithub, SourceOutcome)> {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        fake.page(
            &issues_url(&base, &subject, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(
            &issue_comments_url(&base, &subject, 1),
            page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
        );
        branch_at(&fake, &subject, &merge);
        fake.page(
            &commits_url(&base, &subject, "d56570d1234567", SINCE),
            page(vec![merge.clone()]),
        );
        let configured = GithubConfig {
            person_login: ruled.then(|| "example-person".to_owned()),
            ..config(vec![1], 600, 2000)
        };
        let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let outcome = run(&fake, &request, &configured)?;
        Ok((fake, outcome))
    };
    let (ruled, under_rule) = read_once(true)?;
    let (unruled, without_rule) = read_once(false)?;

    let commit_urls = |fake: &FakeGithub| -> Vec<String> {
        fake.get_log
            .borrow()
            .iter()
            .filter(|url| {
                *url == &head_url(&base, &subject)
                    || url.contains("/commits")
                    || url.contains("/compare/")
            })
            .cloned()
            .collect()
    };
    assert_eq!(commit_urls(&ruled), Vec::<String>::new());
    assert!(
        pointers(&under_rule)
            .iter()
            .all(|pointer| !pointer.contains('@')),
        "{:?}",
        pointers(&under_rule)
    );
    assert_eq!(
        cursor_of(&under_rule, &stream_id(&subject))?.as_deref(),
        Some(WINDOW_END)
    );
    assert!(commit_urls(&unruled).contains(&head_url(&base, &subject)));
    assert!(pointers(&without_rule).contains("github:example-org/tasks@d56570d1234567"));
    Ok(())
}

#[test]
fn stops_at_request_budget_and_names_only_what_it_finished() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(&base, &subject, SINCE), first);
    let mut second = page(vec![issue(2, "2026-10-25T11:00:00Z")]);
    second.next = Some("page-3".to_owned());
    fake.page("page-2", second);
    fake.page("page-3", page(Vec::new()));
    fake.page(&issue_comments_url(&base, &subject, 1), page(Vec::new()));

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 3, 2000))?;

    // Three requests were paid for: two feed pages, then the first issue's comments, which
    // the feed left the last request for. The rest of the feed was never asked, and issue
    // 2, whose second may go on in the page not read, waits for the next run.
    assert_eq!(fake.get_log.borrow().len(), 3);
    assert!(!fake.get_log.borrow().iter().any(|url| url == "page-3"));
    // The cursor names what the run finished: the feed resumes after issue 1, and the
    // follow-ups are read from where the stream is stored through.
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some("feed=2026-10-25T10:00:00Z,issue=1@2026-10-01T00:00:00Z")
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("request budget")),
        "{:?}",
        outcome.warnings
    );
    assert_eq!(
        pointers(&outcome),
        BTreeSet::from(["github:example-org/example-repo#1".to_owned()])
    );
    Ok(())
}

/// A cursor and a stop warning reach the window, so neither names an issue a pattern of the
/// deployment excludes, even one the run finished or the cursor it was given names: the stream
/// resumes from the second that issue changed in, and its cursor counts the issue among those it
/// passed (`past=1`), which the source's state names beside it. A pattern that names the issue's
/// own pointer leaves the feed read. Control:
/// [`stops_at_request_budget_and_names_only_what_it_finished`], with no pattern, resumes after
/// issue 1 by its number.
#[test]
fn a_stop_names_no_issue_a_pattern_excludes() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    for given in [
        CURSOR.to_owned(),
        "feed=2026-10-25T10:00:00Z,issue=1@2026-10-01T00:00:00Z".to_owned(),
    ] {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
        first.next = Some("page-2".to_owned());
        fake.page(&issues_url(&base, &subject, SINCE), first.clone());
        fake.page(&issues_url(&base, &subject, "2026-10-25T10:00:00Z"), first);
        let mut second = page(vec![issue(2, "2026-10-25T11:00:00Z")]);
        second.next = Some("page-3".to_owned());
        fake.page("page-2", second);
        fake.page("page-3", page(Vec::new()));
        fake.page(&issue_comments_url(&base, &subject, 1), page(Vec::new()));

        let mut request = request(BTreeMap::from([(stream_id(&subject), given.clone())]))?;
        request.exclude = vec!["github:example-org/example-repo#1".to_owned()];
        let outcome = run(&fake, &request, &config(vec![1], 3, 2000))?;

        assert_eq!(
            cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
            Some("feed=2026-10-25T10:00:00Z,past=1@2026-10-01T00:00:00Z"),
            "given {given}"
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.message.contains("request budget")),
            "given {given}: {:?}",
            outcome.warnings
        );
        assert!(
            outcome
                .warnings
                .iter()
                .all(|warning| !warning.message.contains("#1")),
            "given {given}: {:?}",
            outcome.warnings
        );
    }
    Ok(())
}

/// A stream that stops after an issue a pattern names, in a second later issues share, moves
/// on across runs all the same: its cursor resumes after the last finished issue no pattern
/// names, and the source's state keeps the issue it finished last beside that cursor, so the
/// next run given it resumes after that issue, whatever the budget. Issues 1, 2 and 3 all
/// changed at 10:00:00 and the pattern names #2; a budget of 3 (one feed page and two issues'
/// comments) finishes two issues a run, and one of 2 finishes one. Control: with no pattern,
/// the same runs read to the window end.
#[test]
fn a_stream_that_stops_after_an_excluded_issue_moves_on() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let stream = stream_id(&subject);
    let second = "2026-10-25T10:00:00Z";
    for budget in [3, 2] {
        for patterned in [false, true] {
            let fake = FakeGithub {
                repos: BTreeMap::from([(1, vec![subject.clone()])]),
                ..FakeGithub::default()
            };
            let feed = page(vec![issue(1, second), issue(2, second), issue(3, second)]);
            for since in [SINCE, second] {
                fake.page(&issues_url(&base, &subject, since), feed.clone());
            }
            for number in 1..=3 {
                fake.page(
                    &issue_comments_url(&base, &subject, number),
                    page(Vec::new()),
                );
            }
            let mut request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
            request.exclude = vec!["github:example-org/example-repo@*".to_owned()];
            if patterned {
                request
                    .exclude
                    .push("github:example-org/example-repo#2".to_owned());
            }
            let label = format!("budget {budget}, patterned {patterned}");
            let mut cursors = Vec::new();
            let mut outcome = run(&fake, &request, &config(vec![1], budget, 2000))?;
            for _ in 0..5 {
                cursors.push(cursor_of(&outcome, &stream)?.unwrap_or_default());
                if !stopped_of(&outcome, &stream)? {
                    break;
                }
                request = next_request(&request, &outcome)?;
                outcome = run(&fake, &request, &config(vec![1], budget, 2000))?;
            }
            assert!(
                !stopped_of(&outcome, &stream)?,
                "{label}: the stream did not read to its end: {cursors:?}"
            );
            assert!(
                !patterned || cursors.iter().all(|cursor| !cursor.contains("issue=2")),
                "{label}: a cursor names issue 2: {cursors:?}"
            );
            // Two issues a run: the first run finished #1 and #2, and its cursor resumes after
            // #1, the last of them no pattern names, and counts #2, which it passed past #1.
            if budget == 3 {
                assert_eq!(
                    cursors.first().map(String::as_str),
                    Some(if patterned {
                        "feed=2026-10-25T10:00:00Z,issue=1,past=1@2026-10-01T00:00:00Z"
                    } else {
                        "feed=2026-10-25T10:00:00Z,issue=2@2026-10-01T00:00:00Z"
                    }),
                    "{label}: {cursors:?}"
                );
            }
            // One issue a run: the second run finished #2 alone, and its cursor keeps naming #1,
            // the issue of that second the first run's cursor named, and counts the one issue a
            // pattern names it passed since; the state keeps #2.
            if budget == 2 && patterned {
                assert_eq!(
                    cursors.get(1).map(String::as_str),
                    Some("feed=2026-10-25T10:00:00Z,issue=1,past=1@2026-10-01T00:00:00Z"),
                    "{label}: {cursors:?}"
                );
            }
        }
    }
    Ok(())
}

/// A run's state is saved before the fetch publishes its window, and a fetch can fail after,
/// leaving the cursors where they were: the next run is then given the cursor the run before it
/// was. A cursor that keeps an issue in the state differs from the one it was given, so an issue
/// kept beside it never applies to that older cursor, and the next run reads again what the
/// unpublished window held: the comment on issue #2, whose own pointer a pattern names and whose
/// comment none does. Issues 1, 2 and 3 changed at 10:00:00; one issue a run. Control: when the
/// second run's window is published, its records hold the comment.
#[test]
fn an_issue_kept_beside_an_unpublished_cursor_is_read_again() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let stream = stream_id(&subject);
    let second = "2026-10-25T10:00:00Z";
    let comment_77 = "github:example-org/example-repo#2/comment/77";
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let feed = page(vec![issue(1, second), issue(2, second), issue(3, second)]);
    for since in [SINCE, second] {
        fake.page(&issues_url(&base, &subject, since), feed.clone());
    }
    for number in [1, 3] {
        fake.page(
            &issue_comments_url(&base, &subject, number),
            page(Vec::new()),
        );
    }
    fake.page(
        &issue_comments_url(&base, &subject, 2),
        page(vec![comment(77, second)]),
    );
    let mut first_request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
    first_request.exclude = vec![
        "github:example-org/example-repo@*".to_owned(),
        "github:example-org/example-repo#2".to_owned(),
    ];
    let config = config(vec![1], 2, 2000);
    let first = run(&fake, &first_request, &config)?;
    let second_request = next_request(&first_request, &first)?;
    let second_run = run(&fake, &second_request, &config)?;
    // The control: the second run read issue #2 and its comment.
    assert!(
        pointers(&second_run).contains(comment_77),
        "{:?}",
        pointers(&second_run)
    );
    // Its window is not published: the third run is given the cursor the second was.
    let third = run(&fake, &second_request, &config)?;
    assert!(
        pointers(&third).contains(comment_77),
        "the run after an unpublished window skipped issue #2: {:?} (cursors {:?}, {:?})",
        pointers(&third),
        cursor_of(&second_run, &stream)?,
        cursor_of(&third, &stream)?
    );
    Ok(())
}

/// GitHub's feed lists an issue again when the issue changes while the run pages through the
/// feed: it pages by key, so the changed issue moves to the end. The run follows the issue once,
/// as its newest copy names it, so each comment is stored once; that copy changed after the
/// window ended, so the issue's own record waits for the next fetch.
#[test]
fn an_issue_the_feed_lists_twice_is_followed_once() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(&base, &subject, SINCE), first);
    // Changed after the window ended, while the run read the first page.
    fake.page("page-2", page(vec![issue(1, "2026-10-27T00:05:00Z")]));
    fake.page(
        &issue_comments_url(&base, &subject, 1),
        page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
    );
    fake.page(&head_url(&base, &subject), page(Vec::new()));

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let comment = "github:example-org/example-repo#1/comment/9001";
    assert_eq!(
        outcome
            .records
            .iter()
            .filter(|record| record.pointer == comment)
            .count(),
        1,
        "{:?}",
        pointers(&outcome)
    );
    assert_eq!(pointers(&outcome), BTreeSet::from([comment.to_owned()]));
    let comments_url = issue_comments_since_url(&base, &subject, 1, "2026-09-30T23:59:59Z");
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|url| **url == comments_url)
            .count(),
        1
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("1 item(s)")
                && warning.message.contains("changed after the window ended")),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// The feed lists issue 1, then issue 2 and issue 1 again, changed while the run read the first
/// page. The run follows issue 1 at its newest copy's place, after issue 2, so a run the budget
/// stops after one issue has finished issue 2 alone: its cursor names issue 2, the newest key it
/// finished, and never passes issue 1's newest copy, which the next run reads.
#[test]
fn a_run_stopped_after_a_twice_listed_issue_resumes_after_the_newest_key_it_finished() -> Result<()>
{
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(&base, &subject, SINCE), first);
    fake.page(
        "page-2",
        page(vec![
            issue(2, "2026-10-25T11:00:00Z"),
            issue(1, "2026-10-25T12:00:00Z"),
        ]),
    );
    fake.page(&issue_comments_url(&base, &subject, 2), page(Vec::new()));
    fake.page(
        &issue_comments_url(&base, &subject, 1),
        page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
    );

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    // Two feed pages and one issue's comments.
    let outcome = run(&fake, &request, &config(vec![1], 3, 2000))?;

    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some("feed=2026-10-25T11:00:00Z,issue=2@2026-10-01T00:00:00Z")
    );
    let comments_of_1 = issue_comments_since_url(&base, &subject, 1, "2026-09-30T23:59:59Z");
    assert!(
        !fake.get_log.borrow().contains(&comments_of_1),
        "{:?}",
        fake.get_log.borrow()
    );
    assert!(
        !pointers(&outcome).contains("github:example-org/example-repo#1/comment/9001"),
        "{:?}",
        pointers(&outcome)
    );
    Ok(())
}

/// The feed lists issue 1, then issue 1 again on its second page, changed after the window
/// ended while the run read the first, then issue 2 on a third page. The reserve the feed keeps
/// for the issues it listed counts issue 1 once, as the run follows it once: one issue, in one
/// second, costs no reserve, so the feed reads its third page, and a run with one request left
/// after that follows issue 1 and stores its comment. Counted twice, the two copies made the
/// feed stop after its second page, and the run then left issue 1's newest copy out with the
/// last second the feed reached and finished nothing, at either budget.
#[test]
fn a_twice_listed_issue_is_reserved_once_under_a_tight_budget() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let feed = issues_url(&base, &subject, SINCE);
    let comments_of_1 = issue_comments_url(&base, &subject, 1);
    let mut observed = Vec::new();
    for budget in [3, 4] {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
        first.next = Some("page-2".to_owned());
        fake.page(&feed, first);
        let mut second = page(vec![issue(1, "2026-10-27T00:05:00Z")]);
        second.next = Some("page-3".to_owned());
        fake.page("page-2", second);
        fake.page("page-3", page(vec![issue(2, "2026-10-27T00:06:00Z")]));
        fake.page(
            &comments_of_1,
            page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
        );
        fake.page(&issue_comments_url(&base, &subject, 2), page(Vec::new()));

        let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let outcome = run(&fake, &request, &config(vec![1], budget, 2000))?;
        // (budget, requests sent, records stored, cursor)
        observed.push((
            budget,
            fake.get_log.borrow().clone(),
            pointers(&outcome),
            cursor_of(&outcome, &stream_id(&subject))?,
        ));
    }

    let pages = vec![feed, "page-2".to_owned(), "page-3".to_owned()];
    assert_eq!(
        observed,
        vec![
            (3, pages.clone(), BTreeSet::new(), Some(CURSOR.to_owned())),
            (
                4,
                [
                    pages,
                    vec![issue_comments_since_url(
                        &base,
                        &subject,
                        1,
                        "2026-09-30T23:59:59Z"
                    )]
                ]
                .concat(),
                BTreeSet::from(["github:example-org/example-repo#1/comment/9001".to_owned()]),
                Some(CURSOR.to_owned())
            ),
        ]
    );
    Ok(())
}

/// The feed lists issues 1 and 2 on its first page, issue 3 and issue 1 again, changed after the
/// window ended while the run read the first page, on its second, and issue 4 on its third. The
/// warning about the issues the feed listed again names only those the run followed, so its
/// "were each followed once" holds. At budgets 4 and 5 the feed stops after its second page,
/// whose last second holds issue 1's newest copy, so the run follows issues 2 and 3 alone and
/// leaves issue 1 to the next run: no warning. At budget 6 it reads the third page and follows
/// issues 2, 3 and 1: one.
///
/// Last, a run that stops while it follows an issue before the re-listed one: the feed lists
/// issues 1 and 2, then issue 1 again, changed before the window ended, so no cut drops it.
/// Issue 2's filtered answer has a next page, so the source starts the whole listing. At budget
/// 5 it stops while it follows issue 2, and never follows issue 1: no warning.
#[test]
fn the_relisted_warning_counts_only_the_issues_the_run_followed() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let comments_of_1 = issue_comments_url(&base, &subject, 1);
    let since_comments_of_1 = issue_comments_since_url(&base, &subject, 1, "2026-09-30T23:59:59Z");
    let mut observed = Vec::new();
    for budget in [4, 5, 6] {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        let mut first = page(vec![
            issue(1, "2026-10-25T10:00:00Z"),
            issue(2, "2026-10-25T10:30:00Z"),
        ]);
        first.next = Some("page-2".to_owned());
        fake.page(&issues_url(&base, &subject, SINCE), first);
        let mut second = page(vec![
            issue(3, "2026-10-25T11:00:00Z"),
            issue(1, "2026-10-27T00:05:00Z"),
        ]);
        second.next = Some("page-3".to_owned());
        fake.page("page-2", second);
        fake.page("page-3", page(vec![issue(4, "2026-10-27T00:06:00Z")]));
        fake.page(
            &comments_of_1,
            page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
        );
        for number in 2..=4 {
            fake.page(
                &issue_comments_url(&base, &subject, number),
                page(Vec::new()),
            );
        }

        let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let outcome = run(&fake, &request, &config(vec![1], budget, 2000))?;
        // (budget, the run followed issue 1, its warnings about issues the feed listed again)
        observed.push((
            budget,
            fake.get_log.borrow().contains(&since_comments_of_1),
            relisted_warnings(&outcome),
        ));
    }

    let (fake, second_page) = feed_with_a_costly_issue(&base, &subject);
    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 5, 2000))?;
    let stopped_on_2 = fake.get_log.borrow().last() == Some(&second_page);
    observed.push((
        5,
        fake.get_log.borrow().contains(&since_comments_of_1),
        relisted_warnings(&outcome),
    ));
    assert!(stopped_on_2, "{:?}", fake.get_log.borrow());

    let warned = "1 issue(s) the feed listed again, because they changed while the run read it, \
                  were each followed once";
    assert_eq!(
        observed
            .iter()
            .map(|(budget, followed, warnings)| (
                *budget,
                *followed,
                warnings.iter().any(|warning| warning.ends_with(warned)),
                warnings.len()
            ))
            .collect::<Vec<_>>(),
        vec![
            (4, false, false, 0),
            (5, false, false, 0),
            (6, true, true, 1),
            // The run that stops while it follows issue 2, at budget 5.
            (5, false, false, 0)
        ],
        "{observed:?}"
    );
    Ok(())
}

/// The warnings of `outcome` about the issues the feed listed again.
fn relisted_warnings(outcome: &SourceOutcome) -> Vec<String> {
    outcome
        .warnings
        .iter()
        .filter(|warning| warning.message.contains("the feed listed again"))
        .map(|warning| warning.message.clone())
        .collect()
}

/// A GitHub whose feed lists issues 1 and 2, then issue 1 again, changed before the window
/// ended, and whose issue 2 has two pages of comments, with the URL of the second.
fn feed_with_a_costly_issue(base: &str, subject: &Repo) -> (FakeGithub, String) {
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![
        issue(1, "2026-10-25T10:00:00Z"),
        issue(2, "2026-10-25T10:30:00Z"),
    ]);
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(base, subject, SINCE), first);
    fake.page("page-2", page(vec![issue(1, "2026-10-25T11:00:00Z")]));
    let comments_of_2 = issue_comments_url(base, subject, 2);
    let second_page = format!("{comments_of_2}&page=2");
    let mut opening = page(vec![comment(9002, "2026-10-25T10:20:00Z")]);
    opening.next = Some(second_page.clone());
    opening.last = Some(second_page.clone());
    fake.page(&comments_of_2, opening);
    fake.page(
        &second_page,
        page(vec![comment(9003, "2026-10-25T10:25:00Z")]),
    );
    fake.page(
        &issue_comments_url(base, subject, 1),
        page(vec![comment(9001, "2026-10-25T12:00:00Z")]),
    );
    (fake, second_page)
}

/// A page sent three times, because the first two tries got no answer, costs three requests of
/// the budget: GitHub may have counted each one.
#[test]
fn a_page_sent_again_is_charged_for_each_time_it_was_sent() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &subject, SINCE);
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.next = Some("page-2".to_owned());
    fake.page(&feed, first);
    fake.no_answer.borrow_mut().insert(feed.clone(), 2);
    fake.page("page-2", page(Vec::new()));
    fake.page(&issue_comments_url(&base, &subject, 1), page(Vec::new()));

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 4, 2000))?;

    // The first page cost three of the four requests and the feed's second page the last one,
    // so issue 1's comments wait for the next run. Charged once, the first page would have left
    // two requests, and the comments would have been read.
    let sent = fake.get_log.borrow().clone();
    assert_eq!(
        sent,
        vec![feed.clone(), feed.clone(), feed, "page-2".to_owned()],
        "{sent:?}"
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("request budget")),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// With one request of the budget left, a read that gets no answer is not sent again: the
/// budget, not the retry, decides how many requests the run sends.
#[test]
fn a_read_that_gets_no_answer_is_not_sent_again_past_the_budget() -> Result<()> {
    let base = api_base();
    let first = repo("example-org", "first-repo");
    let second = repo("example-org", "second-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone(), second.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &first, SINCE);
    fake.no_answer.borrow_mut().insert(feed.clone(), 3);

    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let outcome = run(&fake, &request, &config(vec![1], 1, 2000))?;

    // Only the first repository's feed was attempted. Neither cursor moves when the run
    // cannot afford the retry or the second repository's first request.
    assert_eq!(*fake.get_log.borrow(), vec![feed]);
    for repo in [&first, &second] {
        let stream = stream_id(repo);
        assert!(stopped_of(&outcome, &stream)?);
        assert_eq!(cursor_of(&outcome, &stream)?.as_deref(), Some(CURSOR));
    }
    Ok(())
}

/// With a token secret, a page GitHub refuses with `401` makes the source read the secret again
/// and send the page once more, and that second try is charged to the budget like the first.
#[test]
fn a_page_refused_with_401_is_read_again_and_charged_again() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &subject, SINCE);
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.next = Some("page-2".to_owned());
    fake.page(&feed, first);
    fake.unauthorized.borrow_mut().insert(feed.clone(), 1);
    fake.page("page-2", page(Vec::new()));
    fake.page(&issue_comments_url(&base, &subject, 1), page(Vec::new()));

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 3, 2000))?;

    // The refused page and its second try cost two of the three requests and the feed's second
    // page the last one, so issue 1's comments wait for the next run. Charged once, the
    // refused page would have left a request for the comments.
    let sent = fake.get_log.borrow().clone();
    assert_eq!(
        sent,
        vec![feed.clone(), feed, "page-2".to_owned()],
        "{sent:?}"
    );
    // Once before the installation's first read, and once after the refusal.
    assert_eq!(*fake.tokens_read_at.borrow(), vec![0, 1]);
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("request budget")),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// With the budget spent by the refused try, the page is not sent again: the budget, not the
/// refusal, decides how many requests the run sends.
#[test]
fn a_page_refused_with_401_is_not_sent_again_past_the_budget() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &subject, SINCE);
    fake.unauthorized.borrow_mut().insert(feed.clone(), 1);

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 1, 2000))?;

    assert_eq!(*fake.get_log.borrow(), vec![feed]);
    let failed = outcome
        .streams
        .get(&stream_id(&subject))
        .context("the repository has a stream result")?;
    assert_eq!(failed.status, StreamStatus::Error);
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("401 Unauthorized")),
        "{:?}",
        failed.error
    );
    Ok(())
}

#[test]
fn a_retryable_error_at_the_repository_cap_keeps_the_finished_prefix() -> Result<()> {
    for unauthorized in [false, true] {
        let base = api_base();
        let subject = repo("example-org", "example-repo");
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        fake.page(
            &issues_url(&base, &subject, SINCE),
            page(vec![
                issue(1, "2026-10-25T10:00:00Z"),
                issue(2, "2026-10-25T11:00:00Z"),
            ]),
        );
        fake.page(
            &issue_comments_url(&base, &subject, 1),
            page(vec![comment(11, "2026-10-25T10:00:00Z")]),
        );
        let failing = issue_comments_since_url(&base, &subject, 2, "2026-09-30T23:59:59Z");
        if unauthorized {
            fake.unauthorized.borrow_mut().insert(failing, 1);
        } else {
            fake.no_answer.borrow_mut().insert(failing, 1);
        }
        let stream = stream_id(&subject);
        let request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
        let mut configured = config(vec![1], 10, 2000);
        configured.repo_budget = 3;
        let outcome = run(&fake, &request, &configured)?;
        assert!(stopped_of(&outcome, &stream)?);
        assert_eq!(stop_label(&fake, &stream)?, Some("repository-budget"));
        assert_eq!(
            cursor_of(&outcome, &stream)?.as_deref(),
            Some("feed=2026-10-25T10:00:00Z,issue=1@2026-10-01T00:00:00Z")
        );
        assert!(pointers(&outcome).contains("github:example-org/example-repo#1/comment/11"));
        assert_eq!(fake.get_log.borrow().len(), 3);
    }
    Ok(())
}

#[test]
fn only_a_retryable_no_answer_becomes_a_repository_budget_stop() -> Result<()> {
    for (cap, terminal) in [(2, false), (3, true)] {
        let subject = repo("example-org", "example-repo");
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        let feed = issues_url(&api_base(), &subject, SINCE);
        fake.no_answer.borrow_mut().insert(feed.clone(), 3);
        let stream = stream_id(&subject);
        let request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
        let mut configured = config(vec![1], 10, 2000);
        configured.repo_budget = cap;
        let outcome = run(&fake, &request, &configured)?;
        assert_eq!(*fake.get_log.borrow(), vec![feed; usize::try_from(cap)?]);
        if terminal {
            let result = outcome.streams.get(&stream).context("repository result")?;
            assert_eq!(result.status, StreamStatus::Error);
            assert!(result
                .error
                .as_deref()
                .is_some_and(|error| { error.contains("GitHub gave no answer in 3 tries") }));
        } else {
            assert!(stopped_of(&outcome, &stream)?);
            assert_eq!(cursor_of(&outcome, &stream)?.as_deref(), Some(CURSOR));
        }
    }
    Ok(())
}

/// A page GitHub refuses again after the secret was read again is not sent a third time.
#[test]
fn a_page_refused_with_401_twice_is_not_sent_a_third_time() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &subject, SINCE);
    fake.unauthorized.borrow_mut().insert(feed.clone(), 2);

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 10, 2000))?;

    assert_eq!(*fake.get_log.borrow(), vec![feed.clone(), feed]);
    assert_eq!(*fake.tokens_read_at.borrow(), vec![0, 1]);
    let failed = outcome
        .streams
        .get(&stream_id(&subject))
        .context("the repository has a stream result")?;
    assert_eq!(failed.status, StreamStatus::Error);
    Ok(())
}

/// The run reads the token secret again when it moves on to another installation's
/// repositories, so a version the minter wrote after the listings reaches that installation's
/// reads; repositories of one installation share one read.
#[test]
fn each_installations_reads_start_from_a_fresh_read_of_the_tokens() -> Result<()> {
    let first = repo("example-org", "first-repo");
    let second = repo("example-org", "second-repo");
    let third = repo("other-org", "third-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([
            (1, vec![first.clone(), second.clone()]),
            (2, vec![third.clone()]),
        ]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second, &third] {
        quiet(&fake, subject);
    }

    let request = request(
        [&first, &second, &third]
            .into_iter()
            .map(|subject| (stream_id(subject), CURSOR.to_owned()))
            .collect(),
    )?;
    run(&fake, &request, &config(vec![1, 2], 100, 2000))?;

    let sent = fake.get_log.borrow().clone();
    let read_at = fake.tokens_read_at.borrow().clone();
    let other_org = sent
        .iter()
        .position(|url| url.contains("/other-org/"))
        .context("the second installation was read")?;
    assert_eq!(read_at, vec![0, other_org], "{sent:?}");
    Ok(())
}

/// A read that gets no answer in three tries errors its stream, the three tries are charged,
/// and the run goes on to the next repository with the budget that is left.
#[test]
fn a_read_that_never_gets_an_answer_costs_three_requests_and_the_run_goes_on() -> Result<()> {
    let base = api_base();
    let first = repo("example-org", "first-repo");
    let second = repo("example-org", "second-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![first.clone(), second.clone()])]),
        ..FakeGithub::default()
    };
    let feed = issues_url(&base, &first, SINCE);
    fake.no_answer.borrow_mut().insert(feed.clone(), 3);
    let other = issues_url(&base, &second, SINCE);
    fake.page(&other, page(Vec::new()));

    let request = request(BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]))?;
    let outcome = run(&fake, &request, &config(vec![1], 4, 2000))?;

    // Three tries of the first feed, then the second feed with the one request left; the
    // second repository's commits wait for the next run.
    let sent = fake.get_log.borrow().clone();
    assert_eq!(
        sent,
        vec![feed.clone(), feed.clone(), feed, other],
        "{sent:?}"
    );
    let failed = outcome
        .streams
        .get(&stream_id(&first))
        .context("the first repository has a stream result")?;
    assert_eq!(failed.status, StreamStatus::Error);
    assert!(
        failed.error.as_deref().is_some_and(
            |error| error.starts_with("GitHub gave no answer in 3 tries: connection closed")
        ),
        "{:?}",
        failed.error
    );
    Ok(())
}

#[test]
fn stops_when_rate_limit_remaining_is_low() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.rate_remaining = Some(1500);
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(&base, &subject, SINCE), first);
    fake.page("page-2", page(Vec::new()));

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    // The second page was never asked, because the rate limit had fallen under the floor.
    assert_eq!(fake.get_log.borrow().len(), 1);
    assert_eq!(
        stop_label(&fake, &stream_id(&subject))?,
        Some("rest-rate-limit")
    );
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some(CURSOR)
    );
    assert!(
        outcome
            .warnings
            .iter()
            .any(|warning| warning.message.contains("rate limit")),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// GitHub keeps one rate limit per installation token, so a limit that is low on one
/// installation says nothing about another's. A run that kept one remaining count for every
/// installation would hold every later repository once one installation's answer reported it
/// under the floor, those of an installation with thousands of requests left among them. A
/// real run did that: one installation answered 1,996 remaining, and the run held two of the
/// other installation's repositories, which had changed, with "GitHub's remaining rate limit is
/// low", while that installation had about 10,500 of 11,550 left and was never asked.
#[test]
fn a_low_rate_limit_on_one_installation_holds_no_repository_of_another() -> Result<()> {
    let base = api_base();
    let held = repo("other-org", "busy");
    let free = repo("example-org", "quiet");
    let fake = FakeGithub {
        repos: BTreeMap::from([
            (1_000_002, vec![held.clone()]),
            (1_000_001, vec![free.clone()]),
        ]),
        ..FakeGithub::default()
    };
    quiet(&fake, &held);
    quiet(&fake, &free);
    // The other-org installation is under the floor; the example-org one has plenty left.
    let mut low = page(Vec::new());
    low.rate_remaining = Some(1500);
    fake.page(&issues_url(&base, &held, SINCE), low);
    let mut plenty = page(Vec::new());
    plenty.rate_remaining = Some(9000);
    fake.page(&issues_url(&base, &free, SINCE), plenty);

    let cursors = BTreeMap::from([
        (stream_id(&held), CURSOR.to_owned()),
        (stream_id(&free), CURSOR.to_owned()),
    ]);
    let outcome = run(
        &fake,
        &request(cursors)?,
        &config(vec![1_000_002, 1_000_001], 600, 2000),
    )?;

    assert!(
        fake.get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/repos/example-org/quiet/")),
        "the example-org repository was never read, though its installation's limit is high: {:?}",
        fake.get_log.borrow()
    );
    assert_ne!(
        cursor_of(&outcome, &stream_id(&free))?.as_deref(),
        Some(CURSOR),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// GitHub counts each resource apart (`X-RateLimit-Resource`): a low count of one resource
/// says nothing about `core`, which every REST listing is counted against. Only a low
/// `core` count holds the listings.
#[test]
fn a_low_count_of_another_resource_holds_no_rest_listing() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "example-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let mut first = page(vec![issue(1, "2026-10-25T10:00:00Z")]);
    first.rate_remaining = Some(100);
    first.rate_resource = Some("graphql".to_owned());
    first.next = Some("page-2".to_owned());
    fake.page(&issues_url(&base, &subject, SINCE), first);
    let mut second = page(Vec::new());
    second.rate_remaining = Some(1500);
    second.rate_resource = Some("core".to_owned());
    fake.page("page-2", second);

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    run(&fake, &request, &config(vec![1], 600, 2000))?;

    // The second page is asked for despite the low `graphql` count; its low `core` count
    // then holds the rest of the stream.
    assert_eq!(
        *fake.get_log.borrow(),
        vec![issues_url(&base, &subject, SINCE), "page-2".to_owned()]
    );
    Ok(())
}

#[test]
fn only_listed_installations_are_called() -> Result<()> {
    let first = repo("other-org", "memory");
    let second = repo("example-org", "example-repo");
    let unlisted = repo("unlisted-org", "private-repo");
    let fake = FakeGithub {
        repos: BTreeMap::from([
            (1_000_002, vec![first.clone()]),
            (1_000_001, vec![second.clone()]),
            (1_000_003, vec![unlisted.clone()]),
        ]),
        ..FakeGithub::default()
    };
    for subject in [&first, &second] {
        quiet(&fake, subject);
    }

    let cursors = BTreeMap::from([
        (stream_id(&first), CURSOR.to_owned()),
        (stream_id(&second), CURSOR.to_owned()),
    ]);
    let request = request(cursors)?;
    let outcome = run(
        &fake,
        &request,
        &config(vec![1_000_002, 1_000_001], 600, 2000),
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    // Only the two configured installations were asked for repositories.
    assert_eq!(
        *fake.installations_called.borrow(),
        vec![1_000_002, 1_000_001]
    );
    // The excluded organization's repository was never read.
    assert!(
        !fake
            .get_log
            .borrow()
            .iter()
            .any(|url| url.contains("unlisted-org")),
        "{:?}",
        fake.get_log.borrow()
    );
    let streams: BTreeSet<&String> = outcome.streams.keys().collect();
    assert_eq!(
        streams,
        BTreeSet::from([&stream_id(&first), &stream_id(&second)])
    );
    Ok(())
}

#[test]
fn head_url_percent_encodes_the_branch() {
    // A repository's default branch can be literally `v3.3.1+qvar`. A raw `+` in a
    // query string is read as a space, so GitHub answers the commits listing with
    // `404 Not Found` and the whole repository stream errors (observed in a real fetch,
    // 2026-10-27). The branch must be percent-encoded in the `sha` parameter.
    let subject = Repo {
        default_branch: "v3.3.1+qvar".to_owned(),
        ..repo("other-org", "coq-elpi")
    };
    let url = head_url(&api_base(), &subject);
    assert!(
        !url.contains("sha=v3.3.1+qvar"),
        "the branch's `+` must be encoded, not sent raw: {url}"
    );
    assert!(
        url.contains("v3.3.1%2Bqvar"),
        "the branch must be percent-encoded in the sha parameter: {url}"
    );
}

#[test]
fn a_default_branch_with_a_plus_still_reads_its_commits() -> Result<()> {
    let base = api_base();
    let subject = Repo {
        default_branch: "v3.3.1+qvar".to_owned(),
        ..repo("other-org", "coq-elpi")
    };
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    fake.page(&issues_url(&base, &subject, SINCE), page(Vec::new()));
    // The fake answers the encoded URL only, so a raw `+` would leave the stream errored,
    // exactly as GitHub's 404 did in a real fetch.
    let bump = json!({
        "sha": "abc1234",
        "commit": {
            "message": "Bump the qvar branch",
            "author": {"name": "Ada", "date": "2026-10-25T09:00:00Z"},
            "committer": {"date": "2026-10-25T09:00:00Z"}
        },
        "author": {"login": "ada", "id": 1}
    });
    fake.page(
        &format!("{base}/repos/other-org/coq-elpi/commits?sha=v3.3.1%2Bqvar&per_page=1"),
        page(vec![bump.clone()]),
    );
    fake.page(
            &format!(
                "{base}/repos/other-org/coq-elpi/commits?sha=abc1234&since=2026-10-01T00%3A00%3A00Z&per_page=100"
            ),
            page(vec![bump]),
        );

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        pointers(&outcome),
        BTreeSet::from(["github:other-org/coq-elpi@abc1234".to_owned()])
    );
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some("feed=2026-10-27T00:00:00Z,head=abc1234@2026-10-27T00:00:00Z")
    );
    Ok(())
}

/// A pull request opened long before the stream's cursor, whose branch was deleted since: the
/// feed lists it again, and its reviews are listed whole. Its text and the reviews submitted
/// before the cursor are named as history, which the fetch keeps only where a window delivered
/// their message before. Control: a review submitted since the cursor is not history.
#[test]
fn an_old_pull_request_the_feed_lists_again_names_its_older_messages_as_history() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    fake.page(
        &issues_url(&base, &subject, SINCE),
        page(vec![json!({
            "number": 40,
            "title": "Add the widget gear",
            "body": "the pull request body",
            "pull_request": {"url": "https://api.github.com/repos/example-org/tasks/pulls/40"},
            "user": {"login": "ada", "id": 1},
            "created_at": "2026-08-20T10:00:00Z",
            "updated_at": "2026-10-26T10:00:00Z",
            "html_url": "https://github.com/example-org/tasks/pull/40"
        })]),
    );
    fake.page(&issue_comments_url(&base, &subject, 40), page(Vec::new()));
    let review = |id: u64, login: &str, submitted: &str| {
        json!({
            "id": id,
            "body": "a review",
            "state": "COMMENTED",
            "user": {"login": login, "id": id},
            "submitted_at": submitted
        })
    };
    fake.page(
        &pull_reviews_url(&base, &subject, 40),
        page(vec![
            review(4001, "carol", "2026-08-21T10:00:00Z"),
            review(4002, "example-ci[bot]", "2026-08-22T10:00:00Z"),
            review(4003, "carol", "2026-10-26T09:00:00Z"),
        ]),
    );
    fake.page(
        &pull_review_comments_url(&base, &subject, 40),
        page(Vec::new()),
    );
    branch_at_a_merge(&fake, &base, &subject);

    let request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let item = |part: &str| format!("github:example-org/tasks#40{part}");
    assert!(
        pointers(&outcome).is_superset(&BTreeSet::from([
            item(""),
            item("/review/4001"),
            item("/review/4002"),
            item("/review/4003"),
        ])),
        "{:?}",
        pointers(&outcome)
    );
    assert_eq!(
        outcome.history,
        BTreeSet::from([item(""), item("/review/4001"), item("/review/4002")])
    );
    Ok(())
}

/// An issue opened a minute before the window end and commented on after it: the first run
/// holds its text for the next window, yet moves the cursor to the window end. The next run
/// lists the issue from there, and its text is not history, as no window delivered it. Control:
/// a pull request opened months before, which the second run lists first, and its review
/// submitted months before, are history.
#[test]
fn an_item_held_past_the_window_end_is_no_history_in_the_next_run() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let after = "2026-10-27T00:00:20Z";
    let issue = json!({
        "number": 1,
        "title": "The widget needs a gear",
        "body": "the issue body",
        "user": {"login": "ada", "id": 1},
        "created_at": "2026-10-26T23:59:00Z",
        "updated_at": after,
        "html_url": "https://github.com/example-org/tasks/issues/1"
    });
    let old = json!({
        "number": 40,
        "title": "Add the widget gear",
        "body": "the pull request body",
        "pull_request": {"url": "https://api.github.com/repos/example-org/tasks/pulls/40"},
        "user": {"login": "ada", "id": 1},
        "created_at": "2026-08-20T10:00:00Z",
        "updated_at": "2026-10-27T00:05:00Z",
        "html_url": "https://github.com/example-org/tasks/pull/40"
    });
    fake.page(
        &issues_url(&base, &subject, SINCE),
        page(vec![issue.clone()]),
    );
    fake.page(
        &issues_url(&base, &subject, WINDOW_END),
        page(vec![issue, old]),
    );
    fake.page(
        &issue_comments_url(&base, &subject, 1),
        page(vec![comment(9001, after)]),
    );
    fake.page(&issue_comments_url(&base, &subject, 40), page(Vec::new()));
    fake.page(
        &pull_reviews_url(&base, &subject, 40),
        page(vec![json!({
            "id": 4001,
            "body": "a review",
            "state": "COMMENTED",
            "user": {"login": "carol", "id": 3},
            "submitted_at": "2026-08-21T10:00:00Z"
        })]),
    );
    fake.page(
        &pull_review_comments_url(&base, &subject, 40),
        page(Vec::new()),
    );
    fake.page(&head_url(&base, &subject), page(Vec::new()));
    let item = |part: &str| format!("github:example-org/tasks#{part}");

    let first_request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
    let first = run(&fake, &first_request, &config(vec![1], 600, 2000))?;
    assert!(first.error.is_none(), "{:?}", first.error);
    assert!(
        !pointers(&first).contains(&item("1")),
        "run one holds the text: {:?}",
        pointers(&first)
    );
    assert_eq!(
        cursor_of(&first, &stream_id(&subject))?.as_deref(),
        Some(WINDOW_END)
    );

    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;
    assert!(second.error.is_none(), "{:?}", second.error);
    assert!(
        pointers(&second).contains(&item("1")),
        "{:?}",
        pointers(&second)
    );
    assert!(
        second
            .history
            .is_superset(&BTreeSet::from([item("40"), item("40/review/4001")])),
        "control: {:?}",
        second.history
    );
    assert!(!second.history.contains(&item("1")), "{:?}", second.history);
    Ok(())
}
