//! The `public_repositories_from_events` key: a public repository whose deliveries the GitHub
//! event store holds, because another installation of the webhook app sends them, is read from
//! the store as an installed one is, and through REST only for the objects a delivery names and
//! where the store cannot serve it. GitHub's pre-pass tells a quiet repository from one the store
//! holds nothing of, and a switch of the key either way loses nothing.

use super::*;

const UPSTREAM: &str = "github:example-upstream/tasks";
/// The id [`public_github`] gives the first public repository.
const UPSTREAM_ID: u64 = 5001;
/// The installation of the webhook app that sends the public repository's deliveries, which
/// the source does not read.
const OTHER_INSTALLATION: u64 = 77;

fn upstream() -> Repo {
    Repo {
        id: UPSTREAM_ID,
        ..repo("example-upstream", "tasks")
    }
}

fn upstream_repository() -> Value {
    json!({"id":UPSTREAM_ID, "name":"tasks", "full_name":"example-upstream/tasks",
        "default_branch":"main", "owner":{"login":"example-upstream"}})
}

/// A delivery of the public repository with GitHub's body: comment `id` on issue 7, which
/// changed at `changed` and which the store wrote at `written`.
fn upstream_comment(written: DateTime<Utc>, changed: DateTime<Utc>, id: u64) -> Value {
    upstream_issue_comment(written, changed, 7, id)
}

/// A delivery of the public repository with GitHub's body: comment `id` on issue `issue`,
/// which changed at `changed` and which the store wrote at `written`.
fn upstream_issue_comment(
    written: DateTime<Utc>,
    changed: DateTime<Utc>,
    issue: u64,
    id: u64,
) -> Value {
    delivery(
        written,
        &format!("example-upstream.tasks.issue.{issue}.comment.{id}"),
        &format!("upstream-comment-{id}"),
        "issue_comment",
        json!({"action":"created", "issue":{"number":issue}, "repository":upstream_repository(),
            "installation":{"id":OTHER_INSTALLATION}, "comment":comment(id, &stamp(changed))}),
    )
}

/// Pull requests `numbers` of the public repository on the watch list as the run starts, each
/// waiting on the person's review, as GitHub answers their facts.
fn waiting_requests(git: &FakeGithub, request: &FetchRequest, numbers: &[u64]) -> Result<()> {
    for &number in numbers {
        waiting_pull(git, "example-upstream/tasks", number);
    }
    watching(request, &json!({"version":1, "items":{UPSTREAM:numbers}}))
}

/// A delivery of the public repository that carries no body, only the listener's summary that
/// names comment `id` on issue 7.
fn upstream_summary(written: DateTime<Utc>, id: u64) -> Value {
    let summary = json!({"kind":"comment", "action":"created", "number":"7",
        "parent_kind":"issue", "repo":"example-upstream/tasks", "repository_id":UPSTREAM_ID.to_string(),
        "installation_id":OTHER_INSTALLATION.to_string(),
        "url":format!("https://github.com/example-upstream/tasks/issues/7#issuecomment-{id}")});
    json!({"subject":format!("notifications.github.example-upstream.tasks.issue.7.comment.{id}"),
        "written_at_text":written.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        "body":json!({"source":"github", "source_event_id":format!("summary-{id}"),
            "dedupe_key":format!("github.summary-{id}"), "issued_at":written.timestamp_millis(),
            "payload":summary.to_string()}).to_string()})
}

/// A GitHub whose installation 1 lists nothing and which shows the public repository, a
/// request whose cursor for it is `cursor`, and a configuration that reads it, from the store
/// when `served`.
fn served(
    now: DateTime<Utc>,
    cursor: DateTime<Utc>,
    from_store: bool,
) -> Result<(TestRequest, FakeGithub, GithubConfig)> {
    let git = public_github(&[&upstream()]);
    let mut request = request(BTreeMap::from([(UPSTREAM.to_owned(), stamp(cursor))]))?;
    request.window_end = now;
    let mut config = reading_public(config(vec![1], 600, 0), &[&upstream()])?;
    if from_store {
        config
            .public_repositories_from_events
            .clone_from(&config.public_repositories);
    }
    Ok((request, git, config))
}

/// The REST reads of the public repository's issue 7 as GitHub answers them: the issues feed
/// since each of `since` lists the issue, changed at `changed`, and its comments are `comments`.
fn rest_issue(
    git: &FakeGithub,
    since: &[DateTime<Utc>],
    changed: DateTime<Utc>,
    comments: Vec<Value>,
) {
    let base = api_base();
    for since in since {
        git.page(
            &issues_url(&base, &upstream(), &stamp(*since)),
            page(vec![issue(7, &stamp(changed))]),
        );
    }
    git.page(&issue_comments_url(&base, &upstream(), 7), page(comments));
    git.page(&head_url(&base, &upstream()), page(Vec::new()));
}

fn comment_url(id: u64) -> String {
    format!(
        "{}/repos/example-upstream/tasks/issues/comments/{id}",
        api_base()
    )
}

/// The record of `pointer` in `outcome`, as JSON.
fn record_of(outcome: &SourceOutcome, pointer: &str) -> Result<Value> {
    let record = outcome
        .records
        .iter()
        .find(|record| record.pointer == pointer)
        .with_context(|| format!("no record {pointer}"))?;
    Ok(serde_json::to_value(record)?)
}

/// A new comment arrives from the store, and the only REST read is of the object its
/// delivery names, since the delivery carries no body.
#[test]
fn a_served_repository_reads_a_new_comment_from_the_store() -> Result<()> {
    scenario(
        "served::a_served_repository_reads_a_new_comment_from_the_store",
        |now| {
            (
                live(now),
                vec![upstream_summary(now - TimeDelta::minutes(2), 8)],
            )
        },
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(5), true)?;
            git.page(
                &comment_url(8),
                page(vec![comment(8, &stamp(now - TimeDelta::minutes(3)))]),
            );
            git.changed(&upstream(), &stamp(now - TimeDelta::minutes(3)));
            let read = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(*git.get_log.borrow(), [comment_url(8)]);
            assert!(rest_feeds(&git)?.is_empty(), "{:?}", rest_feeds(&git)?);
            assert_eq!(cursor_of(&read, UPSTREAM)?, Some(stamp(live(now))));
            Ok(())
        },
    )?;
    Ok(())
}

/// Without the key the public repository is read as before: through its REST feed, whatever
/// the store holds of it.
#[test]
fn a_public_repository_without_the_key_reads_its_rest_feed() -> Result<()> {
    scenario(
        "served::a_public_repository_without_the_key_reads_its_rest_feed",
        |now| {
            (
                live(now),
                vec![upstream_summary(now - TimeDelta::minutes(2), 8)],
            )
        },
        |now| {
            let cursor = now - TimeDelta::minutes(5);
            let (request, git, config) = served(now, cursor, false)?;
            let changed = now - TimeDelta::minutes(3);
            rest_issue(&git, &[cursor], changed, vec![comment(8, &stamp(changed))]);
            let read = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{UPSTREAM}#7"), format!("{UPSTREAM}#7/comment/8")])
            );
            assert!(git.get_log.borrow().contains(&issues_url(
                &api_base(),
                &upstream(),
                &stamp(cursor)
            )));
            assert!(!git.get_log.borrow().contains(&comment_url(8)));
            Ok(())
        },
    )?;
    Ok(())
}

/// Which lane queries a run sends: one of the public repository alone when the key names it,
/// and none that names it without the key or while the deployment excludes it by id.
#[test]
fn only_a_served_repository_is_asked_of_the_store_and_by_itself() -> Result<()> {
    let now = Utc::now()
        .with_nanosecond(0)
        .context("rounding the test clock")?;
    let lane_reads = |from_store: bool, excluded: bool| -> Result<Vec<LaneRead>> {
        let (request, git, mut config) = served(now, now - TimeDelta::minutes(5), from_store)?;
        if excluded {
            config.exclude_repository_ids = vec![UPSTREAM_ID];
        }
        // GitHub shows no change since an hour ago, so nothing is read through REST.
        git.changed(&upstream(), &stamp(now - TimeDelta::hours(1)));
        git.page(
            &issues_url(
                &api_base(),
                &upstream(),
                &stamp(now - TimeDelta::minutes(5)),
            ),
            page(Vec::new()),
        );
        git.page(&head_url(&api_base(), &upstream()), page(Vec::new()));
        let lane = RecordingLane {
            to: now,
            reads: std::cell::RefCell::new(Vec::new()),
        };
        let read = run_reading(&git, &request, &config, &lane)?;
        assert_eq!(
            read.streams.contains_key(UPSTREAM),
            !excluded,
            "{:?}",
            read.streams.keys()
        );
        let reads = lane.reads.borrow().clone();
        Ok(reads)
    };
    let names_upstream = |reads: &[LaneRead]| {
        reads.iter().any(|(_, _, scopes)| {
            scopes
                .iter()
                .any(|scope| scope.starts_with("example-upstream"))
        })
    };
    let served = lane_reads(true, false)?;
    let watermark = now - TimeDelta::minutes(5);
    assert!(
        served.contains(&(
            watermark - OVERLAP,
            now,
            BTreeSet::from(["example-upstream.tasks".to_owned()])
        )),
        "{served:?}"
    );
    assert!(!names_upstream(&lane_reads(false, false)?));
    assert!(!names_upstream(&lane_reads(true, true)?));
    Ok(())
}

