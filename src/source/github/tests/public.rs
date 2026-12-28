//! The `public_repositories` key: each repository it names that no installation lists is read
//! once, with the first installation's token, as an installed one is; one that GitHub does not
//! show that token is counted unread, and one it does not answer is read by the next fetch. And
//! the seed of a repository's open review requests, which lists its open pull requests oldest
//! first and from the last page down, so a pull request that closes mid-listing hides none.

use super::super::public::{open_requests_with_api, OpenRequests};
use super::super::seed_watch;
use super::fixtures::*;
use super::requests::{
    fact_head, feed, knows, labelled, owner_pull, rest_pull, tasks, watch_file, HEAD, PERSON,
};

const UPSTREAM: &str = "example-upstream/tasks";
const HIDDEN: &str = "example-upstream/hidden";

/// The installed repository, with an id.
fn installed() -> Repo {
    Repo {
        id: 1001,
        ..tasks()
    }
}

/// The public repository, as GitHub names it.
fn upstream() -> Repo {
    Repo {
        id: 2002,
        ..repo("example-upstream", "tasks")
    }
}

/// GitHub's answer to `GET /repos/<full_name>` of a public repository with `id`.
fn public(full_name: &str, id: u64) -> (u16, Value) {
    (
        200,
        json!({"id": id, "full_name": full_name, "private": false, "default_branch": "main"}),
    )
}

/// A GitHub whose installation 1 lists [`installed`], and which answers each of `public` by
/// name.
fn fake_with(public: &[(&str, (u16, Value))]) -> FakeGithub {
    FakeGithub {
        repos: BTreeMap::from([(1, vec![installed()])]),
        public: public
            .iter()
            .map(|(name, answer)| ((*name).to_owned(), answer.clone()))
            .collect(),
        ..FakeGithub::default()
    }
}

/// The configuration of installation 1 and `public`, under the rule when `ruled`.
fn listing(public: &[&str], ruled: bool) -> Result<GithubConfig> {
    let config = if ruled {
        json!({"installations": [1], "public_repositories": public,
            "person_login": PERSON, "agent_logins": ["*-agent"]})
    } else {
        json!({"installations": [1], "public_repositories": public})
    };
    parse_config(&config)
}

/// A request whose cursors name both repositories.
fn both() -> Result<TestRequest> {
    request(BTreeMap::from([
        (stream_id(&installed()), CURSOR.to_owned()),
        (stream_id(&upstream()), CURSOR.to_owned()),
    ]))
}

/// The run's warnings that name `name`.
fn naming<'a>(outcome: &'a SourceOutcome, name: &str) -> Vec<&'a str> {
    outcome
        .warnings
        .iter()
        .map(|warning| warning.message.as_str())
        .filter(|message| message.contains(name))
        .collect()
}

fn logged_lines(fake: &FakeGithub) -> Vec<String> {
    fake.logged.borrow().iter().map(Event::line).collect()
}

#[test]
fn public_repositories_name_each_repository_as_owner_and_name() -> Result<()> {
    parse_config(&json!({"public_repositories": [UPSTREAM]}))?;
    for refused in [
        "tasks",
        "example-upstream/",
        "/tasks",
        "example-upstream/tasks/extra",
        "example upstream/tasks",
    ] {
        let error = parse_config(&json!({"public_repositories": [refused]}))
            .err()
            .with_context(|| format!("{refused:?} was taken for a repository"))?;
        assert!(format!("{error:#}").contains(refused), "{error:#}");
    }
    Ok(())
}