/// The first run after the key is set reads the store from the REST cursor on: a comment the
/// REST feed stored is not stored again, and one written since arrives.
#[test]
fn turning_the_key_on_reads_on_from_the_rest_cursor() -> Result<()> {
    scenario(
        "served::turning_the_key_on_reads_on_from_the_rest_cursor",
        |now| {
            let stored = now - TimeDelta::minutes(9);
            let new = now - TimeDelta::minutes(3);
            (
                live(now),
                vec![
                    upstream_comment(stored, stored - TimeDelta::seconds(5), 8),
                    upstream_comment(new, new - TimeDelta::seconds(5), 9),
                ],
            )
        },
        |now| {
            let start = now - TimeDelta::minutes(20);
            let (mut request, git, config) = served(now, start, false)?;
            request.window_end = now - TimeDelta::minutes(6);
            let changed = now - TimeDelta::minutes(9) - TimeDelta::seconds(5);
            rest_issue(&git, &[start], changed, vec![comment(8, &stamp(changed))]);
            let first = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&first),
                BTreeSet::from([format!("{UPSTREAM}#7"), format!("{UPSTREAM}#7/comment/8")])
            );
            let rest_reads = git.get_log.borrow().len();

            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let from_store = GithubConfig {
                public_repositories_from_events: config.public_repositories.clone(),
                ..config
            };
            git.changed(
                &upstream(),
                &stamp(now - TimeDelta::minutes(3) - TimeDelta::seconds(5)),
            );
            let second = run(&git, &next, &from_store)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/9")])
            );
            assert_eq!(
                git.get_log.borrow().len(),
                rest_reads,
                "{:?}",
                git.get_log.borrow()
            );
            assert!(rest_feeds(&git)?.is_empty(), "{:?}", rest_feeds(&git)?);
            Ok(())
        },
    )?;
    Ok(())
}

/// The first run after the key is taken out reads the REST feed from ten minutes before where
/// the store's read would have resumed: a comment that changed before the store's last run
/// ended, and whose delivery the store wrote after it, is read, and a comment the store's run
/// stored comes again as the same version, which the fetch index takes as delivered again.
#[test]
fn turning_the_key_off_reads_what_the_store_wrote_late() -> Result<()> {
    scenario(
        "served::turning_the_key_off_reads_what_the_store_wrote_late",
        |now| {
            let on_time = now - TimeDelta::minutes(8);
            (
                live(now),
                vec![
                    upstream_comment(on_time, on_time - TimeDelta::seconds(5), 8),
                    // Changed before comment 8, and written after the first run's window.
                    upstream_comment(now - TimeDelta::minutes(4), now - TimeDelta::minutes(9), 9),
                ],
            )
        },
        |now| {
            let (mut request, git, from_store) = served(now, now - TimeDelta::minutes(20), true)?;
            let end = now - TimeDelta::minutes(5);
            request.window_end = end;
            let newest = now - TimeDelta::minutes(8) - TimeDelta::seconds(5);
            git.changed(&upstream(), &stamp(newest));
            let first = run(&git, &request, &from_store)?;
            assert_eq!(
                pointers(&first),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(cursor_of(&first, UPSTREAM)?, Some(stamp(end)));
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );

            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let config = GithubConfig {
                public_repositories_from_events: Vec::new(),
                ..from_store
            };
            rest_issue(
                &git,
                &[end - OVERLAP],
                newest,
                vec![
                    comment(9, &stamp(now - TimeDelta::minutes(9))),
                    comment(8, &stamp(newest)),
                ],
            );
            // Since the first run's end GitHub lists no issue: issue 7 last changed before it.
            git.page(
                &issues_url(&api_base(), &upstream(), &stamp(end)),
                page(Vec::new()),
            );
            let second = run(&git, &next, &config)?;
            let comment_8 = format!("{UPSTREAM}#7/comment/8");
            assert!(
                pointers(&second).contains(&format!("{UPSTREAM}#7/comment/9")),
                "{:?}",
                pointers(&second)
            );
            assert_eq!(
                record_of(&second, &comment_8)?,
                record_of(&first, &comment_8)?
            );
            assert!(git.get_log.borrow().contains(&issues_url(
                &api_base(),
                &upstream(),
                &stamp(end - OVERLAP)
            )));
            assert!(!stopped_of(&second, UPSTREAM)?, "the second run stopped");
            assert_eq!(cursor_of(&second, UPSTREAM)?, Some(stamp(now)));
            Ok(())
        },
    )?;
    Ok(())
}

/// When GitHub shows a change and the store holds no delivery of the repository, the run reads
/// it through REST, says why and warns; when GitHub shows none, the run reads nothing.
#[test]
fn a_served_repository_the_store_holds_nothing_of_is_read_through_rest() -> Result<()> {
    scenario(
        "served::a_served_repository_the_store_holds_nothing_of_is_read_through_rest",
        |now| (live(now), Vec::new()),
        |now| {
            let cursor = now - TimeDelta::minutes(5);
            let (request, git, config) = served(now, cursor, true)?;
            git.changed(&upstream(), &stamp(now - TimeDelta::hours(1)));
            let quiet = run(&git, &request, &config)?;
            assert!(quiet.records.is_empty());
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );
            assert_eq!(rest_feeds(&git)?, Vec::<Value>::new());

            let (request, git, config) = served(now, cursor, true)?;
            let changed = now - TimeDelta::minutes(3);
            git.changed(&upstream(), &stamp(changed));
            rest_issue(&git, &[cursor], changed, vec![comment(8, &stamp(changed))]);
            let read = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{UPSTREAM}#7"), format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(
                rest_feeds(&git)?,
                [json!({"event":"rest-feed", "stream":UPSTREAM, "why":"store-silent"})]
            );
            let warned = read.warnings.iter().any(|warning| {
                warning.stream.as_deref() == Some(UPSTREAM)
                    && warning.message.contains("public_repositories_from_events")
            });
            assert!(warned, "{:?}", read.warnings);
            Ok(())
        },
    )?;
    Ok(())
}

/// A store that stops receiving the repository part way through a window serves the stream
/// only to its last delivery, so the next run, which finds the store silent, reads the REST
/// feed from there and loses no comment of the time between.
#[test]
fn a_store_that_stops_mid_window_serves_only_to_its_last_delivery() -> Result<()> {
    scenario(
        "served::a_store_that_stops_mid_window_serves_only_to_its_last_delivery",
        |now| {
            let last = now - TimeDelta::minutes(13);
            (
                live(now),
                vec![upstream_comment(last, last - TimeDelta::seconds(5), 8)],
            )
        },
        |now| {
            let last = now - TimeDelta::minutes(13);
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(25), true)?;
            request.window_end = now - TimeDelta::minutes(10);
            let newest = now - TimeDelta::minutes(9);
            git.changed(&upstream(), &stamp(newest));
            let first = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&first),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(cursor_of(&first, UPSTREAM)?, Some(stamp(last)));

            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            rest_issue(
                &git,
                &[last, now - TimeDelta::minutes(10)],
                newest,
                vec![
                    comment(8, &stamp(last - TimeDelta::seconds(5))),
                    comment(9, &stamp(now - TimeDelta::minutes(11))),
                    comment(10, &stamp(newest)),
                ],
            );
            let second = run(&git, &next, &config)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([
                    format!("{UPSTREAM}#7"),
                    format!("{UPSTREAM}#7/comment/9"),
                    format!("{UPSTREAM}#7/comment/10"),
                ])
            );
            assert_eq!(
                rest_feeds(&git)?,
                [json!({"event":"rest-feed", "stream":UPSTREAM, "why":"store-silent"})]
            );
            assert!(!stopped_of(&second, UPSTREAM)?, "the second run stopped");
            assert_eq!(cursor_of(&second, UPSTREAM)?, Some(stamp(now)));
            Ok(())
        },
    )?;
    Ok(())
}

/// Under the eligibility rule a served repository's watched items are read on every run, as a
/// public repository's are, not only when a delivery concerns them.
#[test]
fn a_served_repository_reads_its_whole_watch_list() -> Result<()> {
    scenario(
        "served::a_served_repository_reads_its_whole_watch_list",
        |now| {
            let written = now - TimeDelta::minutes(2);
            (
                live(now),
                vec![upstream_comment(
                    written,
                    written - TimeDelta::seconds(5),
                    8,
                )],
            )
        },
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(5), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                ..config
            };
            watching(&request, &json!({"version":1, "items":{UPSTREAM:[58]}}))?;
            git.changed(
                &upstream(),
                &stamp(now - TimeDelta::minutes(2) - TimeDelta::seconds(5)),
            );
            run(&git, &request, &config)?;
            assert_eq!(item_reads(&git, "tasks", 7), 1, "the item a delivery names");
            assert_eq!(
                item_reads(&git, "tasks", 58),
                1,
                "a watched item no delivery names"
            );
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// The key names only repositories `public_repositories` names, in any case.
#[test]
fn the_key_names_only_public_repositories() -> Result<()> {
    parse_config(&json!({"public_repositories":["example-upstream/tasks"],
        "public_repositories_from_events":["Example-Upstream/Tasks"]}))?;
    let error = parse_config(&json!({"public_repositories":["example-upstream/tasks"],
        "public_repositories_from_events":["example-upstream/other"]}))
    .err()
    .context("a repository public_repositories does not name was taken")?;
    assert!(
        format!("{error:#}").contains("example-upstream/other"),
        "{error:#}"
    );
    let error = parse_config(&json!({"public_repositories_from_events":["tasks"]}))
        .err()
        .context("a name that is not owner/name was taken")?;
    let error = format!("{error:#}");
    assert!(
        error.contains("\"tasks\"") && error.contains("public_repositories_from_events"),
        "{error}"
    );
    Ok(())
}

/// A delivery of comment `id` on issue 7 of the public repository, `action` (`created` or
/// `edited`), with GitHub's body, which the comment changed at `changed` and the store wrote
/// at `written`.
fn upstream_comment_action(
    written: DateTime<Utc>,
    changed: DateTime<Utc>,
    id: u64,
    action: &str,
) -> Value {
    delivery(
        written,
        &format!("example-upstream.tasks.issue.7.comment.{id}"),
        &format!("upstream-{action}-{id}"),
        "issue_comment",
        json!({"action":action, "issue":{"number":7}, "repository":upstream_repository(),
            "installation":{"id":OTHER_INSTALLATION}, "comment":comment(id, &stamp(changed))}),
    )
}

/// GitHub's pre-pass shows a served repository quiet when no issue or pull request changed
/// since its cursor, and an edit of a comment changes no issue. The run still reads the
/// deliveries the store wrote since its last read, so the edited comment is stored.
#[test]
fn a_served_repository_github_shows_quiet_still_reads_its_new_deliveries() -> Result<()> {
    scenario(
        "served::a_served_repository_github_shows_quiet_still_reads_its_new_deliveries",
        |now| {
            let written = now - TimeDelta::minutes(3);
            (
                live(now),
                vec![upstream_comment_action(
                    written,
                    written - TimeDelta::seconds(5),
                    8,
                    "edited",
                )],
            )
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(20), true)?;
            let end = now - TimeDelta::minutes(6);
            request.window_end = end;
            git.changed(&upstream(), &stamp(now - TimeDelta::hours(1)));
            let first = run(&git, &request, &config)?;
            assert!(first.records.is_empty(), "{:?}", pointers(&first));
            assert_eq!(cursor_of(&first, UPSTREAM)?, Some(stamp(end)));

            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert!(!stopped_of(&second, UPSTREAM)?, "the second run stopped");
            assert_eq!(cursor_of(&second, UPSTREAM)?, Some(stamp(live(now))));
            Ok(())
        },
    )?;
    Ok(())
}