/// A repository an installation lists is read once whatever the key calls it: by its name, in
/// another case, or by an old name GitHub still answers with its id.
#[test]
fn a_repository_both_listed_and_installed_is_read_once() -> Result<()> {
    let subject = installed();
    let fake = fake_with(&[("example-org/old-tasks", public("example-org/tasks", 1001))]);
    quiet(&fake, &subject);
    let issues = issues_url(&api_base(), &subject, SINCE);
    fake.page(&issues, page(vec![issue(1, "2026-10-26T12:00:00Z")]));
    fake.page(
        &issue_comments_url(&api_base(), &subject, 1),
        page(Vec::new()),
    );
    let config = listing(
        &[
            "example-org/tasks",
            "Example-Org/TASKS",
            "example-org/old-tasks",
        ],
        false,
    )?;
    let outcome = run(
        &fake,
        &request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?,
        &config,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.streams.keys().collect::<Vec<_>>(),
        vec!["github:example-org/tasks"]
    );
    assert_eq!(
        fake.get_log
            .borrow()
            .iter()
            .filter(|url| **url == issues)
            .count(),
        1
    );
    assert_eq!(
        *fake.public_reads.borrow(),
        vec![(1, "example-org/old-tasks".to_owned())],
        "a name an installation lists needs no read"
    );
    assert_eq!(outcome.records.len(), pointers(&outcome).len());
    Ok(())
}

#[test]
fn a_public_backlog_cannot_spend_the_installed_repositorys_rest_budget() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );

    let base = api_base();
    let busy = upstream();
    let first = issues_url(&base, &busy, SINCE);
    let mut url = first.clone();
    for number in 1..=600 {
        let updated = at(SINCE)? + chrono::TimeDelta::seconds(i64::try_from(number)?);
        let mut answer = page(vec![issue(number, &updated.to_rfc3339())]);
        let next = format!("{first}&after={number}");
        answer.next = Some(next.clone());
        fake.page(&url, answer);
        fake.page(&issue_comments_url(&base, &busy, number), page(Vec::new()));
        url = next;
    }
    fake.page(&url, page(Vec::new()));

    let request = both()?;
    let public_stream = stream_id(&busy);
    let installed_stream = stream_id(&installed());
    // Where the last run stopped does not put the public repository first.
    stopped_at_the_public_repository(&request)?;
    let outcome = run(&fake, &request, &listing(&[UPSTREAM], true)?)?;

    let saved: Value = serde_json::from_slice(&std::fs::read(request.state_dir.join(STATE_FILE))?)?;
    assert!(
        saved
            .as_object()
            .context("saved rotation state")?
            .get("first")
            .is_none(),
        "{saved}"
    );
    assert_eq!(
        fake.get_log.borrow().first(),
        Some(&issues_url(&base, &installed(), SINCE))
    );
    assert_eq!(
        cursor_of(&outcome, &installed_stream)?.as_deref(),
        Some(WINDOW_END),
        "the public backlog held the installed repository: {:?}",
        naming(&outcome, &installed_stream)
    );
    assert!(!stopped_of(&outcome, &installed_stream)?);
    assert_eq!(stop_label(&fake, &installed_stream)?, None);
    assert_eq!(labelled(&outcome, "review-request").len(), 1);
    assert!(stopped_of(&outcome, &public_stream)?);
    assert_eq!(
        stop_label(&fake, &public_stream)?,
        Some("repository-budget")
    );
    let cursor = cursor_of(&outcome, &public_stream)?.context("public stream cursor")?;
    assert!(
        cursor.starts_with("feed=") && cursor.ends_with(CURSOR),
        "{cursor}"
    );
    let paid = fake
        .get_log
        .borrow()
        .iter()
        .filter(|url| url.contains(UPSTREAM))
        .count();
    assert!(
        (1..=200).contains(&paid),
        "public repository spent {paid} REST requests"
    );
    assert!(logged_lines(&fake).iter().any(|line| {
        line.contains("facts-unread")
            && line.contains(&public_stream)
            && line.contains("rest-budget")
    }));
    assert!(!logged_lines(&fake)
        .iter()
        .any(|line| { line.contains("facts-unread") && line.contains(&installed_stream) }));
    Ok(())
}

/// Leaves the public repository as the one the last run stopped at, where the next run starts.
fn stopped_at_the_public_repository(request: &TestRequest) -> Result<()> {
    std::fs::write(
        request.state_dir.join(STATE_FILE),
        serde_json::to_vec(&json!({"first": stream_id(&upstream())}))?,
    )?;
    Ok(())
}

/// The public repository's feed lists `count` issues, each with no comment.
fn public_backlog(fake: &FakeGithub, count: u64) {
    let base = api_base();
    let subject = upstream();
    for number in 1..=count {
        fake.page(
            &issue_comments_url(&base, &subject, number),
            page(Vec::new()),
        );
    }
    let items = (1..=count)
        .map(|number| issue(number, "2026-10-25T10:00:00Z"))
        .collect();
    fake.page(&issues_url(&base, &subject, SINCE), page(items));
}

/// The run's REST requests go to the installed repository before the public one, even when the
/// last run stopped at the public one: the four requests pay for the installed repository's two
/// and leave two for the backlog. Read first, the backlog would take three.
#[test]
fn a_public_backlog_gets_the_rest_requests_the_installed_repository_leaves() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    quiet(&fake, &installed());
    public_backlog(&fake, 12);
    let request = both()?;
    stopped_at_the_public_repository(&request)?;
    let config = parse_config(&json!({
        "installations": [1],
        "public_repositories": [UPSTREAM],
        "request_budget": 4,
        "repository_request_budget": 3
    }))?;
    let outcome = run(&fake, &request, &config)?;

    assert_eq!(
        cursor_of(&outcome, &stream_id(&installed()))?.as_deref(),
        Some(WINDOW_END),
        "{:?}",
        naming(&outcome, &stream_id(&installed()))
    );
    assert!(!stopped_of(&outcome, &stream_id(&installed()))?);
    assert!(stopped_of(&outcome, &stream_id(&upstream()))?);
    assert_eq!(fake.get_log.borrow().len(), 4, "the backlog gets the rest");
    Ok(())
}

/// The run's fact queries go to the installed repository before the public one, even when the
/// last run stopped at the public one: two queries read the installed pull request and its head,
/// and the backlog's items wait. Read first, the backlog's twelve items would take both.
#[test]
fn a_public_backlog_gets_the_fact_queries_the_installed_repository_leaves() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    feed(&fake, vec![rest_pull(58)]);
    knows(
        &fake,
        58,
        owner_pull(58),
        Some(fact_head(HEAD, "COMPLETED", Some("SUCCESS"))),
    );
    public_backlog(&fake, 12);
    let request = both()?;
    stopped_at_the_public_repository(&request)?;
    let config = parse_config(&json!({
        "installations": [1],
        "public_repositories": [UPSTREAM],
        "person_login": PERSON,
        "agent_logins": ["*-agent"],
        "facts_query_budget": 2
    }))?;
    let outcome = run(&fake, &request, &config)?;

    assert_eq!(fake.fact_queries(), 2);
    assert_eq!(labelled(&outcome, "review-request").len(), 1);
    assert!(!stopped_of(&outcome, &stream_id(&installed()))?);
    let unread = |stream: &str| {
        logged_lines(&fake)
            .iter()
            .any(|line| line.contains("graphql-budget") && line.contains(stream))
    };
    assert!(!unread(&stream_id(&installed())));
    assert!(unread(&stream_id(&upstream())));
    Ok(())
}

/// A run can run out of REST requests in an installed repository and of fact queries in the public
/// one. The next run starts at the installed one: the public one is read last wherever its facts
/// stopped, so starting there would send the installed ones back to the first.
#[test]
fn a_run_starts_at_the_installed_repository_that_stopped_not_at_the_public_one() -> Result<()> {
    let later = Repo {
        id: 1002,
        ..repo("example-org", "zebra")
    };
    let mut fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    fake.repos.insert(1, vec![installed(), later.clone()]);
    for subject in [installed(), later.clone(), upstream()] {
        quiet(&fake, &subject);
    }
    let mut request = both()?;
    request.cursors.insert(stream_id(&later), CURSOR.to_owned());
    std::fs::write(
        request.state_dir.join(STATE_FILE),
        serde_json::to_vec(&json!({"first": stream_id(&later)}))?,
    )?;
    std::fs::write(
        request.state_dir.join("watch.json"),
        serde_json::to_vec(&json!({
            "version": 1,
            "items": {stream_id(&upstream()): [30]},
            "resume": [stream_id(&upstream()), 30],
        }))?,
    )?;
    run(&fake, &request, &listing(&[UPSTREAM], true)?)?;

    let base = api_base();
    let feeds: Vec<_> = [&later, &installed(), &upstream()]
        .map(|subject| issues_url(&base, subject, SINCE))
        .into();
    let read: Vec<_> = fake
        .get_log
        .borrow()
        .iter()
        .filter(|url| feeds.contains(url))
        .cloned()
        .collect();
    assert_eq!(read, feeds);
    Ok(())
}