/// The rest of a served repository's watch list goes round the runs, as a REST read's does:
/// what one run's fact budget does not reach waits for a later run, and the stream says it
/// stopped short. It does not hold the window of deliveries, whose own items' facts the run
/// reads first.
#[test]
fn a_watch_list_past_the_fact_budget_does_not_hold_the_deliveries() -> Result<()> {
    scenario(
        "served::a_watch_list_past_the_fact_budget_does_not_hold_the_deliveries",
        |now| {
            let written = now - TimeDelta::minutes(2);
            (
                live(now),
                vec![upstream_comment(
                    written,
                    written - TimeDelta::seconds(5),
                    8,
                )],
            )
        },
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(5), true)?;
            // One query asks about ten items: the delivery's issue and ten watched items need
            // two, and the budget pays for one.
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 1,
                ..config
            };
            let watched: Vec<u64> = (51..=61).collect();
            watching(&request, &json!({"version":1, "items":{UPSTREAM:watched}}))?;
            git.changed(
                &upstream(),
                &stamp(now - TimeDelta::minutes(2) - TimeDelta::seconds(5)),
            );
            let read = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(cursor_of(&read, UPSTREAM)?, Some(stamp(live(now))));
            assert!(stopped_of(&read, UPSTREAM)?, "the watch list was all read");
            assert_eq!(
                item_reads(&git, "tasks", 7),
                1,
                "the item the delivery names"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// With one fact query a run, the item a delivery names and nine watched requests share that
/// query: every watched request is read beside the one issue each fetch's delivery names, and
/// the delivery's cursor moves on every fetch.
#[test]
fn one_fact_query_reads_the_watch_list_beside_each_fetchs_delivery() -> Result<()> {
    scenario(
        "served::one_fact_query_reads_the_watch_list_beside_each_fetchs_delivery",
        |now| {
            let rows = (0..3)
                .map(|fetch| {
                    let written = now - TimeDelta::minutes(9 - 3 * fetch);
                    let issue = 7 + u64::try_from(fetch).unwrap_or_default();
                    upstream_issue_comment(written, written - TimeDelta::seconds(5), issue, issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 1,
                ..config
            };
            let watched: Vec<u64> = (51..=59).collect();
            waiting_requests(&git, &request, &watched)?;
            for fetch in 0..3 {
                let written = now - TimeDelta::minutes(9 - 3 * fetch);
                let issue = 7 + u64::try_from(fetch)?;
                let end = written + TimeDelta::minutes(1);
                git.changed(&upstream(), &stamp(written - TimeDelta::seconds(5)));
                request.window_end = end;
                let read = run(&git, &request, &config)?;
                assert!(!stopped_of(&read, UPSTREAM)?, "fetch {fetch} stopped");
                assert_eq!(cursor_of(&read, UPSTREAM)?, Some(stamp(end)), "{fetch}");
                assert!(
                    pointers(&read).contains(&format!("{UPSTREAM}#{issue}/comment/{issue}")),
                    "{fetch}: {:?}",
                    pointers(&read)
                );
                request = next_request(&request, &read)?;
            }
            for number in watched {
                assert!(item_reads(&git, "tasks", number) >= 1, "#{number}");
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// Deliveries that name more items than the fact budget covers leave one of its queries to
/// the watch list: the watched requests are read on every fetch, and the delivery items the
/// budget did not reach wait on the watch list, which the next fetch reads after the items
/// of what the store wrote since.
#[test]
fn deliveries_past_the_fact_budget_leave_a_query_to_the_watch_list() -> Result<()> {
    let written = |now: DateTime<Utc>, issue: u64| {
        let (base, first) = if issue <= 125 {
            (now - TimeDelta::minutes(9), 100)
        } else {
            (now - TimeDelta::minutes(5), 125)
        };
        base + TimeDelta::seconds(i64::try_from(issue - first).unwrap_or_default())
    };
    scenario(
        "served::deliveries_past_the_fact_budget_leave_a_query_to_the_watch_list",
        |now| {
            let rows = (101..=130)
                .map(|issue| {
                    let at = written(now, issue);
                    upstream_issue_comment(at, at - TimeDelta::seconds(5), issue, 1000 + issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 2,
                ..config
            };
            let watched: Vec<u64> = (51..=53).collect();
            waiting_requests(&git, &request, &watched)?;
            request.window_end = now - TimeDelta::minutes(7);
            git.changed(
                &upstream(),
                &stamp(written(now, 125) - TimeDelta::seconds(5)),
            );
            let first = run(&git, &request, &config)?;
            assert!(
                stopped_of(&first, UPSTREAM)?,
                "the deliveries' facts were all read"
            );
            for &number in &watched {
                assert_eq!(item_reads(&git, "tasks", number), 1, "#{number}");
            }
            assert_eq!(item_reads(&git, "tasks", 125), 0, "#125");

            let mut next = next_request(&request, &first)?;
            next.window_end = now - TimeDelta::minutes(3);
            git.changed(
                &upstream(),
                &stamp(written(now, 130) - TimeDelta::seconds(5)),
            );
            run(&git, &next, &config)?;
            for &number in &watched {
                assert_eq!(item_reads(&git, "tasks", number), 2, "#{number}");
            }
            for number in 101..=130 {
                assert!(item_reads(&git, "tasks", number) >= 1, "#{number}");
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// Deliveries that name more items than the fact budget covers do not hold the window, as a
/// REST window's items do not: the run stores the window's records and moves its cursor, and
/// the items the budget did not reach wait on the watch list, which a later fetch reads after
/// its deliveries' items. A window that would otherwise grow by a delivery each fetch so ends,
/// and loses no message.
#[test]
fn deliveries_past_the_fact_budget_move_the_cursor_and_wait_on_the_watch_list() -> Result<()> {
    scenario(
        "served::deliveries_past_the_fact_budget_move_the_cursor_and_wait_on_the_watch_list",
        |now| {
            let rows = (101..=128)
                .map(|issue| {
                    let at = grown_written(now, issue);
                    upstream_issue_comment(at, at - TimeDelta::seconds(5), issue, 1000 + issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 2,
                ..config
            };
            for number in [101, 125] {
                waiting_pull(&git, "example-upstream/tasks", number);
            }
            let grown = fetch_grown(now, &git, request, &config, UPSTREAM, |newest| {
                let changed = grown_written(now, newest) - TimeDelta::seconds(5);
                git.changed(&upstream(), &stamp(changed));
            })?;
            assert_grown_finished(now, &git, "example-upstream/tasks", &grown);
            Ok(())
        },
    )?;
    Ok(())
}

/// A window dropped because a delivery's object changed after its end is read again by the
/// next fetch, and gives the watch list back what its read took off it. Issue 111, assigned
/// to the person, waits on the watch list when the first fetch's budget does not reach it; the
/// second fetch reads it, which takes it off the watch list, but drops its window for a comment
/// changed after that window's end; the third fetch reads the issue again and stores its
/// assignment.
#[test]
fn a_dropped_window_gives_back_the_watched_items_its_read_let_go() -> Result<()> {
    let written = |now: DateTime<Utc>, issue: u64| {
        if issue == 120 {
            now - TimeDelta::seconds(310)
        } else {
            now - TimeDelta::minutes(9)
                + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
        }
    };
    scenario(
        "served::a_dropped_window_gives_back_the_watched_items_its_read_let_go",
        |now| {
            let mut rows: Vec<Value> = (101..=111)
                .map(|issue| {
                    let at = written(now, issue);
                    upstream_issue_comment(at, at - TimeDelta::seconds(5), issue, 1000 + issue)
                })
                .collect();
            // Written before the second fetch's end, of a comment changed after it.
            let late = now - TimeDelta::seconds(290);
            rows.push(upstream_issue_comment(written(now, 120), late, 120, 1120));
            (live(now), rows)
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 1,
                ..config
            };
            assigned_issue(&git, "example-upstream/tasks", 111);
            let assigned = format!("{UPSTREAM}#111/assigned/");
            let fetches = [
                (
                    111,
                    now - TimeDelta::minutes(7),
                    now - TimeDelta::minutes(7),
                    0,
                ),
                (
                    120,
                    now - TimeDelta::minutes(5),
                    now - TimeDelta::minutes(7),
                    1,
                ),
                (
                    120,
                    now - TimeDelta::seconds(100),
                    now - TimeDelta::seconds(100),
                    2,
                ),
            ];
            let mut stored = BTreeSet::new();
            for (fetch, (newest, end, cursor, reads)) in fetches.into_iter().enumerate() {
                git.changed(
                    &upstream(),
                    &stamp(written(now, newest) - TimeDelta::seconds(5)),
                );
                request.window_end = end;
                let read = run(&git, &request, &config)?;
                let cursor_after = Some(stamp(cursor));
                assert_eq!(
                    cursor_of(&read, UPSTREAM)?,
                    cursor_after,
                    "fetch {fetch}'s cursor"
                );
                let read_111 = item_reads(&git, "tasks", 111);
                assert_eq!(read_111, reads, "#111's fact reads by fetch {fetch}");
                stored.extend(pointers(&read));
                request = next_request(&request, &read)?;
            }
            assert!(
                stored.contains(&format!("{UPSTREAM}#120/comment/1120")),
                "{stored:?}"
            );
            assert!(
                stored.iter().any(|pointer| pointer.starts_with(&assigned)),
                "no assignment of #111 was stored: {stored:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A served repository reads its marked items from the watch list, so a mark keeps the item's
/// watch entry, even after a run that let the entry go and then could not save its state. Issue
/// 111, assigned to the person, is marked when the first fetch's budget does not reach it; the
/// second fetch reads it in full, which keeps the mark with that fetch's cursor. The third
/// fetch, handed that cursor, drops the mark and the issue's watch entry, and saves the watch
/// list, but the state file can no longer be written: the file keeps the mark, and the stream
/// ends with a moved cursor all the same. The fourth fetch, handed that cursor, cannot know that
/// the second fetch's window was stored, so it reads the issue again. No delivery of a later
/// window names the issue, the ten minutes a window reads again before its cursor included.
/// Pull request 112, which waits on the person's review, stays on the watch list, so that the
/// third fetch sends a fact query.
#[test]
fn a_mark_a_failed_state_save_leaves_keeps_its_watch_entry() -> Result<()> {
    use super::super::requests::watch_file;
    let written = |now: DateTime<Utc>, issue: u64| {
        now - TimeDelta::minutes(40)
            + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
    };
    scenario(
        "served::a_mark_a_failed_state_save_leaves_keeps_its_watch_entry",
        |now| {
            let rows = (101..=111)
                .map(|issue| {
                    let at = written(now, issue);
                    upstream_issue_comment(at, at - TimeDelta::seconds(5), issue, 1000 + issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(45), true)?;
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 1,
                ..config
            };
            assigned_issue(&git, "example-upstream/tasks", 111);
            waiting_requests(&git, &request, &[112])?;
            let watched = |request: &TestRequest| -> Result<Vec<u64>> {
                Ok(watch_file(request)?
                    .pointer("/items/github:example-upstream~1tasks")
                    .and_then(Value::as_array)
                    .map_or_default(|numbers| numbers.iter().filter_map(Value::as_u64).collect()))
            };
            let newest = stamp(written(now, 111) - TimeDelta::seconds(5));
            let fetch = |request: &TestRequest| {
                git.changed(&upstream(), &newest);
                run(&git, request, &config)
            };

            request.window_end = now - TimeDelta::minutes(25);
            let first = fetch(&request)?;
            assert_eq!(item_reads(&git, "tasks", 111), 0, "the first fetch's reads");

            let mut second_request = next_request(&request, &first)?;
            second_request.window_end = now - TimeDelta::minutes(15);
            let second = fetch(&second_request)?;
            assert_eq!(
                cursor_of(&second, UPSTREAM)?,
                Some(stamp(second_request.window_end)),
                "the second fetch's cursor"
            );
            assert_eq!(
                (item_reads(&git, "tasks", 111), watched(&second_request)?),
                (1, vec![111, 112]),
                "the second fetch's reads of #111, and the watch list it saved"
            );

            let mut third_request = next_request(&second_request, &second)?;
            third_request.window_end = now - TimeDelta::minutes(5);
            let state_file = request.state_dir.join(STATE_FILE);
            let state = std::fs::read(&state_file)?;
            git.unwritable_at_fact_query
                .replace(Some(state_file.clone()));
            let third = fetch(&third_request)?;
            assert!(third.error.is_some(), "the third fetch saved its state");
            assert_eq!(
                cursor_of(&third, UPSTREAM)?,
                Some(stamp(third_request.window_end)),
                "the third fetch's cursor: {:?}",
                third.warnings
            );
            assert_eq!(
                (item_reads(&git, "tasks", 111), watched(&third_request)?),
                (1, vec![112]),
                "the third fetch's reads of #111, and the watch list it saved"
            );
            // The save failed, and the file is as the second fetch left it.
            std::fs::remove_dir(&state_file)?;
            std::fs::write(&state_file, state)?;

            let mut fourth_request = next_request(&third_request, &third)?;
            fourth_request.window_end = now - TimeDelta::seconds(100);
            fetch(&fourth_request)?;
            assert_eq!(
                (item_reads(&git, "tasks", 111), watched(&fourth_request)?),
                (2, vec![111, 112]),
                "the fourth fetch's reads of #111, and the watch list it saved"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A served repository's pull request whose check contexts go on past a page the fact budget
/// cannot pay for stays on the watch list, and the next fetch reads it again.
#[test]
fn a_context_page_past_the_fact_budget_is_read_by_a_later_fetch() -> Result<()> {
    use super::super::requests::{changed, fact_head, owner_pull, watch_file, HEAD};
    scenario(
        "served::a_context_page_past_the_fact_budget_is_read_by_a_later_fetch",
        |now| {
            let written = now - TimeDelta::minutes(9);
            (
                live(now),
                vec![upstream_comment(
                    written,
                    written - TimeDelta::seconds(5),
                    8,
                )],
            )
        },
        |now| {
            let (mut request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
            // The item query and the head query take the budget; the head's second page of
            // check contexts would need a third query.
            let config = GithubConfig {
                person_login: Some(PERSON_LOGIN.to_owned()),
                facts_query_budget: 2,
                ..config
            };
            let key = "example-upstream/tasks#51".to_owned();
            git.items.borrow_mut().insert(key.clone(), owner_pull(51));
            let head = changed(
                fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
                "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo",
                json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"}),
            )?;
            git.heads.borrow_mut().insert(key, head);
            watching(&request, &json!({"version":1, "items":{UPSTREAM:[51]}}))?;
            git.changed(
                &upstream(),
                &stamp(now - TimeDelta::minutes(9) - TimeDelta::seconds(5)),
            );
            request.window_end = now - TimeDelta::minutes(7);
            let first = run(&git, &request, &config)?;
            let unread = first.warnings.iter().any(|warning| {
                warning.stream.as_deref() == Some(UPSTREAM)
                    && warning.message.contains("reason=graphql-budget")
            });
            assert!(unread, "{:?}", first.warnings);
            assert_eq!(
                watch_file(&request)?.pointer("/items/github:example-upstream~1tasks"),
                Some(&json!([51])),
                "the watch list let the pull request go"
            );
            let mut next = next_request(&request, &first)?;
            next.window_end = now - TimeDelta::minutes(5);
            run(&git, &next, &config)?;
            assert_eq!(
                item_reads(&git, "tasks", 51),
                2,
                "a later fetch read it again"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// How many head queries asked GitHub for pull request `number` of repository `name`.
pub(super) fn head_reads(git: &FakeGithub, name: &str, number: u64) -> usize {
    git.graphql_log
        .borrow()
        .iter()
        .filter(|request| {
            request["query"]
                .as_str()
                .is_some_and(|query| query.contains("mergeStateStatus"))
                && request.pointer("/variables/n").and_then(Value::as_str) == Some(name)
                && request["variables"].as_object().is_some_and(|variables| {
                    variables
                        .iter()
                        .any(|(key, value)| key.starts_with('i') && value.as_u64() == Some(number))
                })
        })
        .count()
}

/// Four fetches of a served repository whose watch list holds pull requests `numbers`, each
/// waiting on the person alone as code owner, with a fact budget of three queries a fetch.
/// Each head's check contexts go on to a second page when `paged`. Answers `seen` of GitHub
/// after each fetch.
fn four_fetches_of_watched_heads<T>(
    now: DateTime<Utc>,
    numbers: &[u64],
    paged: bool,
    seen: impl Fn(&FakeGithub) -> T,
) -> Result<Vec<T>> {
    use super::super::requests::{changed, fact_head, owner_pull, HEAD};
    let (mut request, git, config) = served(now, now - TimeDelta::minutes(12), true)?;
    let config = GithubConfig {
        person_login: Some(PERSON_LOGIN.to_owned()),
        facts_query_budget: 3,
        ..config
    };
    for &number in numbers {
        let key = format!("example-upstream/tasks#{number}");
        git.items
            .borrow_mut()
            .insert(key.clone(), owner_pull(number));
        let mut head = fact_head(HEAD, "COMPLETED", Some("SUCCESS"));
        if paged {
            head = changed(
                head,
                "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo",
                json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"}),
            )?;
            git.context_pages
                .borrow_mut()
                .insert(format!("{key}@page-2"), super::context_page(2, false));
        }
        git.heads.borrow_mut().insert(key, head);
    }
    watching(&request, &json!({"version":1, "items":{UPSTREAM: numbers}}))?;
    let ends = [
        now - TimeDelta::minutes(7),
        now - TimeDelta::minutes(5),
        now - TimeDelta::minutes(3),
        now - TimeDelta::seconds(100),
    ];
    let mut after = Vec::new();
    for end in ends {
        git.changed(
            &upstream(),
            &stamp(now - TimeDelta::minutes(9) - TimeDelta::seconds(5)),
        );
        request.window_end = end;
        let read = run(&git, &request, &config)?;
        after.push(seen(&git));
        request = next_request(&request, &read)?;
    }
    Ok(after)
}

/// The clock and rows of [`four_fetches_of_watched_heads`]: one delivery, of a comment on
/// issue 7.
fn one_delivery(now: DateTime<Utc>) -> (DateTime<Utc>, Vec<Value>) {
    let written = now - TimeDelta::minutes(9);
    (
        live(now),
        vec![upstream_comment(
            written,
            written - TimeDelta::seconds(5),
            8,
        )],
    )
}

/// Watched pull requests whose check contexts the fact budget cannot read in one run take
/// turns, also when the budget runs out in one head's last page and the next head gets none of
/// its pages. Pull requests 50 and 51 each have a second page of contexts, and a budget of three
/// queries pays for the item query, the head query and one page. The first fetch reads 50's
/// page; each later fetch begins at the pull request whose page the one before did not read.
#[test]
fn a_watched_head_that_gets_no_context_page_is_read_first_next_fetch() -> Result<()> {
    scenario(
        "served::a_watched_head_that_gets_no_context_page_is_read_first_next_fetch",
        one_delivery,
        |now| {
            let reads = four_fetches_of_watched_heads(now, &[50, 51], true, |git| {
                (
                    super::context_page_reads(git, 50),
                    super::context_page_reads(git, 51),
                )
            })?;
            assert_eq!(
                reads,
                [(1, 0), (1, 1), (2, 1), (2, 2)],
                "the reads of the second pages of 50 and 51 after each fetch"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// Watched pull requests whose head query the fact budget leaves unsent take turns. Pull
/// requests 41 to 51 wait on the person alone as code owner, so they take two item queries,
/// and a budget of three queries pays for both and for the head query of the first. Each later
/// fetch begins at the first pull request whose head the fetch before did not read: 51, the
/// last, is read from the second fetch on, and 41 on every fetch.
#[test]
fn a_watched_head_whose_query_the_budget_left_unsent_is_read_first_next_fetch() -> Result<()> {
    scenario(
        "served::a_watched_head_whose_query_the_budget_left_unsent_is_read_first_next_fetch",
        one_delivery,
        |now| {
            let numbers: Vec<u64> = (41..=51).collect();
            let reads = four_fetches_of_watched_heads(now, &numbers, false, |git| {
                (head_reads(git, "tasks", 41), head_reads(git, "tasks", 51))
            })?;
            assert_eq!(
                reads,
                [(1, 0), (2, 1), (3, 2), (4, 3)],
                "the head reads of 41 and 51 after each fetch"
            );
            Ok(())
        },
    )?;
    Ok(())
}

const WIKI: &str = "github:example-upstream/wiki";

/// A second public repository the store serves, which [`upstream`] comes before.
fn wiki() -> Repo {
    Repo {
        id: UPSTREAM_ID + 1,
        ..repo("example-upstream", "wiki")
    }
}

/// A delivery of `subject`, one of [`upstream`] and [`wiki`], with GitHub's body: comment `id`
/// on issue `issue`, which changed five seconds before the store wrote it at `written`.
fn comment_on(subject: &Repo, written: DateTime<Utc>, issue: u64, id: u64) -> Value {
    let (owner, name) = (&subject.owner, &subject.name);
    delivery(
        written,
        &format!("{owner}.{name}.issue.{issue}.comment.{id}"),
        &format!("{name}-comment-{id}"),
        "issue_comment",
        json!({"action":"created", "issue":{"number":issue},
            "repository":{"id":subject.id, "name":name, "full_name":format!("{owner}/{name}"),
                "default_branch":"main", "owner":{"login":owner}},
            "installation":{"id":OTHER_INSTALLATION},
            "comment":comment(id, &stamp(written - TimeDelta::seconds(5)))}),
    )
}

/// When the store wrote the deliveries of fetch `fetch` (from 0) of [`four_fetches`]: nine,
/// seven, five and three minutes ago. Each fetch's window ends a minute later.
fn fetch_written(now: DateTime<Utc>, fetch: u64) -> DateTime<Utc> {
    now - TimeDelta::minutes(9) + TimeDelta::minutes(2 * i64::try_from(fetch).unwrap_or_default())
}

/// Four fetches of the served `subjects`, each from twelve minutes ago, with a fact budget of
/// three queries a fetch, once `setup` has made what GitHub answers and what the source's state
/// holds. GitHub shows each repository changed when the deliveries of the fetch's window
/// changed ([`fetch_written`]). Answers `seen` of GitHub after each fetch.
fn four_fetches<T>(
    now: DateTime<Utc>,
    subjects: &[&Repo],
    setup: impl FnOnce(&FakeGithub, &TestRequest) -> Result<()>,
    seen: impl Fn(&FakeGithub) -> T,
) -> Result<Vec<T>> {
    let git = public_github(subjects);
    let start = stamp(now - TimeDelta::minutes(12));
    let mut request = request(
        subjects
            .iter()
            .map(|subject| (stream_id(subject), start.clone()))
            .collect(),
    )?;
    let mut config = reading_public(config(vec![1], 600, 0), subjects)?;
    config
        .public_repositories_from_events
        .clone_from(&config.public_repositories);
    let config = GithubConfig {
        person_login: Some(PERSON_LOGIN.to_owned()),
        facts_query_budget: 3,
        ..config
    };
    setup(&git, &request)?;
    let mut after = Vec::new();
    for fetch in 0..4 {
        let written = fetch_written(now, fetch);
        for subject in subjects {
            git.changed(subject, &stamp(written - TimeDelta::seconds(5)));
        }
        request.window_end = written + TimeDelta::minutes(1);
        let read = run(&git, &request, &config)?;
        after.push(seen(&git));
        request = next_request(&request, &read)?;
    }
    Ok(after)
}

/// The clock and rows of [`four_fetches`] of [`upstream`] and [`wiki`]: in each fetch's window,
/// a delivery of each, of a comment on issue 7, which GitHub no longer has.
fn two_served_rows(now: DateTime<Utc>) -> (DateTime<Utc>, Vec<Value>) {
    let rows = (0..4)
        .flat_map(|fetch| {
            let written = fetch_written(now, fetch);
            [
                comment_on(&upstream(), written, 7, 8 + fetch),
                comment_on(&wiki(), written, 7, 8 + fetch),
            ]
        })
        .collect();
    (live(now), rows)
}

/// Marks issue 61 of [`wiki`], assigned to the person, in the source's state, as a run whose
/// budget did not reach it leaves it.
fn wiki_marks_61(git: &FakeGithub, request: &TestRequest) -> Result<()> {
    assigned_issue(git, "example-upstream/wiki", 61);
    std::fs::create_dir_all(&request.state_dir)?;
    std::fs::write(
        request.state_dir.join(STATE_FILE),
        json!({"unread_items": {WIKI: {"unread": [61]}}}).to_string(),
    )?;
    Ok(())
}

/// Whether issue 61 of [`wiki`] was read, and each of `numbers` of [`upstream`] whose facts
/// `read` counts none of.
fn wiki_61_and_upstream_unread(
    git: &FakeGithub,
    numbers: &[u64],
    read: impl Fn(&FakeGithub, u64) -> usize,
) -> (bool, Vec<u64>) {
    (
        item_reads(git, "wiki", 61) > 0,
        numbers
            .iter()
            .copied()
            .filter(|number| read(git, *number) == 0)
            .collect(),
    )
}

/// A repository whose last fact query leaves a head unsent does not keep the next run's start
/// from a repository the budget did not reach. The served repository example-upstream/tasks
/// watches pull requests 41 to 51, each waiting on the person alone as code owner, which with
/// the issue its deliveries name take two item queries and a head query; example-upstream/wiki,
/// read after it, has issue 61 marked. With three queries a fetch, a later fetch begins at
/// example-upstream/wiki and reads issue 61, and every head of example-upstream/tasks is read.
#[test]
fn a_repository_that_leaves_a_head_unsent_does_not_keep_the_start() -> Result<()> {
    use super::super::requests::{fact_head, owner_pull, HEAD};
    scenario(
        "served::a_repository_that_leaves_a_head_unsent_does_not_keep_the_start",
        two_served_rows,
        |now| {
            let numbers: Vec<u64> = (41..=51).collect();
            let seen = four_fetches(
                now,
                &[&upstream(), &wiki()],
                |git, request| {
                    for &number in &numbers {
                        let key = format!("example-upstream/tasks#{number}");
                        git.items
                            .borrow_mut()
                            .insert(key.clone(), owner_pull(number));
                        git.heads
                            .borrow_mut()
                            .insert(key, fact_head(HEAD, "COMPLETED", Some("SUCCESS")));
                    }
                    watching(request, &json!({"version":1, "items":{UPSTREAM: numbers}}))?;
                    wiki_marks_61(git, request)
                },
                |git| {
                    wiki_61_and_upstream_unread(git, &numbers, |git, number| {
                        head_reads(git, "tasks", number)
                    })
                },
            )?;
            assert_eq!(
                seen.last(),
                Some(&(true, Vec::new())),
                "after each fetch, whether wiki#61 was read, and the heads of tasks no fetch \
                 read: {seen:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A repository whose item queries alone spend the fact budget does not keep the next run's
/// start either. example-upstream/tasks watches pull requests 41 to 71, each waiting on the
/// person's review, which with the issue its deliveries name take four item queries; with three
/// a fetch, a later fetch begins at example-upstream/wiki and reads its marked issue 61, and
/// each pull request of example-upstream/tasks is read in turn.
#[test]
fn a_repository_whose_item_queries_spend_the_budget_does_not_keep_the_start() -> Result<()> {
    scenario(
        "served::a_repository_whose_item_queries_spend_the_budget_does_not_keep_the_start",
        two_served_rows,
        |now| {
            let numbers: Vec<u64> = (41..=71).collect();
            let seen = four_fetches(
                now,
                &[&upstream(), &wiki()],
                |git, request| {
                    waiting_requests(git, request, &numbers)?;
                    wiki_marks_61(git, request)
                },
                |git| {
                    wiki_61_and_upstream_unread(git, &numbers, |git, number| {
                        item_reads(git, "tasks", number)
                    })
                },
            )?;
            assert_eq!(
                seen.last(),
                Some(&(true, Vec::new())),
                "after each fetch, whether wiki#61 was read, and the pull requests of tasks no \
                 fetch read: {seen:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A repository whose only gap is a head query the budget left unsent goes first next run,
/// though no repository has an item query unsent. example-upstream/tasks watches pull requests
/// 41 to 49, each waiting on the person alone as code owner, which with the issue its deliveries
/// name take an item query and a head query; example-upstream/wiki, read after it, watches pull
/// request 61, waiting the same way, whose item query takes the third query. A later fetch
/// begins at example-upstream/wiki and reads the head of 61.
#[test]
fn a_repository_whose_head_query_went_unsent_goes_first_next_run() -> Result<()> {
    use super::super::requests::{fact_head, owner_pull, HEAD};
    scenario(
        "served::a_repository_whose_head_query_went_unsent_goes_first_next_run",
        two_served_rows,
        |now| {
            let numbers: Vec<u64> = (41..=49).collect();
            let seen = four_fetches(
                now,
                &[&upstream(), &wiki()],
                |git, request| {
                    for (repository, number) in numbers
                        .iter()
                        .map(|number| ("example-upstream/tasks", *number))
                        .chain([("example-upstream/wiki", 61)])
                    {
                        let key = format!("{repository}#{number}");
                        git.items
                            .borrow_mut()
                            .insert(key.clone(), owner_pull(number));
                        git.heads
                            .borrow_mut()
                            .insert(key, fact_head(HEAD, "COMPLETED", Some("SUCCESS")));
                    }
                    watching(
                        request,
                        &json!({"version":1, "items":{UPSTREAM: numbers, WIKI: [61]}}),
                    )
                },
                |git| head_reads(git, "wiki", 61),
            )?;
            assert!(
                seen.last().is_some_and(|reads| *reads > 0),
                "the head reads of wiki#61 after each fetch: {seen:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A watched pull request whose head the budget left unread is read first next run, before
/// the items the deliveries name. Each fetch's window holds deliveries naming ten new issues of
/// example-upstream/tasks, and pull request 51, which waits on the person alone as code owner
/// and whose check contexts go on to a second page, is on the watch list. Three queries pay for
/// the deliveries' item query, the watch list's and the head query, so the first fetch leaves
/// the second page unread; a later fetch reads it.
#[test]
fn a_watched_head_the_deliveries_crowd_out_is_read_first_next_run() -> Result<()> {
    use super::super::requests::{changed, fact_head, owner_pull, HEAD};
    scenario(
        "served::a_watched_head_the_deliveries_crowd_out_is_read_first_next_run",
        |now| {
            let rows = (0..4)
                .flat_map(|fetch| {
                    let written = fetch_written(now, fetch);
                    (0..10).map(move |at| {
                        let issue = 101 + 10 * fetch + at;
                        let at = written + TimeDelta::seconds(i64::try_from(at).unwrap_or(0));
                        comment_on(&upstream(), at, issue, 1000 + issue)
                    })
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let seen = four_fetches(
                now,
                &[&upstream()],
                |git, request| {
                    let key = "example-upstream/tasks#51".to_owned();
                    git.items.borrow_mut().insert(key.clone(), owner_pull(51));
                    let head = changed(
                        fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
                        "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo",
                        json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"}),
                    )?;
                    git.heads.borrow_mut().insert(key.clone(), head);
                    git.context_pages
                        .borrow_mut()
                        .insert(format!("{key}@page-2"), super::context_page(2, false));
                    watching(request, &json!({"version":1, "items":{UPSTREAM: [51]}}))
                },
                |git| super::context_page_reads(git, 51),
            )?;
            assert!(
                seen.last().is_some_and(|reads| *reads > 0),
                "the reads of the second page of 51's contexts after each fetch: {seen:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// The store is asked for a served repository's rows by the start of their subject, and the
/// subject of a repository whose name only begins with it (`tasks.x`) starts the same way.
/// A row that names its repository by its subject alone, as an old envelope without the
/// repository's name and id does, cannot say which of the two it is, so the served repository
/// takes nothing from it, and the sibling's comment is stored under no repository.
#[test]
fn a_row_only_its_subject_names_is_not_read_for_a_served_repository() -> Result<()> {
    scenario(
        "served::a_row_only_its_subject_names_is_not_read_for_a_served_repository",
        |now| {
            let written = now - TimeDelta::minutes(2);
            let changed = written - TimeDelta::seconds(5);
            (
                live(now),
                vec![
                    upstream_comment(written, changed, 8),
                    delivery(
                        written,
                        "example-upstream.tasks.x.issue.7.comment.9",
                        "sibling-comment-9",
                        "issue_comment",
                        json!({"action":"created", "issue":{"number":7},
                            "comment":comment(9, &stamp(changed))}),
                    ),
                ],
            )
        },
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(5), true)?;
            git.changed(
                &upstream(),
                &stamp(now - TimeDelta::minutes(2) - TimeDelta::seconds(5)),
            );
            let read = run(&git, &request, &config)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{UPSTREAM}#7/comment/8")])
            );
            assert!(!stopped_of(&read, UPSTREAM)?, "the run stopped");
            assert_eq!(cursor_of(&read, UPSTREAM)?, Some(stamp(live(now))));
            Ok(())
        },
    )?;
    Ok(())
}

/// A served name with a `.` is asked of the store as a delivery's subject spells it, the name
/// whole after its owner (`notifications.github.<owner>.<name>.`), not cut at the `.`: a
/// subject cannot say where such a name ends, so only a delivery that names its repository
/// itself is taken ([`Event::belongs_to`]).
#[test]
fn a_served_name_with_a_dot_asks_for_its_whole_name() -> Result<()> {
    let now = Utc::now()
        .with_nanosecond(0)
        .context("rounding the test clock")?;
    let dotted = Repo {
        id: UPSTREAM_ID,
        ..repo("example-upstream", "tasks.v2")
    };
    let git = public_github(&[&dotted]);
    let stream = "github:example-upstream/tasks.v2";
    let cursor = now - TimeDelta::minutes(5);
    let mut request = request(BTreeMap::from([(stream.to_owned(), stamp(cursor))]))?;
    request.window_end = now;
    let mut config = reading_public(config(vec![1], 600, 0), &[&dotted])?;
    config
        .public_repositories_from_events
        .clone_from(&config.public_repositories);
    git.changed(&dotted, &stamp(now - TimeDelta::hours(1)));
    git.page(&head_url(&api_base(), &dotted), page(Vec::new()));
    let lane = RecordingLane {
        to: now,
        reads: std::cell::RefCell::new(Vec::new()),
    };
    run_reading(&git, &request, &config, &lane)?;
    let reads = lane.reads.borrow().clone();
    assert!(
        reads.contains(&(
            cursor - OVERLAP,
            now,
            BTreeSet::from(["example-upstream.tasks.v2".to_owned()])
        )),
        "{reads:?}"
    );
    Ok(())
}

/// The lines that say a run read a served repository from the store and held its cursor.
fn cursor_holds(git: &FakeGithub) -> Result<Vec<Value>> {
    let events = git
        .logged
        .borrow()
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.line()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(events
        .into_iter()
        .filter(|event| event["event"] == "cursor-held")
        .collect())
}

/// The store's deliveries of two comments on issue 7: comment 9 changed before the cursor a
/// read of the store leaves at ten minutes ago, and the store wrote it five minutes ago, after
/// that read; comment 10 changed and was written four minutes ago.
fn late_rows(now: DateTime<Utc>) -> Vec<Value> {
    vec![
        upstream_comment(now - TimeDelta::minutes(5), now - TimeDelta::minutes(11), 9),
        upstream_comment(now - TimeDelta::minutes(4), now - TimeDelta::minutes(4), 10),
    ]
}

/// A run that reads the served repository from the store to ten minutes ago, GitHub showing it
/// quiet, and the run after it, to `now`, which GitHub gives no answer of when the repository
/// last changed. A REST feed from the cursor would list issue 7 with comment 10 alone.
fn unanswered(
    now: DateTime<Utc>,
) -> Result<(FakeGithub, GithubConfig, TestRequest, SourceOutcome)> {
    let (mut request, git, config) = served(now, now - TimeDelta::minutes(30), true)?;
    let end = now - TimeDelta::minutes(10);
    request.window_end = end;
    git.changed(&upstream(), &stamp(now - TimeDelta::hours(1)));
    let first = run(&git, &request, &config)?;
    assert!(first.records.is_empty(), "{:?}", pointers(&first));
    assert_eq!(cursor_of(&first, UPSTREAM)?, Some(stamp(end)));
    git.activity.borrow_mut().clear();
    rest_issue(
        &git,
        &[end],
        now - TimeDelta::minutes(4),
        vec![
            comment(9, &stamp(now - TimeDelta::minutes(11))),
            comment(10, &stamp(now - TimeDelta::minutes(4))),
        ],
    );
    git.get_log.borrow_mut().clear();
    let mut next = next_request(&request, &first)?;
    next.window_end = now;
    let second = run(&git, &next, &config)?;
    Ok((git, config, next, second))
}

/// When GitHub gives no answer of when a served repository last changed, the run cannot tell
/// a quiet store from a silent one. It reads the store all the same and holds the cursor it
/// was given: a delivery the store wrote late, of a change from before the cursor, is stored,
/// and no REST feed is read.
#[test]
fn a_run_github_gives_no_answer_reads_the_store_and_holds_the_cursor() -> Result<()> {
    scenario(
        "served::a_run_github_gives_no_answer_reads_the_store_and_holds_the_cursor",
        |now| (live(now), late_rows(now)),
        |now| {
            let (git, _, _, second) = unanswered(now)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([
                    format!("{UPSTREAM}#7/comment/9"),
                    format!("{UPSTREAM}#7/comment/10"),
                ])
            );
            assert_eq!(
                cursor_of(&second, UPSTREAM)?,
                Some(stamp(now - TimeDelta::minutes(10)))
            );
            assert!(stopped_of(&second, UPSTREAM)?, "the run held its cursor");
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );
            assert!(rest_feeds(&git)?.is_empty(), "{:?}", rest_feeds(&git)?);
            assert_eq!(
                cursor_holds(&git)?,
                [json!({"event":"cursor-held", "stream":UPSTREAM, "why":"activity-unread"})]
            );
            let warned = second.warnings.iter().any(|warning| {
                warning.stream.as_deref() == Some(UPSTREAM)
                    && warning.message.starts_with("activity-unread")
            });
            assert!(warned, "{:?}", second.warnings);
            let said = second.warnings.iter().any(|warning| {
                warning.message.contains("did not say when 1 repositories last changed, so each is read from the GitHub event store, which serves it, and holds its cursor")
            });
            assert!(said, "{:?}", second.warnings);
            Ok(())
        },
    )?;
    Ok(())
}

/// The run after one that held its cursor for want of GitHub's answer, once GitHub answers,
/// reads the same window again, finds that the store holds the newest change GitHub shows, and
/// moves the cursor to its end. What the held run sent comes again as the same version, which
/// the fetch does not take as new.
#[test]
fn the_run_github_answers_again_reads_the_held_window_and_moves_the_cursor() -> Result<()> {
    scenario(
        "served::the_run_github_answers_again_reads_the_held_window_and_moves_the_cursor",
        |now| (live(now), late_rows(now)),
        |now| {
            let (git, config, next, second) = unanswered(now)?;
            git.changed(&upstream(), &stamp(now - TimeDelta::minutes(4)));
            git.get_log.borrow_mut().clear();
            let mut after = next_request(&next, &second)?;
            after.window_end = now;
            let third = run(&git, &after, &config)?;
            for id in [9, 10] {
                let pointer = format!("{UPSTREAM}#7/comment/{id}");
                assert_eq!(record_of(&third, &pointer)?, record_of(&second, &pointer)?);
            }
            assert_eq!(pointers(&third), pointers(&second));
            assert!(!stopped_of(&third, UPSTREAM)?, "the third run stopped");
            assert_eq!(cursor_of(&third, UPSTREAM)?, Some(stamp(live(now))));
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );
            assert!(rest_feeds(&git)?.is_empty(), "{:?}", rest_feeds(&git)?);
            assert_eq!(cursor_holds(&git)?.len(), 1);
            Ok(())
        },
    )?;
    Ok(())
}

/// GitHub gives no answer while the store holds nothing of the repository: the run stores
/// nothing and holds its cursor. The run after, which GitHub answers with a change the store
/// holds no delivery of, finds the store silent and reads the REST feed from that cursor.
#[test]
fn a_silent_store_is_read_through_rest_once_github_answers() -> Result<()> {
    scenario(
        "served::a_silent_store_is_read_through_rest_once_github_answers",
        |now| (live(now), Vec::new()),
        |now| {
            let cursor = now - TimeDelta::minutes(20);
            let (request, git, config) = served(now, cursor, true)?;
            let changed = now - TimeDelta::minutes(8);
            rest_issue(&git, &[cursor], changed, vec![comment(8, &stamp(changed))]);
            let first = run(&git, &request, &config)?;
            assert!(first.records.is_empty(), "{:?}", pointers(&first));
            assert_eq!(cursor_of(&first, UPSTREAM)?, Some(stamp(cursor)));
            assert!(stopped_of(&first, UPSTREAM)?, "the run held its cursor");
            assert!(
                git.get_log.borrow().is_empty(),
                "{:?}",
                git.get_log.borrow()
            );

            git.changed(&upstream(), &stamp(changed));
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([format!("{UPSTREAM}#7"), format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(
                rest_feeds(&git)?,
                [json!({"event":"rest-feed", "stream":UPSTREAM, "why":"store-silent"})]
            );
            assert!(!stopped_of(&second, UPSTREAM)?, "the second run stopped");
            assert_eq!(cursor_of(&second, UPSTREAM)?, Some(stamp(now)));
            Ok(())
        },
    )?;
    Ok(())
}

/// Under answers fixed by the order of the sends, a repository the event store serves, which
/// GitHub shows as changed while the store holds nothing of it, can read its REST feed one run
/// earlier than before the change, and no REST request more over the two runs. Three lost answers
/// end the query before the hello, which spends only its own tries; the query after the hello gets
/// the next answer on its first send, which shows the change, and the run reads the REST feed
/// from the cursor.
/// Before the change the same three lost answers ended the query after the hello: the run held
/// its cursor and read that feed from it in the run after
/// ([`a_silent_store_is_read_through_rest_once_github_answers`]).
#[test]
fn a_silent_store_can_be_read_through_rest_one_run_early_under_send_order() -> Result<()> {
    scenario(
        "served::a_silent_store_can_be_read_through_rest_one_run_early_under_send_order",
        |now| (live(now), Vec::new()),
        |now| {
            let cursor = now - TimeDelta::minutes(20);
            let (request, git, config) = served(now, cursor, true)?;
            let changed = now - TimeDelta::minutes(8);
            rest_issue(&git, &[cursor], changed, vec![comment(8, &stamp(changed))]);
            let first = run(&git, &request, &config)?;
            assert!(first.records.is_empty(), "{:?}", pointers(&first));
            assert!(stopped_of(&first, UPSTREAM)?, "the run held its cursor");

            git.changed(&upstream(), &stamp(changed));
            git.prepass_script.borrow_mut().extend([Scripted::Lost; 3]);
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert!(second.error.is_none(), "{:?}", second.error);
            assert!(git.prepass_script.borrow().is_empty());
            assert_eq!(
                pointers(&second),
                BTreeSet::from([format!("{UPSTREAM}#7"), format!("{UPSTREAM}#7/comment/8")])
            );
            assert_eq!(
                rest_feeds(&git)?,
                [json!({"event":"rest-feed", "stream":UPSTREAM, "why":"store-silent"})]
            );
            assert!(!stopped_of(&second, UPSTREAM)?, "the second run stopped");
            assert_eq!(cursor_of(&second, UPSTREAM)?, Some(stamp(now)));
            Ok(())
        },
    )?;
    Ok(())
}

/// (a) for a repository the store serves: the pre-pass query the run owes for it also asks
/// what `GET /repos` says of it, so once a run has read the repository the next one sends one
/// query and no `GET /repos`, and reads the quiet repository to the lane's end.
#[test]
fn a_served_repository_is_resolved_by_the_query_the_run_owes() -> Result<()> {
    scenario(
        "served::a_served_repository_is_resolved_by_the_query_the_run_owes",
        |now| (live(now), Vec::new()),
        |now| {
            let (request, git, config) = served(now, now - TimeDelta::minutes(5), true)?;
            git.changed(&upstream(), "2026-09-01T00:00:00Z");
            git.identify(
                "example-upstream/tasks",
                "example-upstream/tasks",
                UPSTREAM_ID,
                false,
            );
            let first = run(&git, &request, &config)?;
            assert!(first.error.is_none(), "{:?}", first.error);
            git.public_reads.borrow_mut().clear();
            git.graphql_log.borrow_mut().clear();
            git.graphql_by.borrow_mut().clear();
            let read = run(&git, &request, &config)?;
            assert!(read.error.is_none(), "{:?}", read.error);
            assert!(
                git.public_reads.borrow().is_empty(),
                "{:?}",
                git.public_reads.borrow()
            );
            assert_eq!(git.prepass_queries(), 1);
            assert_eq!(cursor_of(&read, UPSTREAM)?, Some(stamp(live(now))));
            Ok(())
        },
    )?;
    Ok(())
}

/// A served repository whose id the state does not know, as on a run with a new state or for
/// one the deployment excludes by id, whose id the state forgets: the run cannot tell whether
/// the deployment excludes it, so it asks nothing before the hello and reads it with
/// `GET /repos`, as before; excluded, it is not read.
#[test]
fn a_served_repository_whose_id_the_state_does_not_know_is_read_with_get() -> Result<()> {
    scenario(
        "served::a_served_repository_whose_id_the_state_does_not_know_is_read_with_get",
        |now| (live(now), Vec::new()),
        |now| {
            let (request, git, mut config) = served(now, now - TimeDelta::minutes(5), true)?;
            config.exclude_repository_ids = vec![UPSTREAM_ID];
            git.changed(&upstream(), "2026-09-01T00:00:00Z");
            git.identify(
                "example-upstream/tasks",
                "example-upstream/tasks",
                UPSTREAM_ID,
                false,
            );
            let read = run(&git, &request, &config)?;
            assert!(read.error.is_none(), "{:?}", read.error);
            assert_eq!(git.public_reads.borrow().len(), 1);
            assert_eq!(git.prepass_queries(), 0);
            assert!(!read.streams.contains_key(UPSTREAM));
            Ok(())
        },
    )?;
    Ok(())
}

/// A stale name of the served repository configured before its name, while its stream is not
/// settled: the run owes the name a query only because the store serves it, and the stale name,
/// which the run resolves first, reads the repository, not from the store, so the pre-pass asks
/// nothing of it. The run asks nothing before the hello and reads both names as before: one
/// `GET /repos` and no query.
#[test]
fn a_stale_name_before_a_served_one_asks_nothing_before_the_hello() -> Result<()> {
    scenario(
        "served::a_stale_name_before_a_served_one_asks_nothing_before_the_hello",
        |now| (live(now), Vec::new()),
        |now| {
            let (request, mut git, from_store) = served(now, now - TimeDelta::minutes(5), true)?;
            git.changed(&upstream(), "2026-09-01T00:00:00Z");
            git.identify(
                "example-upstream/tasks",
                "example-upstream/tasks",
                UPSTREAM_ID,
                false,
            );
            let first = run(&git, &request, &from_store)?;
            assert!(first.error.is_none(), "{:?}", first.error);
            git.public.insert(
                "example-upstream/old-name".to_owned(),
                (
                    200,
                    json!({"id": UPSTREAM_ID, "full_name": "example-upstream/tasks", "private": false}),
                ),
            );
            let old = repo("example-upstream", "old-name");
            let stale = GithubConfig {
                public_repositories: reading_public(config(vec![1], 600, 0), &[&old, &upstream()])?
                    .public_repositories,
                ..from_store
            };
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            next.cursors
                .insert(UPSTREAM.to_owned(), stamp(now - TimeDelta::minutes(7)));
            git.public_reads.borrow_mut().clear();
            git.graphql_log.borrow_mut().clear();
            git.graphql_by.borrow_mut().clear();
            let read = run(&git, &next, &stale)?;
            assert!(read.error.is_none(), "{:?}", read.error);
            assert_eq!(git.public_reads.borrow().len(), 1);
            assert_eq!(git.prepass_queries(), 0);
            Ok(())
        },
    )?;
    Ok(())
}