#[test]
fn a_retry_spends_the_configured_repository_budget() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    quiet(&fake, &installed());
    quiet(&fake, &upstream());
    let public_feed = issues_url(&api_base(), &upstream(), SINCE);
    fake.unauthorized
        .borrow_mut()
        .insert(public_feed.clone(), 1);
    let request = both()?;
    let public_stream = stream_id(&upstream());
    let installed_stream = stream_id(&installed());
    // The run could pay for two requests more, so the repository's own cap is what stops it.
    let config = parse_config(&json!({
        "installations": [1],
        "public_repositories": [UPSTREAM],
        "request_budget": 6,
        "repository_request_budget": 2
    }))?;
    let outcome = run(&fake, &request, &config)?;

    let installed = installed();
    assert_eq!(
        *fake.get_log.borrow(),
        [
            issues_url(&api_base(), &installed, SINCE),
            head_url(&api_base(), &installed),
            public_feed.clone(),
            public_feed,
        ]
    );
    assert!(stopped_of(&outcome, &public_stream)?);
    assert_eq!(
        stop_label(&fake, &public_stream)?,
        Some("repository-budget")
    );
    assert!(!stopped_of(&outcome, &installed_stream)?);
    assert_eq!(
        cursor_of(&outcome, &installed_stream)?.as_deref(),
        Some(WINDOW_END),
    );
    Ok(())
}

#[test]
fn a_public_repository_is_read_with_the_first_installations_token() -> Result<()> {
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, Vec::new()), (2, vec![installed()])]),
        public: BTreeMap::from([(UPSTREAM.to_owned(), public(UPSTREAM, 2002))]),
        ..FakeGithub::default()
    };
    quiet(&fake, &installed());
    quiet(&fake, &upstream());
    let config =
        parse_config(&json!({"installations": [1, 2], "public_repositories": [UPSTREAM]}))?;
    let outcome = run(&fake, &both()?, &config)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(*fake.public_reads.borrow(), vec![(1, UPSTREAM.to_owned())]);
    assert!(cursor_of(&outcome, &stream_id(&upstream()))?.is_some());
    let upstream_reads = fake
        .reads
        .borrow()
        .iter()
        .filter(|(_, url)| url.contains(&format!("/repos/{UPSTREAM}/")))
        .cloned()
        .collect::<Vec<_>>();
    assert_ne!(upstream_reads, Vec::new());
    assert!(
        upstream_reads
            .iter()
            .all(|(installation, _)| *installation == 1),
        "{upstream_reads:?}"
    );
    Ok(())
}

/// A listed repository that GitHub answers is private, or refuses with `404` or `403`, is not
/// read: one warning says so, and its items are logged unread, beside a healthy repository.
/// GitHub answered the private one with its id, which the deployment does not exclude, so the
/// warning's own words name it; the others came with no id to check, so only the warning's
/// detail, for the job log, names them.
#[test]
fn an_unreadable_public_repository_warns_once_and_counts_as_unread() -> Result<()> {
    for (label, answer) in [
        (
            "private",
            (
                200,
                json!({"id": 3003, "full_name": HIDDEN, "private": true, "default_branch": "main"}),
            ),
        ),
        ("missing", (404, json!({"message": "Not Found"}))),
        (
            "refused",
            (
                403,
                json!({"message": "Resource not accessible by integration"}),
            ),
        ),
    ] {
        let fake = fake_with(&[(HIDDEN, answer)]);
        quiet(&fake, &installed());
        let outcome = run(
            &fake,
            &request(BTreeMap::from([(
                stream_id(&installed()),
                CURSOR.to_owned(),
            )]))?,
            &listing(&[HIDDEN], true)?,
        )?;

        let warnings = outcome
            .warnings
            .iter()
            .filter(|warning| warning.whole().contains(HIDDEN))
            .collect::<Vec<_>>();
        let [warning] = warnings.as_slice() else {
            anyhow::bail!(
                "{label}: want one warning of {HIDDEN}: {:?}",
                outcome.warnings
            );
        };
        assert!(
            warning.whole().starts_with(&format!(
                "github:{HIDDEN}: GitHub facts unread: item count unknown; reason=unreadable-repository"
            )),
            "{label}: {warning:?}"
        );
        assert_eq!(
            warning.message.contains(HIDDEN),
            label == "private",
            "{label}: {warning:?}"
        );
        assert!(
            warning.message.contains("reason=unreadable-repository"),
            "{label}: {warning:?}"
        );
        let unread = format!(
            r#"{{"event":"facts-unread","stream":"github:{HIDDEN}","reason":"unreadable-repository","count":null,"retryable":false}}"#
        );
        assert_eq!(
            logged_lines(&fake)
                .iter()
                .filter(|line| **line == unread)
                .count(),
            1,
            "{label}: {:?}",
            logged_lines(&fake)
        );
        assert!(cursor_of(&outcome, &stream_id(&installed()))?.is_some());
        assert!(!outcome.streams.contains_key(&format!("github:{HIDDEN}")));
        assert!(
            fake.get_log
                .borrow()
                .iter()
                .all(|url| !url.contains(HIDDEN)),
            "{label}: {:?}",
            fake.get_log.borrow()
        );
    }
    Ok(())
}

/// A read GitHub refuses to protect a rate limit, or fails, says nothing about the repository:
/// its items are unread this run, and its watch list waits for the next fetch. GitHub gave no
/// id to check against the excluded ones, so only the warning's detail names the repository.
#[test]
fn a_public_repository_github_does_not_answer_is_read_by_the_next_fetch() -> Result<()> {
    for (label, answer) in [
        ("throttled", (429, json!({"message": "slow down"}))),
        ("failing", (502, json!({"message": "Bad Gateway"}))),
    ] {
        let fake = fake_with(&[(UPSTREAM, answer)]);
        quiet(&fake, &installed());
        let first = both()?;
        seed_watch(
            &first.state_dir,
            &BTreeMap::from([(stream_id(&upstream()), BTreeSet::from([5]))]),
        )?;
        let outcome = run(&fake, &first, &listing(&[UPSTREAM], true)?)?;

        assert_eq!(naming(&outcome, UPSTREAM), Vec::<&str>::new(), "{label}");
        let warnings = outcome
            .warnings
            .iter()
            .filter(|warning| warning.whole().contains(UPSTREAM))
            .collect::<Vec<_>>();
        assert_eq!(warnings.len(), 1, "{label}: {warnings:?}");
        assert!(
            warnings
                .iter()
                .all(|warning| warning.message.contains("reason=unread-repository-listing")),
            "{label}: {warnings:?}"
        );
        assert!(
            logged_lines(&fake).contains(&format!(
                r#"{{"event":"facts-unread","stream":"github:{UPSTREAM}","reason":"unread-repository-listing","count":null,"retryable":false}}"#
            )),
            "{label}: {:?}",
            logged_lines(&fake)
        );
        assert_eq!(
            watch_file(&first)?.pointer("/items/github:example-upstream~1tasks"),
            Some(&json!([5])),
            "{label}"
        );
        assert!(cursor_of(&outcome, &stream_id(&installed()))?.is_some());
    }
    Ok(())
}

/// The content net applies to a public repository as to an installed one: one whose id the
/// deployment excludes is withheld, and nothing of it is read. Its List-ID is not declared, so
/// the warning's detail, which the job log carries, names it and that List-ID, and the
/// warning's own words give only its id.
#[test]
fn a_public_repository_the_deployment_excludes_by_id_is_withheld() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    quiet(&fake, &installed());
    let config = parse_config(&json!({
        "installations": [1],
        "public_repositories": [UPSTREAM],
        "exclude_repository_ids": [2002],
    }))?;
    crate::source::content_net::tests::take_logged();
    let outcome = run(&fake, &both()?, &config)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!outcome.streams.contains_key(&stream_id(&upstream())));
    assert!(fake
        .get_log
        .borrow()
        .iter()
        .all(|url| !url.contains(UPSTREAM)));
    let logged = crate::source::content_net::tests::take_logged();
    assert_eq!(
        logged.first(),
        Some(&format!(
            r#"{{"event":"withheld","reason":"private-repository-id","pointer":"{}"}}"#,
            stream_id(&upstream())
        ))
    );
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(
        outcome
            .warnings
            .iter()
            .all(|warning| !warning.message.contains("example-upstream/tasks")),
        "{:?}",
        outcome.warnings
    );
    assert!(
        outcome.warnings.iter().any(|warning| warning.message.contains("repository 2002")
            && warning.detail.as_deref().is_some_and(|detail| detail.starts_with(
                "repository 2002, which the deployment excludes by id, is example-upstream/tasks now;"
            ) && detail.contains("tasks.example-upstream.github.com"))),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// The first page of the public repository's open pull requests, oldest first.
fn open_pulls_url() -> String {
    format!(
        "{}/repos/{UPSTREAM}/pulls?state=open&sort=created&direction=asc&per_page=100",
        api_base()
    )
}

/// An open pull request whose pending review request names the person.
fn open_pull(number: u64) -> Value {
    json!({"id": 70_000 + number, "number": number, "state": "open",
        "requested_reviewers": [{"login": PERSON, "type": "User"}], "requested_teams": []})
}

/// What the seed found, or the facts it left unread, of the public repository.
fn seeded(fake: &FakeGithub) -> Result<OpenRequests> {
    open_requests_with_api(
        &listing(&[UPSTREAM], true)?,
        &[1],
        &Excluded::default(),
        UPSTREAM,
        fake,
        &mut fake.governor(600, 2000),
    )
}

/// GitHub lists open pull requests by page number. When one on a page already read closes
/// before the next page is read, each later one moves up a place, and the first of the next page
/// lands on the page already read. The seed asks for the oldest first and reads page 1, then the
/// last page down to page 2, then page 1 again, so every request still open is read: here #3,
/// which moved onto page 1 after #1 closed.
#[test]
fn seed_open_requests_lists_oldest_first_from_the_last_page_down() -> Result<()> {
    let first = open_pulls_url();
    let second = format!("{first}&page=2");
    let numbered = |items: Vec<Value>| Page {
        items,
        next: Some(second.clone()),
        last: Some(second.clone()),
        ..Page::default()
    };
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    fake.queued.borrow_mut().insert(
        first.clone(),
        vec![
            numbered(vec![open_pull(1), open_pull(2)]),
            numbered(vec![open_pull(2), open_pull(3)]),
        ],
    );
    fake.page(&second, page(vec![open_pull(4)]));

    let OpenRequests::Found { stream, numbers } = seeded(&fake)? else {
        anyhow::bail!("the seed left the requests unread");
    };
    assert_eq!(stream, "github:example-upstream/tasks");
    assert_eq!(numbers, BTreeSet::from([1, 2, 3, 4]));
    let listed = fake
        .get_log
        .borrow()
        .iter()
        .filter(|url| url.contains("/pulls?"))
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(listed, vec![first.clone(), second, first]);
    Ok(())
}

/// A pull requests listing GitHub answers `404` leaves the repository's requests unread as
/// `unreadable-repository`, and seeds nothing.
#[test]
fn seed_open_requests_of_a_listing_that_answers_404_is_unreadable() -> Result<()> {
    let fake = fake_with(&[(UPSTREAM, public(UPSTREAM, 2002))]);
    fake.page(
        &open_pulls_url(),
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );

    let OpenRequests::Unread { gap, warning } = seeded(&fake)? else {
        anyhow::bail!("the seed found requests in a listing GitHub answered 404");
    };
    assert_eq!(
        Event::FactsUnread(gap).line(),
        r#"{"event":"facts-unread","stream":"github:example-upstream/tasks","reason":"unreadable-repository","count":null,"retryable":false}"#
    );
    assert!(warning.contains("404"), "{warning}");
    Ok(())
}
