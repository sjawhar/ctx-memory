//! Synthetic GitHub webhook and REST pairs. The event store speaks HTTP; GitHub uses the
//! same fake as the REST source tests. Each test runs in a child with its own environment.

use std::fmt::Write as _;
use std::sync::{Arc, Mutex};

use axum::{
    extract::RawQuery,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Router,
};
use chrono::{TimeDelta, Timelike};

mod served;

use super::super::bus::{Batch, Lane, Liveness, Store, Window, CATCH_UP, OVERLAP};
use super::super::records::{
    comment_built, commit_built, issue_built, review_built, review_comment_built, Built,
};
use super::fixtures::*;

const STREAM: &str = "github:example-org/tasks";
const QUIET: &str = "github:example-org/quiet";
const CHILD: &str = "CTX_TEST_GITHUB_EVENTS_NOW";
const BEFORE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const AFTER: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn stamp(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn row(at: DateTime<Utc>, subject: &str, key: &str, event: &str, body: Value) -> Value {
    let mut envelope = serde_json::Map::new();
    envelope.insert("source".to_owned(), json!("github"));
    envelope.insert("source_event_id".to_owned(), json!(key));
    envelope.insert("dedupe_key".to_owned(), json!(format!("github.{key}")));
    envelope.insert("github_event".to_owned(), json!(event));
    envelope.insert("issued_at".to_owned(), json!(at.timestamp_millis()));
    if let Value::Object(body) = body {
        envelope.insert(
            "github_body".to_owned(),
            json!(Value::Object(body).to_string()),
        );
    }
    json!({"subject":format!("notifications.github.example-org.tasks.{subject}"),
        "written_at_text":at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(), "body":Value::Object(envelope).to_string()})
}

fn with_field(mut object: Value, field: &str, value: Value) -> Value {
    if let Some(fields) = object.as_object_mut() {
        fields.insert(field.to_owned(), value);
    }
    object
}

fn repository() -> Value {
    json!({"id":123, "name":"tasks", "full_name":"example-org/tasks",
        "default_branch":"main", "owner":{"login":"example-org"}})
}

fn commented(now: DateTime<Utc>) -> Value {
    row(
        now - TimeDelta::minutes(2),
        "issue.7.comment.8",
        "delivery-comment",
        "issue_comment",
        json!({"action":"created", "issue":{"number":7}, "repository":repository(),
            "installation":{"id":42}, "comment":comment(8, &stamp(now - TimeDelta::minutes(3)))}),
    )
}

fn fixture(now: DateTime<Utc>) -> Result<(TestRequest, FakeGithub)> {
    let cursor = stamp(now - TimeDelta::minutes(5));
    let mut request = request(BTreeMap::from([
        (STREAM.to_owned(), cursor.clone()),
        (QUIET.to_owned(), cursor.clone()),
    ]))?;
    request.window_end = now;
    let mut repo = repo("example-org", "tasks");
    repo.id = 123;
    let quiet_repo = Repo {
        id: 124,
        name: "quiet".to_owned(),
        ..repo.clone()
    };
    let git = FakeGithub {
        repos: BTreeMap::from([(42, vec![repo.clone(), quiet_repo.clone()])]),
        ..FakeGithub::default()
    };
    for subject in [&repo, &quiet_repo] {
        git.page(&issues_url(&api_base(), subject, &cursor), page(Vec::new()));
        git.page(&head_url(&api_base(), subject), page(Vec::new()));
    }
    Ok((request, git))
}

fn scenario<T: Into<Option<DateTime<Utc>>>>(
    name: &str,
    clock: impl FnOnce(DateTime<Utc>) -> (T, Vec<Value>),
    exercise: impl FnOnce(DateTime<Utc>) -> Result<()>,
) -> Result<String> {
    scenario_mode(name, None, clock, exercise)
}

/// The fixtures' `run`, in a child, reading the event store its environment names.
fn run(git: &FakeGithub, request: &TestRequest, config: &GithubConfig) -> Result<SourceOutcome> {
    run_reading(git, request, config, &Store::load()?)
}

/// [`scenario`], with the retired `CTX_GITHUB_EVENTS` set to `setting`, or unset.
fn scenario_mode<T: Into<Option<DateTime<Utc>>>>(
    name: &str,
    setting: Option<&str>,
    clock: impl FnOnce(DateTime<Utc>) -> (T, Vec<Value>),
    exercise: impl FnOnce(DateTime<Utc>) -> Result<()>,
) -> Result<String> {
    if let Ok(now) = std::env::var(CHILD) {
        exercise(at(&now)?)?;
        return Ok(String::new());
    }
    let now = Utc::now()
        .with_nanosecond(0)
        .context("rounding the test clock")?;
    let (newest, rows) = clock(now);
    let newest = format!(
        "{}\n",
        json!({"newest":newest.into().map(|time| time.format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
        "oldest":(now - TimeDelta::hours(1)).format("%Y-%m-%d %H:%M:%S%.3f").to_string()})
    );
    let rows = Arc::new(rows);
    let sent = Arc::new(Mutex::new(Vec::new()));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()?;
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
    let url = format!("http://{}/", listener.local_addr()?);
    let seen = Arc::clone(&sent);
    let server = Router::new().route(
        "/",
        post(move |RawQuery(query): RawQuery, sql: String| {
            let oldest = newest.clone();
            let rows = Arc::clone(&rows);
            let seen = Arc::clone(&seen);
            async move {
                let query = query.unwrap_or_default();
                if let Ok(mut seen) = seen.lock() {
                    seen.push((sql.clone(), query.clone()));
                }
                if sql.contains("maxOrNull(written_at)") {
                    (StatusCode::OK, oldest)
                } else if sql.contains("events.github_lane")
                    && sql.contains("ORDER BY written_at, subject")
                {
                    fake_page(&rows, &query, &sql).map_or_else(
                        |error| (StatusCode::BAD_REQUEST, error.to_string()),
                        |page| (StatusCode::OK, page),
                    )
                } else {
                    (StatusCode::BAD_REQUEST, String::new())
                }
            }
        }),
    );
    runtime.spawn(async move { axum::serve(listener, server).await });
    let mut command = child(name)?;
    command
        .env(CHILD, stamp(now))
        .env("CTX_GITHUB_EVENTS_URL", url)
        .env_remove("CTX_GITHUB_EVENTS_PROXY")
        .env_remove(AUDIENCE)
        .env_remove(ADDRESS);
    if let Some(setting) = setting {
        command.env("CTX_GITHUB_EVENTS", setting);
    } else {
        command.env_remove("CTX_GITHUB_EVENTS");
    }
    let output = command.output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let stderr = String::from_utf8(output.stderr)?;
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}{stderr}"
    );
    let sent = sent
        .lock()
        .map_err(|_| anyhow!("event store query log was poisoned"))?;
    assert!(
        sent.iter()
            .any(|(sql, _)| sql.contains("maxOrNull(written_at)")),
        "event store did not receive its liveness query"
    );
    for (_, query) in sent
        .iter()
        .filter(|(sql, _)| sql.contains("ORDER BY written_at, subject"))
    {
        assert!(
            query.contains("param_last_w=")
                && query.contains("param_last_s=")
                && query.contains("param_to="),
            "window bounds must be ClickHouse query parameters"
        );
    }
    Ok(stderr)
}

fn live(now: DateTime<Utc>) -> DateTime<Utc> {
    now - TimeDelta::seconds(90)
}

#[test]
fn two_subjects_one_delivery_one_record() -> Result<()> {
    scenario(
        "two_subjects_one_delivery_one_record",
        |now| {
            let row = commented(now);
            let mention = with_field(
                row.clone(),
                "subject",
                json!("notifications.github.example-org.tasks.issue.7.mention.ada"),
            );
            (live(now), vec![row, mention])
        },
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(read.records.len(), 1, "one comment delivery");
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{STREAM}#7/comment/8")])
            );
            assert!(git.get_log.borrow().is_empty());
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn marker_reads_the_named_object_once() -> Result<()> {
    scenario(
        "marker_reads_the_named_object_once",
        |now| {
            let row = with_field(commented(now), "body", json!(json!({"source":"github", "dedupe_key":"github.marked", "github_event":"issue_comment",
            "github_body_omitted":{"body_omitted":"size", "body_bytes":1_000_000, "event":"issue_comment", "action":"created",
                "delivery":"marked", "repository":"example-org/tasks", "object_id":"8", "number":"7"}}).to_string()));
            (live(now), vec![row])
        },
        |now| {
            let (request, git) = fixture(now)?;
            let url = format!("{}/repos/example-org/tasks/issues/comments/8", api_base());
            git.page(
                &url,
                page(vec![comment(8, &stamp(now - TimeDelta::minutes(3)))]),
            );
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(*git.get_log.borrow(), [url]);
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{STREAM}#7/comment/8")])
            );
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn push_over_twenty_reads_compare_once() -> Result<()> {
    scenario(
        "push_over_twenty_reads_compare_once",
        |now| {
            (
                live(now),
                vec![row(
                    now - TimeDelta::minutes(2),
                    "push.main",
                    "push",
                    "push",
                    json!({
            "repository":repository(), "ref":"refs/heads/main", "before":BEFORE, "after":AFTER,
            "compare":format!("https://github.com/example-org/tasks/compare/{BEFORE}...{AFTER}"),
            "size":21, "commits":(1..=20).map(|n| json!({"id":format!("{n:040x}")})).collect::<Vec<_>>() }),
                )],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let repo = repo("example-org", "tasks");
            let url = compare_url(&api_base(), &repo, BEFORE, AFTER);
            git.page(
                &url,
                page(
                    (1..=21)
                        .map(|n| commit(&format!("{n:040x}"), &stamp(now - TimeDelta::minutes(3))))
                        .collect(),
                ),
            );
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(*git.get_log.borrow(), [url]);
            assert_eq!(read.records.len(), 21);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn missing_body_falls_back_to_rest_for_that_repo() -> Result<()> {
    scenario(
        "missing_body_falls_back_to_rest_for_that_repo",
        |now| {
            let old = row(
                now - TimeDelta::minutes(2),
                "issue.7",
                "old",
                "issues",
                Value::Null,
            );
            (live(now), vec![old.clone(), old, commented(now)])
        },
        |now| {
            let (request, git) = fixture(now)?;
            let task = repo("example-org", "tasks");
            let feed = issues_url(&api_base(), &task, &stamp(now - TimeDelta::minutes(5)));
            let comments = issue_comments_url(&api_base(), &task, 7);
            git.page(
                &feed,
                page(vec![issue(7, &stamp(now - TimeDelta::minutes(3)))]),
            );
            git.page(&comments, page(Vec::new()));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            let calls = git.get_log.borrow();
            assert_eq!(calls.iter().filter(|url| **url == feed).count(), 1);
            assert!(!calls.iter().any(|url| url.contains("/quiet/")));
            assert_eq!(pointers(&read), BTreeSet::from([format!("{STREAM}#7")]));
            assert_eq!(
                rest_feeds(&git)?,
                [json!({"event":"rest-feed", "stream":STREAM, "why":"delivery-without-body"})]
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A delivery as a listener that keeps no body of its kind publishes it: the listener's own
/// summary alone.
fn summarized(at: DateTime<Utc>, subject: &str, key: &str, summary: Value) -> Value {
    let summary = with_field(
        with_field(summary, "repo", json!("example-org/tasks")),
        "repository_id",
        json!("123"),
    );
    json!({"subject":format!("notifications.github.example-org.tasks.{subject}"),
        "written_at_text":at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        "body":json!({"source":"github", "source_event_id":key,
            "dedupe_key":format!("github.{key}"), "issued_at":at.timestamp_millis(),
            "payload":summary.to_string()}).to_string()})
}

fn comment_summary(action: &str, id: u64) -> Value {
    json!({"kind":"comment", "action":action, "number":"7", "parent_kind":"issue",
        "url":format!("https://github.com/example-org/tasks/issues/7#issuecomment-{id}")})
}

fn object_url(path: &str) -> String {
    format!("{}/repos/example-org/tasks/{path}", api_base())
}

fn raw_of(read: &SourceOutcome, pointer: &str) -> Result<Value> {
    let record = read
        .records
        .iter()
        .find(|record| record.pointer == pointer)
        .with_context(|| format!("no record {pointer}"))?;
    serde_json::to_value(record)?
        .get("raw")
        .cloned()
        .with_context(|| format!("no raw data of {pointer}"))
}

fn rest_feeds(git: &FakeGithub) -> Result<Vec<Value>> {
    let events = git
        .logged
        .borrow()
        .iter()
        .map(|event| serde_json::from_str::<Value>(&event.line()))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(events
        .into_iter()
        .filter(|event| event["event"] == "rest-feed")
        .collect())
}

#[test]
fn deliveries_without_a_body_read_only_the_objects_they_name() -> Result<()> {
    scenario(
        "deliveries_without_a_body_read_only_the_objects_they_name",
        |now| {
            let written = now - TimeDelta::minutes(2);
            let created = comment_summary("created", 8);
            let on_pull = json!({"kind":"comment", "action":"created", "number":"9", "parent_kind":"pr",
                "url":"https://github.com/example-org/tasks/pull/9#discussion_r11"});
            let opened = json!({"kind":"issue", "action":"opened", "number":"7",
                "url":"https://github.com/example-org/tasks/issues/7"});
            let gone = comment_summary("deleted", 12);
            (
                live(now),
                vec![
                    summarized(written, "issue.7.comment", "created", created.clone()),
                    summarized(written, "issue.7.mention", "created", created),
                    summarized(
                        written,
                        "issue.7.comment",
                        "edited",
                        comment_summary("edited", 8),
                    ),
                    summarized(written, "pr.9.comment", "on-pull", on_pull),
                    summarized(written, "issue.7", "opened", opened),
                    summarized(written, "issue.7.comment", "gone", gone),
                ],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let changed = stamp(now - TimeDelta::minutes(3));
            let [comment_url, review_comment_url, issue_url] =
                ["issues/comments/8", "pulls/comments/11", "issues/7"].map(object_url);
            git.page(&comment_url, page(vec![comment(8, &changed)]));
            git.page(&review_comment_url, page(vec![comment(11, &changed)]));
            git.page(&issue_url, page(vec![issue(7, &changed)]));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            let mut calls = git.get_log.borrow().clone();
            calls.sort();
            assert_eq!(calls, [issue_url, comment_url, review_comment_url]);
            assert_eq!(
                pointers(&read),
                BTreeSet::from([
                    format!("{STREAM}#7"),
                    format!("{STREAM}#7/comment/8"),
                    format!("{STREAM}#9/review-comment/11"),
                ])
            );
            assert_eq!(rest_feeds(&git)?, Vec::<Value>::new());
            Ok(())
        },
    )?;
    Ok(())
}

/// A listener can keep only some fields of a body. A record made without the author's kind and
/// the assignees would read a bot's pull request as a person's.
#[test]
fn a_body_without_the_author_kind_reads_its_object_alone() -> Result<()> {
    scenario(
        "a_body_without_the_author_kind_reads_its_object_alone",
        |now| {
            let kept =
                |object: Value, login: &str| with_field(object, "user", json!({"login":login}));
            let body = |body: Value| {
                with_field(body, "repository", json!({"full_name":"example-org/tasks"}))
            };
            let written = now - TimeDelta::minutes(2);
            (
                live(now),
                vec![
                    row(
                        written,
                        "pr.9",
                        "pull",
                        "pull_request",
                        body(
                            json!({"action":"opened", "number":9, "pull_request":kept(pull(now), "a-dev")}),
                        ),
                    ),
                    row(
                        written,
                        "pr.9.review",
                        "review",
                        "pull_request_review",
                        body(json!({"action":"submitted", "pull_request":{"number":9},
                            "review":kept(review(now, "approved"), "a-reviewer")})),
                    ),
                ],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let [pull_url, review_url] = ["issues/9", "pulls/9/reviews/10"].map(object_url);
            git.page(&pull_url, page(vec![pull_rest(now)]));
            git.page(&review_url, page(vec![review(now, "APPROVED")]));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(*git.get_log.borrow(), [pull_url, review_url]);
            assert_eq!(
                raw_of(&read, &format!("{STREAM}#9"))?,
                json!({"author_type":"User", "state":"open", "assignees":["a-dev"]})
            );
            assert_eq!(
                raw_of(&read, &format!("{STREAM}#9/review/10"))?,
                json!({"author_type":"User"})
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// GitHub sends `null` for a deleted account. The body then says all it can of the author, but a
/// listener that dropped the assignees has still dropped them.
#[test]
fn a_pull_request_body_without_assignees_reads_its_object_alone() -> Result<()> {
    scenario(
        "a_pull_request_body_without_assignees_reads_its_object_alone",
        |now| {
            let whole = with_field(pull(now), "user", Value::Null);
            let mut kept = with_field(whole.clone(), "number", json!(10));
            if let Some(fields) = kept.as_object_mut() {
                fields.remove("assignees");
            }
            let opened = |number: u64, pull: Value| {
                row(
                    now - TimeDelta::minutes(2),
                    &format!("pr.{number}"),
                    &format!("pull-{number}"),
                    "pull_request",
                    json!({"action":"opened", "number":number, "repository":repository(), "pull_request":pull}),
                )
            };
            (live(now), vec![opened(9, whole), opened(10, kept)])
        },
        |now| {
            let (request, git) = fixture(now)?;
            let url = object_url("issues/10");
            let tenth = with_field(pull_rest(now), "number", json!(10));
            git.page(&url, page(vec![tenth]));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(*git.get_log.borrow(), [url]);
            for number in [9, 10] {
                let raw = raw_of(&read, &format!("{STREAM}#{number}"))?;
                assert_eq!(raw.get("assignees"), Some(&json!(["a-dev"])), "#{number}");
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// A lane read that a budget stops stores nothing and starts again from the same place, so a
/// window that names more objects than the budget covers goes through the feed, which keeps what
/// it finished. A repository that has fallen behind is held to a smaller number, since the facts
/// of its items cost requests too.
#[test]
fn a_window_that_names_more_objects_than_the_budget_covers_reads_the_feed() -> Result<()> {
    let ids = [21, 22, 23, 24, 25];
    scenario(
        "a_window_that_names_more_objects_than_the_budget_covers_reads_the_feed",
        |now| {
            let row = |id: u64| {
                summarized(
                    now - TimeDelta::minutes(2),
                    "issue.7.comment",
                    &format!("comment-{id}"),
                    comment_summary("created", id),
                )
            };
            let mut rows = ids.map(row).to_vec();
            // A deletion names an object, and nothing is read for it.
            rows.extend((31..40).map(|id| {
                summarized(
                    now - TimeDelta::minutes(2),
                    "issue.7.comment",
                    &format!("gone-{id}"),
                    comment_summary("deleted", id),
                )
            }));
            (live(now), rows)
        },
        |now| {
            for (budget, minutes, feed) in [(4, 5, true), (8, 5, false), (8, 45, true)] {
                let (mut request, git) = fixture(now)?;
                let cursor = stamp(now - TimeDelta::minutes(minutes));
                let task = repo("example-org", "tasks");
                git.page(&issues_url(&api_base(), &task, &cursor), page(Vec::new()));
                request.cursors.insert(STREAM.to_owned(), cursor);
                let changed = stamp(now - TimeDelta::minutes(3));
                for id in ids {
                    git.page(
                        &object_url(&format!("issues/comments/{id}")),
                        page(vec![comment(id, &changed)]),
                    );
                }
                let mut config = config(vec![42], 60, 0);
                config.repo_budget = budget;
                run(&git, &request, &config)?;
                let expected = if feed {
                    vec![json!({"event":"rest-feed", "stream":STREAM, "why":"too-many-objects"})]
                } else {
                    Vec::new()
                };
                let case = format!("a budget of {budget}, {minutes} minutes behind");
                assert_eq!(rest_feeds(&git)?, expected, "{case}");
                let alone = git
                    .get_log
                    .borrow()
                    .iter()
                    .filter(|url| url.contains("/issues/comments/"))
                    .count();
                assert_eq!(alone, if feed { 0 } else { ids.len() }, "{case}");
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// GitHub answers a read of a transferred issue with the issue it became in the other repository.
#[test]
fn an_object_of_another_repository_makes_no_record() -> Result<()> {
    scenario(
        "an_object_of_another_repository_makes_no_record",
        |now| {
            let edited = json!({"kind":"issue", "action":"edited", "number":"7"});
            (
                live(now),
                vec![summarized(
                    now - TimeDelta::minutes(2),
                    "issue.7",
                    "edited",
                    edited,
                )],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let moved = with_field(
                issue(41, &stamp(now - TimeDelta::minutes(1))),
                "url",
                json!("https://api.github.com/repos/example-org/elsewhere/issues/41"),
            );
            git.page(&object_url("issues/7"), page(vec![moved]));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert!(read.records.is_empty());
            assert_eq!(cursor_of(&read, STREAM)?, Some(stamp(live(now))));
            Ok(())
        },
    )?;
    Ok(())
}

/// The object is read after the window ended, so a busy one has often changed again by then.
#[test]
fn an_object_changed_after_the_window_ended_does_not_hold_its_stream() -> Result<()> {
    scenario(
        "an_object_changed_after_the_window_ended_does_not_hold_its_stream",
        |now| {
            (
                live(now),
                vec![summarized(
                    now - TimeDelta::minutes(2),
                    "issue.7.comment",
                    "edited",
                    comment_summary("edited", 8),
                )],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            git.page(
                &object_url("issues/comments/8"),
                page(vec![comment(8, &stamp(now + TimeDelta::minutes(1)))]),
            );
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(cursor_of(&read, STREAM)?, Some(stamp(live(now))));
            let times: Vec<_> = read.records.iter().map(|record| record.ts).collect();
            assert_eq!(times, [now]);
            Ok(())
        },
    )?;
    Ok(())
}

fn fake_page(rows: &[Value], query: &str, sql: &str) -> Result<String> {
    let url = reqwest::Url::parse(&format!("http://example.invalid/?{query}"))?;
    let params: BTreeMap<_, _> = url.query_pairs().collect();
    let from = params
        .get("param_last_w")
        .context("missing time lower bound")?;
    let after = params
        .get("param_last_s")
        .context("missing subject lower bound")?;
    let to = params.get("param_to").context("missing upper bound")?;
    let limit = sql
        .split_once(" LIMIT ")
        .and_then(|(_, tail)| tail.split_whitespace().next())
        .context("missing page limit")?
        .parse()?;
    let mut selected = Vec::new();
    for row in rows {
        let at = row
            .get("written_at_text")
            .and_then(Value::as_str)
            .context("row time")?;
        let subject = row
            .get("subject")
            .and_then(Value::as_str)
            .context("row subject")?;
        if (at, subject) > (from.as_ref(), after.as_ref())
            && at <= to.as_ref()
            && params.iter().any(|(key, prefix)| {
                key.starts_with("param_owner") && subject.starts_with(prefix.as_ref())
            })
        {
            selected.push(((at, subject), row));
        }
    }
    selected.sort_by_key(|(key, _)| *key);
    let mut text = String::new();
    for (_, row) in selected.into_iter().take(limit) {
        writeln!(text, "{row}")?;
    }
    Ok(text)
}

#[test]
fn a_page_boundary_does_not_drop_rows_with_one_sort_key() -> Result<()> {
    scenario(
        "a_page_boundary_does_not_drop_rows_with_one_sort_key",
        |now| {
            let earlier = row(
                now - TimeDelta::minutes(4),
                "stream",
                "unrelated",
                "workflow_run",
                Value::Null,
            );
            let first = commented(now);
            let second = row(
                now - TimeDelta::minutes(2),
                "issue.7.comment.8",
                "delivery-second",
                "issue_comment",
                json!({"action":"created","issue":{"number":7},"repository":repository(),
                "comment":comment(9, &stamp(now - TimeDelta::minutes(3)))}),
            );
            let mut rows = vec![earlier; 19_999];
            rows.extend([first, second]);
            (live(now), rows)
        },
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([
                    format!("{STREAM}#7/comment/8"),
                    format!("{STREAM}#7/comment/9")
                ])
            );
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn quiet_repository_costs_no_request() -> Result<()> {
    scenario(
        "quiet_repository_costs_no_request",
        |now| (live(now), Vec::new()),
        |now| {
            let (request, git) = fixture(now)?;
            let config = config(vec![42], 60, 0);
            let first = run(&git, &request, &config)?;
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert!(second.records.is_empty());
            assert!(git.get_log.borrow().is_empty());
            assert!(git.graphql_log.borrow().is_empty());
            assert_eq!(*git.installations_called.borrow(), [42]);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn overlap_dedupes_across_runs() -> Result<()> {
    let stderr = scenario(
        "overlap_dedupes_across_runs",
        |now| (live(now), vec![commented(now)]),
        |now| {
            let (request, git) = fixture(now)?;
            let config = config(vec![42], 60, 0);
            let first = run(&git, &request, &config)?;
            assert_eq!(first.records.len(), 1);
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert!(
                second.records.is_empty(),
                "overlap redelivered a stored record"
            );
            assert!(git.get_log.borrow().is_empty());
            Ok(())
        },
    )?;
    if std::env::var(CHILD).is_err() {
        assert!(stderr.contains("events=1 rest=0"), "{stderr}");
        assert!(
            stderr.contains("events=0 rest=0"),
            "a seen key reached projection: {stderr}"
        );
    }
    Ok(())
}

#[test]
fn review_late_row_with_a_timestamp_before_the_published_cursor() -> Result<()> {
    scenario(
        "review_late_row_with_a_timestamp_before_the_published_cursor",
        |now| {
            (
                live(now),
                vec![row(
                    now - TimeDelta::minutes(2),
                    "issue.7.comment",
                    "late",
                    "issue_comment",
                    json!({"action":"created","issue":{"number":7},"repository":repository(),
                   "comment":comment(8, &stamp(now - TimeDelta::minutes(4)))}),
                )],
            )
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            request.window_end = now - TimeDelta::minutes(3);
            let config = config(vec![42], 60, 0);
            let first = run(&git, &request, &config)?;
            assert!(first.records.is_empty());
            assert_eq!(cursor_of(&first, STREAM)?, Some(stamp(request.window_end)));
            let mut second = next_request(&request, &first)?;
            second.window_end = now;
            let second = run(&git, &second, &config)?;
            assert_eq!(
                pointers(&second),
                BTreeSet::from([format!("{STREAM}#7/comment/8")])
            );
            assert!(git.get_log.borrow().is_empty());
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn review_sub_issue_delivery_reads_the_parent_in_its_repository() -> Result<()> {
    scenario(
        "review_sub_issue_delivery_reads_the_parent_in_its_repository",
        |now| {
            (
                live(now),
                vec![row(
                    now - TimeDelta::minutes(2),
                    "issue.7.sub_issue",
                    "parent",
                    "sub_issues",
                    json!({"action":"sub_issue_added","repository":repository(),"parent_issue":issue(7, &stamp(now - TimeDelta::minutes(3)))}),
                )],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(pointers(&read), BTreeSet::from([format!("{STREAM}#7")]));
            assert!(git.get_log.borrow().is_empty());
            Ok(())
        },
    )?;
    Ok(())
}

/// The lane keeps an hour here, so a cursor 45 minutes behind the window is inside it: the run
/// reads the lane from the cursor and polls no GitHub feed. The comment 44 minutes back is
/// found only by a read that starts at the cursor, not 40 minutes back.
#[test]
fn a_cursor_45_minutes_behind_reads_the_lane_not_rest() -> Result<()> {
    scenario(
        "a_cursor_45_minutes_behind_reads_the_lane_not_rest",
        |now| {
            let early = now - TimeDelta::minutes(44);
            let early_comment = row(
                early,
                "issue.7.comment.9",
                "delivery-comment-early",
                "issue_comment",
                json!({"action":"created", "issue":{"number":7}, "repository":repository(),
                    "installation":{"id":42}, "comment":comment(9, &stamp(early))}),
            );
            (live(now), vec![early_comment, commented(now)])
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            request
                .cursors
                .insert(STREAM.to_owned(), stamp(now - TimeDelta::minutes(45)));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([
                    format!("{STREAM}#7/comment/8"),
                    format!("{STREAM}#7/comment/9")
                ])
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

/// Each lane query: where it starts, where it ends, and the owners it reads.
type LaneRead = (DateTime<Utc>, DateTime<Utc>, BTreeSet<String>);

/// A live lane that keeps six hours and holds no delivery, and records each query.
struct RecordingLane {
    to: DateTime<Utc>,
    reads: std::cell::RefCell<Vec<LaneRead>>,
}

impl Lane for RecordingLane {
    fn bounds(&self, _now: DateTime<Utc>) -> Result<Liveness> {
        Ok(Liveness::Live(Window {
            oldest: self.to - TimeDelta::hours(6),
            to: self.to,
        }))
    }

    fn window(
        &self,
        window: Window,
        from: DateTime<Utc>,
        owners: BTreeSet<String>,
    ) -> Result<Batch> {
        self.reads.borrow_mut().push((from, window.to, owners));
        Ok(Batch::default())
    }

    fn name(&self) -> &'static str {
        "a recording lane"
    }
}

/// One repository three hours behind does not widen the read of the others: their owners'
/// query starts at their own watermark, and the repository behind reads one bounded hour of
/// its owner's deliveries, to which its cursor moves.
#[test]
fn a_repository_hours_behind_reads_a_bounded_span_of_its_owner_alone() -> Result<()> {
    let now = Utc::now()
        .with_nanosecond(0)
        .context("rounding the test clock")?;
    let (mut request, mut git) = fixture(now)?;
    let behind = Repo {
        id: 125,
        ..repo("other-org", "behind")
    };
    let behind_stream = stream_id(&behind);
    let lagging = now - TimeDelta::hours(3);
    request
        .cursors
        .insert(behind_stream.clone(), stamp(lagging));
    git.repos.entry(42).or_default().push(behind);
    let lane = RecordingLane {
        to: now,
        reads: std::cell::RefCell::new(Vec::new()),
    };
    let read = run_reading(&git, &request, &config(vec![42], 60, 0), &lane)?;

    let watermark = now - TimeDelta::minutes(5);
    assert_eq!(
        *lane.reads.borrow(),
        vec![
            (
                watermark - OVERLAP,
                now,
                BTreeSet::from(["example-org".to_owned(), "other-org".to_owned()])
            ),
            (
                lagging - OVERLAP,
                lagging + CATCH_UP,
                BTreeSet::from(["other-org".to_owned()])
            ),
        ]
    );
    assert_eq!(
        cursor_of(&read, &behind_stream)?,
        Some(stamp(lagging + CATCH_UP))
    );
    assert_eq!(cursor_of(&read, STREAM)?, Some(stamp(now)));
    assert!(
        !git.get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/issues")),
        "{:?}",
        git.get_log.borrow()
    );
    Ok(())
}

/// A cursor older than the lane's first row is the one case the lane cannot serve: that
/// repository is read once through the REST feed.
#[test]
fn a_cursor_before_the_lane_is_backfilled_through_rest() -> Result<()> {
    scenario(
        "a_cursor_before_the_lane_is_backfilled_through_rest",
        |now| (live(now), vec![commented(now)]),
        |now| {
            let (mut request, git) = fixture(now)?;
            let older = stamp(now - TimeDelta::hours(2));
            let task = repo("example-org", "tasks");
            let feed = issues_url(&api_base(), &task, &older);
            request.cursors.insert(STREAM.to_owned(), older);
            git.page(&feed, page(Vec::new()));
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert!(read.records.is_empty());
            assert_eq!(*git.get_log.borrow(), [feed, head_url(&api_base(), &task)]);
            Ok(())
        },
    )?;
    Ok(())
}

/// `CTX_GITHUB_EVENTS` no longer picks a path: unset, or set to `shadow`, the run reads the
/// lane and polls no GitHub feed.
#[test]
fn ctx_github_events_unset_reads_the_lane() -> Result<()> {
    reads_the_lane_whatever_the_setting("ctx_github_events_unset_reads_the_lane", None)
}

#[test]
fn ctx_github_events_shadow_reads_the_lane() -> Result<()> {
    reads_the_lane_whatever_the_setting("ctx_github_events_shadow_reads_the_lane", Some("shadow"))
}

fn reads_the_lane_whatever_the_setting(name: &str, setting: Option<&str>) -> Result<()> {
    scenario_mode(
        name,
        setting,
        |now| (live(now), vec![commented(now)]),
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{STREAM}#7/comment/8")])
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

#[test]
fn stale_store_holds_the_cursor() -> Result<()> {
    stale_response("stale_store_holds_the_cursor", true)
}

#[test]
fn null_newest_holds_the_cursor() -> Result<()> {
    stale_response("null_newest_holds_the_cursor", false)
}

fn stale_response(name: &str, has_row: bool) -> Result<()> {
    let stderr = scenario(
        name,
        |now| (has_row.then(|| now - TimeDelta::minutes(11)), Vec::new()),
        stale,
    )?;
    if std::env::var(CHILD).is_err() {
        assert!(
            stderr.contains("ctx fetch: source github: stale since"),
            "{stderr}"
        );
    }
    Ok(())
}

fn stale(now: DateTime<Utc>) -> Result<()> {
    let (request, git) = fixture(now)?;
    let read = run(&git, &request, &config(vec![42], 60, 0))?;
    assert!(read.records.is_empty());
    assert_eq!(
        cursor_of(&read, STREAM)?.as_ref(),
        request.cursors.get(STREAM)
    );
    assert!(git.get_log.borrow().is_empty());
    Ok(())
}

fn pull(now: DateTime<Utc>) -> Value {
    json!({"number":9, "state":"open", "title":"Example change", "body":"A small change.",
        "created_at":stamp(now - TimeDelta::minutes(3)),
        "updated_at":stamp(now - TimeDelta::minutes(3)), "html_url":"https://github.com/example-org/tasks/pull/9",
        "user":{"login":"a-dev", "id":12, "type":"User"}, "assignees":[{"login":"a-dev"}],
        "base":{"ref":"main"}, "head":{"sha":AFTER}})
}

fn pull_rest(now: DateTime<Utc>) -> Value {
    json!({"number":9, "state":"open", "title":"Example change", "body":"A small change.",
        "updated_at":stamp(now - TimeDelta::minutes(3)), "html_url":"https://github.com/example-org/tasks/pull/9",
        "user":{"login":"a-dev", "id":12, "type":"User"}, "assignees":[{"login":"a-dev"}],
        "pull_request":{"url":"https://api.github.com/repos/example-org/tasks/pulls/9"}})
}

fn pull_row(now: DateTime<Utc>) -> Value {
    row(
        now - TimeDelta::minutes(2),
        "pr.9",
        "pull",
        "pull_request",
        json!({"action":"opened",
        "number":9, "repository":repository(), "pull_request":pull(now)}),
    )
}

fn built_json(built: Built) -> Result<Value> {
    let Built::Record(record) = built else {
        return Err(anyhow!("REST fixture did not build a record"));
    };
    Ok(serde_json::to_value(record)?)
}

#[test]
fn pull_request_event_equals_rest_issue_record() -> Result<()> {
    scenario(
        "pull_request_event_equals_rest_issue_record",
        |now| (live(now), vec![pull_row(now)]),
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_eq!(
                serde_json::to_value(read.records)?,
                json!([built_json(issue_built(
                    &pull_rest(now),
                    &repo("example-org", "tasks"),
                    "github",
                    now
                ))?])
            );
            Ok(())
        },
    )?;
    Ok(())
}

fn review(now: DateTime<Utc>, state: &str) -> Value {
    json!({"id":10,"state":state,"submitted_at":stamp(now - TimeDelta::minutes(3)),"body":"Looks good.",
        "html_url":"https://github.com/example-org/tasks/pull/9#pullrequestreview-10",
        "user":{"id":13,"login":"a-reviewer","type":"User"}})
}

fn push_body(now: DateTime<Utc>) -> Value {
    json!({
        "before":BEFORE, "after":AFTER, "ref":"refs/heads/main",
        "size":1, "distinct_size":1, "forced":false,
        "compare":format!("https://github.com/example-org/tasks/compare/{BEFORE}...{AFTER}"),
        "commits":[{
            "id":AFTER, "timestamp":stamp(now - TimeDelta::minutes(3)),
            "message":format!("commit {AFTER}"), "author":{"name":"Ada","username":"ada"},
            "url":format!("https://github.com/example-org/tasks/commit/{AFTER}"),
            "added":[], "removed":[], "modified":["README.md"]
        }]
    })
}

#[test]
#[allow(clippy::too_many_lines)] // Keep the fixture inputs beside their independent REST equivalents.
fn records_equal_rest_records() -> Result<()> {
    scenario(
        "records_equal_rest_records",
        |now| {
            let written = now - TimeDelta::minutes(2);
            let changed = stamp(now - TimeDelta::minutes(3));
            let payload = |body: Value| with_field(body, "repository", repository());
            (
                live(now),
                vec![
                    commented(now),
                    row(
                        written,
                        "issue.7",
                        "issue",
                        "issues",
                        payload(json!({"action":"opened","issue":issue(7, &changed)})),
                    ),
                    row(
                        written,
                        "pr.9.review.10",
                        "review",
                        "pull_request_review",
                        payload(
                            json!({"action":"submitted","pull_request":pull(now),"review":review(now, "approved")}),
                        ),
                    ),
                    row(
                        written,
                        "pr.9.comment.11",
                        "review-comment",
                        "pull_request_review_comment",
                        payload(
                            json!({"action":"created","pull_request":pull(now),"comment":comment(11, &changed)}),
                        ),
                    ),
                    row(
                        written,
                        "push.branch.main",
                        "push",
                        "push",
                        payload(push_body(now)),
                    ),
                    row(
                        written,
                        "issue.7.comment.12",
                        "new-comment",
                        "issue_comment",
                        payload(
                            json!({"action":"created","issue":{"number":7},"comment":comment(12, &changed)}),
                        ),
                    ),
                    row(
                        written,
                        "issue.7.comment.12",
                        "deleted-comment",
                        "issue_comment",
                        payload(
                            json!({"action":"deleted","issue":{"number":7},"comment":comment(12, &changed)}),
                        ),
                    ),
                ],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let task = repo("example-org", "tasks");
            let changed = stamp(now - TimeDelta::minutes(3));
            let rest_commit = with_field(
                commit(AFTER, &changed),
                "html_url",
                json!(format!(
                    "https://github.com/example-org/tasks/commit/{AFTER}"
                )),
            );
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            let by_pointer = |records: Vec<Value>| -> BTreeMap<String, Value> {
                records
                    .into_iter()
                    .map(|record| {
                        (
                            record
                                .get("pointer")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            record,
                        )
                    })
                    .collect()
            };
            assert_eq!(read.records.len(), 5);
            assert_eq!(
                by_pointer(serde_json::from_value(serde_json::to_value(read.records)?)?),
                by_pointer(vec![
                    built_json(issue_built(&issue(7, &changed), &task, "github", now))?,
                    built_json(comment_built(
                        &comment(8, &changed),
                        &task,
                        "github",
                        7,
                        now
                    ))?,
                    built_json(review_built(
                        &review(now, "APPROVED"),
                        &task,
                        "github",
                        9,
                        now
                    ))?,
                    built_json(review_comment_built(
                        &comment(11, &changed),
                        &task,
                        "github",
                        9,
                        now
                    ))?,
                    built_json(commit_built(&rest_commit, &task, "github", now))?,
                ])
            );
            assert!(git.get_log.borrow().is_empty());
            Ok(())
        },
    )?;
    Ok(())
}

#[derive(Clone, Copy)]
enum BodyRow {
    Full,
    Slim,
    Copy,
}

fn delivery_body_rows(now: DateTime<Utc>, kind: BodyRow) -> [Value; 3] {
    let changed = stamp(now - TimeDelta::minutes(3));
    let [pull, review, push] = if matches!(kind, BodyRow::Slim) {
        let pull = json!({"number":9, "state":"open", "updated_at":changed,
            "assignees":[{"login":"a-dev"}], "base":{"ref":"main"}, "head":{"sha":AFTER}});
        [
            json!({"action":"opened", "number":9, "pull_request":pull}),
            json!({"action":"submitted", "pull_request":pull,
                "review":{"id":10, "state":"approved", "submitted_at":changed,
                    "user":{"id":13, "login":"a-reviewer", "type":"User"}}}),
            json!({"before":BEFORE, "after":AFTER, "ref":"refs/heads/main",
                "size":1, "distinct_size":1, "forced":false,
                "commits":[{"added":[], "removed":[], "modified":["README.md"]}]}),
        ]
    } else {
        [
            json!({"action":"opened", "number":9, "pull_request":pull(now)}),
            json!({"action":"submitted", "pull_request":pull(now),
                "review":review(now, "approved")}),
            push_body(now),
        ]
    };
    [
        ("pr.9", "pull", "pull_request", pull),
        ("pr.9.review.10", "review", "pull_request_review", review),
        ("push.branch.main", "push", "push", push),
    ]
    .map(|(subject, key, event, body)| {
        row(
            now - TimeDelta::minutes(2),
            if matches!(kind, BodyRow::Copy) {
                "body"
            } else {
                subject
            },
            key,
            event,
            with_field(body, "repository", repository()),
        )
    })
}

fn rows_with_body_copy(now: DateTime<Utc>, copy_delay: TimeDelta) -> Vec<Value> {
    let copy_at = now - TimeDelta::minutes(2) + copy_delay;
    delivery_body_rows(now, BodyRow::Slim)
        .into_iter()
        .chain(delivery_body_rows(now, BodyRow::Copy).map(|copy| {
            with_field(
                copy,
                "written_at_text",
                json!(copy_at.format("%Y-%m-%d %H:%M:%S%.3f").to_string()),
            )
        }))
        .collect()
}

fn assert_delivery_records(read: &SourceOutcome) {
    let mut records: Vec<_> = read
        .records
        .iter()
        .map(|record| {
            (
                record.pointer.as_str(),
                record.title.as_deref(),
                record.text.as_str(),
                record.url.as_deref(),
                record.author.as_deref(),
            )
        })
        .collect();
    records.sort_unstable();
    assert_eq!(
        records,
        [
            (
                "github:example-org/tasks#9",
                Some("Example change"),
                "A small change.",
                Some("https://github.com/example-org/tasks/pull/9"),
                Some("a-dev"),
            ),
            (
                "github:example-org/tasks#9/review/10",
                None,
                "Looks good.",
                Some("https://github.com/example-org/tasks/pull/9#pullrequestreview-10"),
                Some("a-reviewer"),
            ),
            (
                "github:example-org/tasks@bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                None,
                "commit bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                Some("https://github.com/example-org/tasks/commit/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
                Some("Ada"),
            ),
        ]
    );
}

fn assert_no_delivery_requests(git: &FakeGithub) {
    assert!(
        git.get_log.borrow().is_empty(),
        "{:?}",
        git.get_log.borrow()
    );
    assert!(
        git.graphql_log.borrow().is_empty(),
        "{:?}",
        git.graphql_log.borrow()
    );
}

fn reads_full_body_records(
    name: &str,
    rows: impl FnOnce(DateTime<Utc>) -> Vec<Value>,
) -> Result<()> {
    scenario(
        name,
        |now| (live(now), rows(now)),
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert_delivery_records(&read);
            assert_no_delivery_requests(&git);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn delivery_body_copy_before_slim_rows_preserves_records() -> Result<()> {
    reads_full_body_records(
        "delivery_body_copy_before_slim_rows_preserves_records",
        |now| rows_with_body_copy(now, TimeDelta::zero()),
    )
}

#[test]
fn delivery_body_copy_after_slim_rows_preserves_records() -> Result<()> {
    reads_full_body_records(
        "delivery_body_copy_after_slim_rows_preserves_records",
        |now| rows_with_body_copy(now, TimeDelta::seconds(1)),
    )
}

#[test]
fn delivery_body_copy_in_later_window_preserves_records() -> Result<()> {
    scenario(
        "delivery_body_copy_in_later_window_preserves_records",
        |now| (live(now), rows_with_body_copy(now, TimeDelta::seconds(1))),
        |now| {
            let (mut request, git) = fixture(now)?;
            let config = config(vec![42], 60, 0);
            request.window_end = now - TimeDelta::minutes(2);
            let first = run(&git, &request, &config)?;
            let cursor = cursor_of(&first, STREAM)?.context("first window published no cursor")?;
            let position = super::super::cursor_state::Position::read(
                Some(&cursor),
                request.window_end,
                request.backfill_hours,
            )?;
            assert_eq!(position.stored, request.window_end);
            let mut next = next_request(&request, &first)?;
            next.window_end = now;
            let second = run(&git, &next, &config)?;
            assert_eq!(
                [first.records.len(), second.records.len()],
                [0, 3],
                "record counts before and after the body copies arrive",
            );
            assert_delivery_records(&second);
            assert_no_delivery_requests(&git);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn delivery_body_slim_rows_alone_make_no_records() -> Result<()> {
    scenario(
        "delivery_body_slim_rows_alone_make_no_records",
        |now| (live(now), delivery_body_rows(now, BodyRow::Slim).into()),
        |now| {
            let (request, git) = fixture(now)?;
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            assert!(read.records.is_empty(), "{:?}", pointers(&read));
            assert_no_delivery_requests(&git);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn delivery_body_full_rows_alone_preserve_records() -> Result<()> {
    reads_full_body_records("delivery_body_full_rows_alone_preserve_records", |now| {
        delivery_body_rows(now, BodyRow::Full).into()
    })
}

/// This test binary, set to run only the test `name` of this module, for a child that reads
/// the environment it is given.
fn child(name: &str) -> Result<std::process::Command> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    command.args([
        "--exact",
        &format!(
            "{}::{name}",
            module_path!().trim_start_matches("ctx_memory::")
        ),
        "--nocapture",
    ]);
    Ok(command)
}

const IDENTITY: &str = "/computeMetadata/v1/instance/service-accounts/default/identity";
const TOKEN: &str = "fake-identity-token";
const AUDIENCE: &str = "CTX_GITHUB_EVENTS_AUDIENCE";
const ADDRESS: &str = "CTX_GITHUB_EVENTS_ADDRESS";

/// A request one of the [`Fakes`] received: its `Authorization` and `Metadata-Flavor` headers
/// and its query.
struct Received {
    authorization: Option<String>,
    flavor: Option<String>,
    query: BTreeMap<String, String>,
}

type Log = Arc<Mutex<Vec<Received>>>;

fn record(log: &Log, headers: &HeaderMap, query: Option<String>) {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    let query = reqwest::Url::parse(&format!(
        "http://example.invalid/?{}",
        query.unwrap_or_default()
    ))
    .map(|url| url.query_pairs().into_owned().collect())
    .unwrap_or_default();
    if let Ok(mut log) = log.lock() {
        log.push(Received {
            authorization: header("authorization"),
            flavor: header("metadata-flavor"),
            query,
        });
    }
}

/// One local server that is both the event store, answering every query at `/` with a live
/// bounds row, and the metadata server, answering [`IDENTITY`] with [`TOKEN`]. Each logs what
/// it received.
struct Fakes {
    _runtime: tokio::runtime::Runtime,
    address: std::net::SocketAddr,
    store: Log,
    metadata: Log,
}

impl Fakes {
    fn start() -> Result<Self> {
        let now = Utc::now();
        let layout = "%Y-%m-%d %H:%M:%S%.3f";
        let bounds = format!(
            "{}\n",
            json!({"newest": (now - TimeDelta::seconds(90)).format(layout).to_string(),
            "oldest": (now - TimeDelta::hours(1)).format(layout).to_string()})
        );
        let store = Log::default();
        let metadata = Log::default();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))?;
        let address = listener.local_addr()?;
        let (to_store, to_metadata) = (Arc::clone(&store), Arc::clone(&metadata));
        let server = Router::new()
            .route(
                "/",
                post(move |headers: HeaderMap, RawQuery(query): RawQuery| {
                    record(&to_store, &headers, query);
                    let bounds = bounds.clone();
                    async move { bounds }
                }),
            )
            .route(
                IDENTITY,
                get(move |headers: HeaderMap, RawQuery(query): RawQuery| {
                    record(&to_metadata, &headers, query);
                    async move { TOKEN }
                }),
            );
        runtime.spawn(async move { axum::serve(listener, server).await });
        Ok(Self {
            _runtime: runtime,
            address,
            store,
            metadata,
        })
    }

    /// Runs the test `name` in a child that reads the store's bounds with `environment`, the
    /// metadata server this one, and no other event-store setting.
    fn read(&self, name: &str, environment: &[(&str, String)]) -> Result<()> {
        let output = child(name)?
            .env(CHILD, stamp(Utc::now()))
            .env("GCE_METADATA_HOST", self.address.to_string())
            .env_remove("CTX_GITHUB_EVENTS_URL")
            .env_remove("CTX_GITHUB_EVENTS_PROXY")
            .env_remove(AUDIENCE)
            .env_remove(ADDRESS)
            .envs(
                environment
                    .iter()
                    .map(|(name, value)| (*name, value.as_str())),
            )
            .output()?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8(output.stderr)?;
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}{stderr}"
        );
        Ok(())
    }

    fn url(&self) -> String {
        format!("http://{}/", self.address)
    }

    /// The `Authorization` header of each query the store received, oldest first.
    fn authorizations(&self) -> Result<Vec<Option<String>>> {
        Ok(self
            .store
            .lock()
            .map_err(|_| anyhow!("the event store's log was poisoned"))?
            .iter()
            .map(|received| received.authorization.clone())
            .collect())
    }
}

/// The child's side of the tests below: the store loads, and two reads of its bounds find it
/// live, so a token minted for the first must serve the second.
fn reads_bounds_twice() -> Result<()> {
    let store = Store::load()?;
    for _ in 0..2 {
        assert!(matches!(store.bounds(Utc::now())?, Liveness::Live(_)));
    }
    Ok(())
}

#[test]
fn an_audience_sends_a_metadata_identity_token_to_the_store() -> Result<()> {
    if std::env::var(CHILD).is_ok() {
        return reads_bounds_twice();
    }
    let fakes = Fakes::start()?;
    fakes.read(
        "an_audience_sends_a_metadata_identity_token_to_the_store",
        &[
            ("CTX_GITHUB_EVENTS_URL", fakes.url()),
            (AUDIENCE, "event-store".to_owned()),
        ],
    )?;
    let bearer = Some(format!("Bearer {TOKEN}"));
    assert_eq!(fakes.authorizations()?, [bearer.clone(), bearer]);
    let metadata = fakes
        .metadata
        .lock()
        .map_err(|_| anyhow!("the metadata server's log was poisoned"))?;
    // One token serves both reads.
    assert_eq!(metadata.len(), 1);
    for received in metadata.iter() {
        assert_eq!(received.flavor.as_deref(), Some("Google"));
        assert_eq!(
            received.query,
            BTreeMap::from([
                ("audience".to_owned(), "event-store".to_owned()),
                ("format".to_owned(), "full".to_owned()),
            ])
        );
        assert_eq!(received.authorization, None);
    }
    Ok(())
}

#[test]
fn no_audience_sends_no_authorization() -> Result<()> {
    if std::env::var(CHILD).is_ok() {
        return reads_bounds_twice();
    }
    let fakes = Fakes::start()?;
    fakes.read(
        "no_audience_sends_no_authorization",
        &[("CTX_GITHUB_EVENTS_URL", fakes.url())],
    )?;
    assert_eq!(fakes.authorizations()?, [None::<String>, None]);
    assert!(fakes
        .metadata
        .lock()
        .map_err(|_| anyhow!("the metadata server's log was poisoned"))?
        .is_empty());
    Ok(())
}

/// A host name only the address setting resolves: `.invalid` never resolves in DNS.
#[test]
fn an_address_pins_the_store_host() -> Result<()> {
    if std::env::var(CHILD).is_ok() {
        return reads_bounds_twice();
    }
    let fakes = Fakes::start()?;
    let port = fakes.address.port();
    fakes.read(
        "an_address_pins_the_store_host",
        &[
            (
                "CTX_GITHUB_EVENTS_URL",
                format!("http://events.invalid:{port}/"),
            ),
            (ADDRESS, "127.0.0.1".to_owned()),
        ],
    )?;
    assert_eq!(fakes.authorizations()?.len(), 2);
    // An address with a port overrides the URL's port too.
    fakes.read(
        "an_address_pins_the_store_host",
        &[
            ("CTX_GITHUB_EVENTS_URL", "http://events.invalid/".to_owned()),
            (ADDRESS, format!("127.0.0.1:{port}")),
        ],
    )?;
    assert_eq!(fakes.authorizations()?.len(), 4);
    Ok(())
}

#[test]
fn an_address_that_is_not_an_ip_is_refused() -> Result<()> {
    if std::env::var(CHILD).is_ok() {
        let error = Store::load()
            .err()
            .context("an address that is not an IP was accepted")?;
        assert!(format!("{error:#}").contains(ADDRESS), "{error:#}");
        return Ok(());
    }
    let fakes = Fakes::start()?;
    for address in [
        "events.example.org",
        "127.0.0.1:port",
        "",
        "127.0.0.1:443:1",
    ] {
        fakes.read(
            "an_address_that_is_not_an_ip_is_refused",
            &[
                ("CTX_GITHUB_EVENTS_URL", fakes.url()),
                (ADDRESS, address.to_owned()),
            ],
        )?;
    }
    assert_eq!(fakes.authorizations()?, Vec::<Option<String>>::new());
    Ok(())
}

/// Without `CTX_GITHUB_EVENTS_URL` no store loads, and the error names the setting.
#[test]
fn no_url_is_refused() -> Result<()> {
    if std::env::var(CHILD).is_ok() {
        let error = Store::load()
            .err()
            .context("a store loaded without CTX_GITHUB_EVENTS_URL")?;
        assert!(
            format!("{error:#}").contains("CTX_GITHUB_EVENTS_URL"),
            "{error:#}"
        );
        return Ok(());
    }
    let fakes = Fakes::start()?;
    fakes.read("no_url_is_refused", &[])?;
    assert_eq!(fakes.authorizations()?, Vec::<Option<String>>::new());
    Ok(())
}

const PERSON_LOGIN: &str = "example-person";

fn quiet_repository() -> Value {
    json!({"id":124, "name":"quiet", "full_name":"example-org/quiet",
        "default_branch":"main", "owner":{"login":"example-org"}})
}

/// A delivery on `subject`, the full subject after `notifications.github.`.
fn delivery(at: DateTime<Utc>, subject: &str, key: &str, event: &str, body: Value) -> Value {
    with_field(
        row(at, "unused", key, event, body),
        "subject",
        json!(format!("notifications.github.{subject}")),
    )
}

fn watching_config() -> GithubConfig {
    GithubConfig {
        person_login: Some(PERSON_LOGIN.to_owned()),
        ..config(vec![42], 60, 0)
    }
}

fn watching(request: &FetchRequest, file: &Value) -> Result<()> {
    std::fs::write(request.state_dir.join("watch.json"), file.to_string())?;
    Ok(())
}

/// How many item-fact queries asked GitHub for `number` in `name` of example-org.
fn item_reads(git: &FakeGithub, name: &str, number: u64) -> usize {
    git.graphql_log
        .borrow()
        .iter()
        .filter(|request| {
            request["query"]
                .as_str()
                .is_some_and(|query| query.contains("issueOrPullRequest"))
                && request.pointer("/variables/n").and_then(Value::as_str) == Some(name)
                && request["variables"].as_object().is_some_and(|variables| {
                    variables
                        .iter()
                        .any(|(key, value)| key.starts_with('i') && value.as_u64() == Some(number))
                })
        })
        .count()
}

/// Pull request `number` of `repository` (`owner/name`) as GitHub answers its facts: open and
/// waiting on the person's review.
fn waiting_pull(git: &FakeGithub, repository: &str, number: u64) {
    use super::requests::{actor, asked, fact_pull, to_person};
    git.items.borrow_mut().insert(
        format!("{repository}#{number}"),
        fact_pull(
            number,
            "OPEN",
            vec![to_person(false)],
            vec![asked(&actor("User", "example-reviewer"))],
        ),
    );
}

/// When the store wrote the comment on issue `issue` that [`grown_windows`] reads: issues 101
/// to 125 a second apart nine minutes ago, and 126, 127 and 128 six, four and two minutes ago.
fn grown_written(now: DateTime<Utc>, issue: u64) -> DateTime<Utc> {
    match issue {
        126 => now - TimeDelta::minutes(6),
        127 => now - TimeDelta::minutes(4),
        128 => now - TimeDelta::minutes(2),
        _ => {
            now - TimeDelta::minutes(9)
                + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
        }
    }
}

/// Four fetches from a cursor twelve minutes ago, each window one delivery longer than the one
/// before when its cursor does not move: the newest issue each window holds, and its end. The
/// first holds the comments on issues 101 to 125, more items than two fact queries read.
fn grown_windows(now: DateTime<Utc>) -> [(u64, DateTime<Utc>); 4] {
    [
        (125, now - TimeDelta::minutes(7)),
        (126, now - TimeDelta::minutes(5)),
        (127, now - TimeDelta::minutes(3)),
        (128, now - TimeDelta::seconds(100)),
    ]
}

/// What the fetches of [`fetch_grown`] gave: each one's cursor and whether it stopped, and the
/// pointer of every record any of them stored.
struct Grown {
    ends: Vec<(Option<String>, bool)>,
    seen: BTreeSet<String>,
}

/// The fetches of [`grown_windows`] of `stream`, from `request`, each after `before` has run
/// with the newest issue its window holds.
fn fetch_grown(
    now: DateTime<Utc>,
    git: &FakeGithub,
    mut request: TestRequest,
    config: &GithubConfig,
    stream: &str,
    before: impl Fn(u64),
) -> Result<Grown> {
    let mut grown = Grown {
        ends: Vec::new(),
        seen: BTreeSet::new(),
    };
    for (newest, end) in grown_windows(now) {
        before(newest);
        request.window_end = end;
        let read = run(git, &request, config)?;
        grown
            .ends
            .push((cursor_of(&read, stream)?, stopped_of(&read, stream)?));
        grown.seen.extend(pointers(&read));
        request = next_request(&request, &read)?;
    }
    Ok(grown)
}

/// Asserts that the fetches of [`fetch_grown`] of `repository` (`owner/name`) ended: each moved
/// its cursor to its window's end, and only the first stopped short. No message was lost: the
/// fetches stored each delivery's comment, read each issue's facts, and stored the waiting
/// requests of pull requests 101 and 125, which the first fetch's budget did not reach.
fn assert_grown_finished(now: DateTime<Utc>, git: &FakeGithub, repository: &str, grown: &Grown) {
    let cursors: Vec<_> = grown
        .ends
        .iter()
        .map(|(cursor, _)| cursor.clone())
        .collect();
    let ends: Vec<_> = grown_windows(now)
        .iter()
        .map(|(_, end)| Some(stamp(*end)))
        .collect();
    assert_eq!(cursors, ends, "each fetch's cursor");
    let name = repository
        .split_once('/')
        .map_or(repository, |(_, name)| name);
    for issue in 101..=128 {
        let comment = format!("github:{repository}#{issue}/comment/{}", 1000 + issue);
        assert!(grown.seen.contains(&comment), "{comment}: {:?}", grown.seen);
        assert!(item_reads(git, name, issue) >= 1, "#{issue}'s facts");
    }
    for number in [101, 125] {
        let request = format!("github:{repository}#{number}/review-request/");
        assert!(
            grown.seen.iter().any(|seen| seen.starts_with(&request)),
            "{request}: {:?}",
            grown.seen
        );
    }
    let stopped: Vec<_> = grown.ends.iter().map(|(_, stopped)| *stopped).collect();
    assert_eq!(stopped, [true, false, false, false], "stopped short");
}

/// An installed repository's deliveries that name more items than the fact budget covers do
/// not hold its window: the run stores the window's records and moves its cursor, and marks
/// each item the budget did not reach, which the next fetch reads beside its own deliveries'
/// items. A window that would otherwise grow by a delivery each fetch so ends, and loses no
/// message, and no item the first fetch read is read again.
#[test]
fn deliveries_past_the_fact_budget_move_the_cursor_and_are_read_next_fetch() -> Result<()> {
    scenario(
        "deliveries_past_the_fact_budget_move_the_cursor_and_are_read_next_fetch",
        |now| {
            let rows = (101..=128)
                .map(|issue| {
                    let at = grown_written(now, issue);
                    issue_comment(at, at - TimeDelta::seconds(5), issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            request
                .cursors
                .insert(STREAM.to_owned(), stamp(now - TimeDelta::minutes(12)));
            for number in [101, 125] {
                waiting_pull(&git, "example-org/tasks", number);
            }
            let config = GithubConfig {
                facts_query_budget: 2,
                ..watching_config()
            };
            let grown = fetch_grown(now, &git, request, &config, STREAM, |_| {})?;
            assert_grown_finished(now, &git, "example-org/tasks", &grown);
            // Two queries of ten items read 101 to 120; 121 to 125 wait on their marks.
            let reads: Vec<_> = [101, 120, 121, 125]
                .into_iter()
                .map(|number| item_reads(&git, "tasks", number))
                .collect();
            assert_eq!(reads, [1, 1, 1, 1], "fact reads of 101, 120, 121 and 125");
            Ok(())
        },
    )?;
    Ok(())
}

/// Issue `number` of `repository` (`owner/name`) as GitHub answers its facts: open, and
/// assigned to the person, which makes an assigned record but keeps it off the watch list once
/// read.
fn assigned_issue(git: &FakeGithub, repository: &str, number: u64) {
    use super::requests::{actor, REQUESTED};
    let page = json!({"hasNextPage": false, "hasPreviousPage": false});
    git.items.borrow_mut().insert(
        format!("{repository}#{number}"),
        json!({"__typename": "Issue", "number": number, "state": "OPEN",
            "title": format!("Task {number}"),
            "url": format!("https://github.com/{repository}/issues/{number}"),
            "assignees": {"pageInfo": page, "nodes": [{"login": PERSON_LOGIN}]},
            "timelineItems": {"pageInfo": page, "nodes": [{"__typename": "AssignedEvent",
                "createdAt": REQUESTED, "actor": actor("Bot", "example-implementer"),
                "assignee": {"__typename": "User", "login": PERSON_LOGIN}}]}}),
    );
}

/// A delivery of comment `1000 + issue` on `issue` of example-org/tasks, which the store wrote
/// at `written` and which changed at `changed`.
fn issue_comment(written: DateTime<Utc>, changed: DateTime<Utc>, issue: u64) -> Value {
    let id = 1000 + issue;
    row(
        written,
        &format!("issue.{issue}.comment.{id}"),
        &format!("delivery-{id}"),
        "issue_comment",
        json!({"action":"created", "issue":{"number":issue}, "repository":repository(),
            "installation":{"id":42}, "comment":comment(id, &stamp(changed))}),
    )
}

/// An installed repository's pull request whose facts a read leaves unread is read by the next
/// fetch, though no delivery of that fetch's window concerns it: the first window's cursor
/// moved on, and the source's state marks the item (`unread_items` in `state.json`). Each
/// case leaves another fact unread: a page of the head's check contexts past the fact budget, a page that
/// GitHub answers without the contexts, and an item query that GitHub does not answer.
#[test]
fn an_item_whose_facts_a_read_leaves_unread_is_read_by_the_next_fetch() -> Result<()> {
    use super::requests::{changed, fact_head, owner_pull, HEAD};
    scenario(
        "an_item_whose_facts_a_read_leaves_unread_is_read_by_the_next_fetch",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let rows = vec![issue_comment(written, written - TimeDelta::seconds(5), 51)];
            (live(now), rows)
        },
        |now| {
            // Each case: the fact budget, whether GitHub answers no fact query of the first
            // fetch, and the reason the first fetch's warning names. The item query and the
            // head query take two queries; the head's second page of contexts takes a third.
            let cases = [
                (2, false, "reason=graphql-budget"),
                (3, false, "reason=incomplete-facts"),
                (2, true, "reason=unanswered-query"),
            ];
            let mut missed = Vec::new();
            for (budget, unanswered, reason) in cases {
                let (mut request, git) = fixture(now)?;
                let config = GithubConfig {
                    facts_query_budget: budget,
                    ..watching_config()
                };
                let key = "example-org/tasks#51".to_owned();
                git.items.borrow_mut().insert(key.clone(), owner_pull(51));
                let head = changed(
                    fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
                    "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo",
                    json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"}),
                )?;
                git.heads.borrow_mut().insert(key, head);
                if unanswered {
                    git.fact_errors
                        .replace(Some(json!([{"message": "Something went wrong"}])));
                }
                request.window_end = now - TimeDelta::minutes(3);
                let first = run(&git, &request, &config)?;
                git.fact_errors.replace(None);
                let moved = cursor_of(&first, STREAM)? == Some(stamp(request.window_end));
                let warned = first.warnings.iter().any(|warning| {
                    warning.stream.as_deref() == Some(STREAM) && warning.message.contains(reason)
                });
                let mut next = next_request(&request, &first)?;
                next.window_end = now - TimeDelta::seconds(100);
                run(&git, &next, &config)?;
                let reads = item_reads(&git, "tasks", 51);
                if !(moved && warned && reads == 2) {
                    missed.push(format!(
                        "{reason}: cursor moved {moved}, warned {warned}, {reads} read(s): {:?}",
                        first.warnings
                    ));
                }
            }
            assert!(missed.is_empty(), "{missed:#?}");
            Ok(())
        },
    )?;
    Ok(())
}

/// A list longer than the one page the item query asks for marks nothing: every later read asks
/// for the same page. A field GitHub answered null may be filled next time, so it is marked.
/// Pull requests 61 and 62 wait on the person alone as code owner; GitHub cuts 61's timeline
/// short and answers 62's assignees null. Both stay on the watch list, and only 62 is marked.
#[test]
fn a_list_longer_than_its_page_marks_nothing_and_a_null_field_marks() -> Result<()> {
    use super::requests::{changed, owner_pull};
    scenario(
        "a_list_longer_than_its_page_marks_nothing_and_a_null_field_marks",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let rows = [61, 62]
                .into_iter()
                .map(|issue| issue_comment(written, written - TimeDelta::seconds(5), issue))
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            let cut = changed(
                owner_pull(61),
                "/timelineItems/pageInfo",
                json!({"hasNextPage": false, "hasPreviousPage": true}),
            )?;
            let null = changed(owner_pull(62), "/assignees", Value::Null)?;
            git.items.borrow_mut().extend([
                ("example-org/tasks#61".to_owned(), cut),
                ("example-org/tasks#62".to_owned(), null),
            ]);
            request.window_end = now - TimeDelta::minutes(3);
            let read = run(&git, &request, &watching_config())?;
            assert_eq!(
                (
                    cursor_of(&read, STREAM)?,
                    marked(&request, STREAM)?,
                    super::requests::watched_numbers(&request)?
                ),
                (
                    Some(stamp(request.window_end)),
                    BTreeSet::from([62]),
                    vec![61, 62]
                ),
                "the cursor, the marks and the watch list"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A head whose list of latest reviews is longer than the one page the head query asks for
/// marks nothing either: every later head read asks for the same page. A list GitHub answered
/// null may be filled next time, so it is marked. Pull requests 61 and 62 wait on the person
/// alone as code owner; GitHub cuts 61's latest reviews short and answers 62's null. The run
/// reads both heads, both stay on the watch list, and only 62 is marked.
#[test]
fn a_review_list_longer_than_its_page_marks_nothing_and_a_null_one_marks() -> Result<()> {
    use super::requests::{changed, fact_head, owner_pull, HEAD};
    scenario(
        "a_review_list_longer_than_its_page_marks_nothing_and_a_null_one_marks",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let rows = [61, 62]
                .into_iter()
                .map(|issue| issue_comment(written, written - TimeDelta::seconds(5), issue))
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            let head = || fact_head(HEAD, "COMPLETED", Some("SUCCESS"));
            let cut = changed(
                head(),
                "/latestOpinionatedReviews/pageInfo/hasNextPage",
                json!(true),
            )?;
            let null = changed(head(), "/latestOpinionatedReviews", Value::Null)?;
            for (number, head) in [(61, cut), (62, null)] {
                let key = format!("example-org/tasks#{number}");
                git.items
                    .borrow_mut()
                    .insert(key.clone(), owner_pull(number));
                git.heads.borrow_mut().insert(key, head);
            }
            request.window_end = now - TimeDelta::minutes(3);
            let read = run(&git, &request, &watching_config())?;
            assert_eq!(
                (
                    cursor_of(&read, STREAM)?,
                    [61, 62].map(|number| served::head_reads(&git, "tasks", number)),
                    marked(&request, STREAM)?,
                    super::requests::watched_numbers(&request)?
                ),
                (
                    Some(stamp(request.window_end)),
                    [1, 1],
                    BTreeSet::from([62]),
                    vec![61, 62]
                ),
                "the cursor, the head reads of 61 and 62, the marks and the watch list"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A branch whose rules are longer than the one page the rules read asks for marks nothing:
/// every later read asks for the same page. Rules GitHub answered without a field may be read
/// in full next time, so they mark. Pull request 61, on `main`, and 62, on `release`, wait on
/// the person alone as code owner; GitHub answers `main`'s rules with a next page, and
/// `release`'s with a rule that lacks its parameters. Both stay on the watch list, and only 62
/// is marked.
#[test]
fn a_rule_list_longer_than_its_page_marks_nothing_and_a_rule_without_a_field_marks() -> Result<()> {
    use super::requests::{changed, owner_pull};
    scenario(
        "a_rule_list_longer_than_its_page_marks_nothing_and_a_rule_without_a_field_marks",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let rows = [61, 62]
                .into_iter()
                .map(|issue| issue_comment(written, written - TimeDelta::seconds(5), issue))
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            let rules = |branch: &str| {
                format!(
                    "{}/repos/example-org/tasks/rules/branches/{branch}?per_page=100",
                    api_base()
                )
            };
            let rule =
                json!({"type":"pull_request","parameters":{"require_code_owner_review":true}});
            let mut cut = page(vec![rule]);
            cut.next = Some(format!("{}&page=2", rules("main")));
            git.page(&rules("main"), cut);
            git.page(
                &rules("release"),
                page(vec![json!({"type":"pull_request"})]),
            );
            let release = changed(owner_pull(62), "/baseRefName", json!("release"))?;
            git.items.borrow_mut().extend([
                ("example-org/tasks#61".to_owned(), owner_pull(61)),
                ("example-org/tasks#62".to_owned(), release),
            ]);
            request.window_end = now - TimeDelta::minutes(3);
            let read = run(&git, &request, &watching_config())?;
            let rule_reads = |branch: &str| {
                git.get_log
                    .borrow()
                    .iter()
                    .filter(|url| **url == rules(branch))
                    .count()
            };
            assert_eq!(
                (
                    cursor_of(&read, STREAM)?,
                    [rule_reads("main"), rule_reads("release")],
                    marked(&request, STREAM)?,
                    super::requests::watched_numbers(&request)?
                ),
                (
                    Some(stamp(request.window_end)),
                    [1, 1],
                    BTreeSet::from([62]),
                    vec![61, 62]
                ),
                "the cursor, the rules reads of main and release, the marks and the watch list"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A row of [`only_a_list_longer_than_its_page_and_no_other_gap_leaves_an_item_unmarked`]: a
/// pull request, its head when the run reads one, and whether the run marks it.
type CutRow = (u64, Value, Option<Value>, bool);

/// The rows of [`only_a_list_longer_than_its_page_and_no_other_gap_leaves_an_item_unmarked`],
/// each pull request waiting on the person alone as code owner.
fn cut_list_rows() -> Result<Vec<CutRow>> {
    use super::requests::{changed, fact_head, owner_pull, HEAD};
    const ROLLUP: &str = "/commits/nodes/0/commit/statusCheckRollup";
    const IS_REQUIRED: &str =
        "/commits/nodes/0/commit/statusCheckRollup/contexts/nodes/0/isRequired";
    const CONTEXT_PAGES: &str = "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo";
    let with = |value: Value, gaps: &[(&str, Value)]| -> Result<Value> {
        gaps.iter().try_fold(value, |value, (pointer, gap)| {
            changed(value, pointer, gap.clone())
        })
    };
    let pull = |number: u64, gaps: &[(&str, Value)]| with(owner_pull(number), gaps);
    // A head whose latest reviews GitHub cuts short, with `gaps`.
    let head = |gaps: &[(&str, Value)]| -> Result<Option<Value>> {
        let mut all = vec![(
            "/latestOpinionatedReviews/pageInfo/hasNextPage",
            json!(true),
        )];
        all.extend(gaps.iter().cloned());
        Ok(Some(with(
            fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
            &all,
        )?))
    };
    let timeline = ("/timelineItems/pageInfo/hasPreviousPage", json!(true));
    let on = |branch: &str| ("/baseRefName", json!(branch));
    let page_two = json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"});
    Ok(vec![
        (
            61,
            pull(61, &[("/assignees", Value::Null), on("cut")])?,
            None,
            true,
        ),
        (
            62,
            pull(62, &[])?,
            head(&[(IS_REQUIRED, Value::Null)])?,
            true,
        ),
        (63, pull(63, &[])?, head(&[(ROLLUP, Value::Null)])?, true),
        (
            64,
            pull(64, &[])?,
            head(&[("/mergeStateStatus", json!("UNKNOWN"))])?,
            true,
        ),
        (
            65,
            pull(65, &[])?,
            head(&[(CONTEXT_PAGES, page_two.clone())])?,
            true,
        ),
        (66, pull(66, &[timeline.clone(), on("bad")])?, None, true),
        (
            67,
            pull(67, &[])?,
            head(&[(CONTEXT_PAGES, page_two)])?,
            true,
        ),
        (
            68,
            pull(68, &[])?,
            head(&[("/mergeStateStatus", json!("DRAFT"))])?,
            true,
        ),
        (71, pull(71, &[timeline])?, None, false),
        (
            72,
            pull(72, &[("/assignees/pageInfo/hasNextPage", json!(true))])?,
            None,
            false,
        ),
        (
            73,
            pull(73, &[("/reviewRequests/pageInfo/hasNextPage", json!(true))])?,
            None,
            false,
        ),
        (74, pull(74, &[])?, head(&[])?, false),
        (75, pull(75, &[on("cut")])?, None, false),
    ])
}

/// Has `git` answer `rows`, the rules of branch `cut` with a next page, those of `bad` with one
/// rule without its parameters, and 67's second page of check contexts without its cursor.
fn answer_cut_list_rows(git: &FakeGithub, rows: &[CutRow]) {
    use super::requests::HEAD;
    let rules = |branch: &str| {
        format!(
            "{}/repos/example-org/tasks/rules/branches/{branch}?per_page=100",
            api_base()
        )
    };
    let rule = json!({"type":"pull_request","parameters":{"require_code_owner_review":true}});
    let mut cut = page(vec![rule]);
    cut.next = Some(format!("{}&page=2", rules("cut")));
    git.page(&rules("cut"), cut);
    git.page(&rules("bad"), page(vec![json!({"type":"pull_request"})]));
    git.context_pages.borrow_mut().insert(
        "example-org/tasks#67@page-2".to_owned(),
        json!({"headRefOid": HEAD, "commits": {"nodes": [{"commit": {"oid": HEAD,
            "statusCheckRollup": {"contexts": {"pageInfo": {"hasNextPage": false},
            "nodes": [{"__typename": "CheckRun", "name": "lint", "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": "2026-10-25T11:00:00Z",
                "isRequired": false}]}}}}]}}),
    );
    for (number, item, head, _) in rows {
        let key = format!("example-org/tasks#{number}");
        git.items.borrow_mut().insert(key.clone(), item.clone());
        if let Some(head) = head {
            git.heads.borrow_mut().insert(key, head.clone());
        }
    }
}

/// A list longer than its page leaves an item unmarked only when it is the item's one gap: any
/// gap a later read can fill marks it, whichever read finds the two ([`cut_list_rows`]). The
/// gaps: null assignees beside a branch whose rules pass their page (61); latest reviews past
/// their page beside a check without `isRequired` (62), a null check rollup (63), a merge state
/// GitHub has not worked out (64) or one the source does not judge (68), a second page of check
/// contexts GitHub does not answer (65), or one it answers without its cursor, after which the
/// contexts look whole (67); and a cut timeline beside a rule without its parameters (66). Each
/// list past its page alone marks nothing (71 to 75). Every item stays on the watch list.
#[test]
fn only_a_list_longer_than_its_page_and_no_other_gap_leaves_an_item_unmarked() -> Result<()> {
    let rows = cut_list_rows()?;
    let numbers: Vec<u64> = rows.iter().map(|(number, ..)| *number).collect();
    scenario(
        "only_a_list_longer_than_its_page_and_no_other_gap_leaves_an_item_unmarked",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let comments = numbers
                .iter()
                .map(|issue| issue_comment(written, written - TimeDelta::seconds(5), *issue))
                .collect();
            (live(now), comments)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            answer_cut_list_rows(&git, &rows);
            request.window_end = now - TimeDelta::minutes(3);
            run(&git, &request, &watching_config())?;
            let heads_read: BTreeSet<u64> = numbers
                .iter()
                .copied()
                .filter(|number| served::head_reads(&git, "tasks", *number) > 0)
                .collect();
            assert_eq!(
                (
                    heads_read,
                    [65, 67].map(|number| context_page_reads(&git, number)),
                    marked(&request, STREAM)?,
                    super::requests::watched_numbers(&request)?
                ),
                (
                    BTreeSet::from([62, 63, 64, 65, 67, 68, 74]),
                    [1, 1],
                    rows.iter()
                        .filter(|(.., marks)| *marks)
                        .map(|(number, ..)| *number)
                        .collect(),
                    numbers.clone()
                ),
                "the pull requests whose heads were read, the reads of the second context pages \
                 of 65 and 67, the marks and the watch list"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// Page `page` of a head's check contexts as GitHub answers it: one check the branch does not
/// require, and a page after it when `more`.
fn context_page(page: u32, more: bool) -> Value {
    use super::requests::HEAD;
    json!({"headRefOid": HEAD, "commits": {"nodes": [{"commit": {"oid": HEAD,
        "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": more, "hasPreviousPage": true,
                "endCursor": format!("page-{}", page + 1)},
            "nodes": [{"__typename": "CheckRun", "name": format!("lint-{page}"),
                "status": "COMPLETED", "conclusion": "SUCCESS",
                "completedAt": "2026-10-25T11:00:00Z", "isRequired": false}]}}}}]}})
}

/// How many queries asked GitHub for a later page of the check contexts of pull request
/// `number` in example-org/tasks.
fn context_page_reads(git: &FakeGithub, number: u64) -> usize {
    git.graphql_log
        .borrow()
        .iter()
        .filter(|request| {
            request.pointer("/variables/after").is_some()
                && request.pointer("/variables/n").and_then(Value::as_str) == Some("tasks")
                && request.pointer("/variables/i0").and_then(Value::as_u64) == Some(number)
        })
        .count()
}

/// The items the marks of `stream` in the source's state name: each unread, and each a read
/// finished whose window the next run does not yet know was stored.
fn marked(request: &FetchRequest, stream: &str) -> Result<BTreeSet<u64>> {
    let state: Value = serde_json::from_slice(&std::fs::read(request.state_dir.join(STATE_FILE))?)?;
    let marks = state.pointer(&format!("/unread_items/{}", stream.replace('/', "~1")));
    Ok(["/unread", "/read/items"]
        .into_iter()
        .filter_map(|pointer| marks.and_then(|marks| marks.pointer(pointer)))
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(Value::as_u64)
        .collect())
}

/// Marked pull requests whose check contexts the fact budget cannot read in one run take turns:
/// the run after one whose budget ran out in a head's context pages begins its reads at the next
/// head, not at the same head again. Pull requests 51 and 52 wait on the person alone as code
/// owner; 51's head has two more pages of contexts and 52's one, and the budget of three queries
/// pays for the item query, the head query and one page. The first fetch reads 51's second page
/// and marks both. The second reads 52 first, which its one page finishes, so its review request
/// is stored; it gets none of 51's pages, so it resumes at 51. The third, handed the second's
/// cursor, drops 52's mark, and reads one of 51's pages, which the budget runs out in after it:
/// that head moves no resume point.
#[test]
fn a_head_whose_context_pages_the_budget_cut_gives_way_to_the_next() -> Result<()> {
    use super::requests::{changed, fact_head, owner_pull, HEAD};
    scenario(
        "a_head_whose_context_pages_the_budget_cut_gives_way_to_the_next",
        |now| {
            let written = now - TimeDelta::minutes(4);
            let rows = [51, 52]
                .into_iter()
                .map(|issue| issue_comment(written, written - TimeDelta::seconds(5), issue))
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            let config = GithubConfig {
                facts_query_budget: 3,
                ..watching_config()
            };
            for (number, pages) in [(51, 3), (52, 2)] {
                let key = format!("example-org/tasks#{number}");
                git.items
                    .borrow_mut()
                    .insert(key.clone(), owner_pull(number));
                let head = changed(
                    fact_head(HEAD, "COMPLETED", Some("SUCCESS")),
                    "/commits/nodes/0/commit/statusCheckRollup/contexts/pageInfo",
                    json!({"hasNextPage": true, "hasPreviousPage": false, "endCursor": "page-2"}),
                )?;
                git.heads.borrow_mut().insert(key.clone(), head);
                for page in 2..=pages {
                    git.context_pages.borrow_mut().insert(
                        format!("{key}@page-{page}"),
                        context_page(page, page < pages),
                    );
                }
            }
            let ready = format!("{STREAM}#52/review-request/");
            let mut requests = 0;
            let mut resumes = Vec::new();
            let ends = [
                now - TimeDelta::minutes(3),
                now - TimeDelta::minutes(2),
                now - TimeDelta::seconds(100),
            ];
            for end in ends {
                request.window_end = end;
                let read = run(&git, &request, &config)?;
                requests += pointers(&read)
                    .iter()
                    .filter(|pointer| pointer.starts_with(&ready))
                    .count();
                resumes.push(
                    super::requests::watch_file(&request)?
                        .get("resume")
                        .cloned(),
                );
                request = next_request(&request, &read)?;
            }
            assert_eq!(
                (
                    resumes,
                    marked(&request, STREAM)?,
                    context_page_reads(&git, 52),
                    requests
                ),
                (
                    vec![Some(json!([STREAM, 52])), Some(json!([STREAM, 51])), None],
                    BTreeSet::from([51]),
                    1,
                    1
                ),
                "each fetch's resume point, the marks the third fetch left, the reads of 52's \
                 second page of contexts, and the review requests of 52 stored"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// An installed repository's window dropped because a delivery's object changed after its end
/// keeps the marks its read cleared, and the watch entries it let go, so the next fetch reads
/// those items again. Issue 111, assigned to the person, is marked when the first fetch's budget
/// does not reach it; the second fetch reads it, but drops its window for a comment changed
/// after that window's end; the third fetch reads the issue again and stores its assignment.
#[test]
fn a_dropped_window_keeps_the_marks_its_read_cleared() -> Result<()> {
    let written = |now: DateTime<Utc>, issue: u64| {
        if issue == 120 {
            now - TimeDelta::seconds(310)
        } else {
            now - TimeDelta::minutes(9)
                + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
        }
    };
    scenario(
        "a_dropped_window_keeps_the_marks_its_read_cleared",
        |now| {
            let mut rows: Vec<Value> = (101..=111)
                .map(|issue| {
                    let at = written(now, issue);
                    issue_comment(at, at - TimeDelta::seconds(5), issue)
                })
                .collect();
            // Written before the second fetch's end, of a comment changed after it.
            let late = now - TimeDelta::seconds(290);
            rows.push(issue_comment(written(now, 120), late, 120));
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            request
                .cursors
                .insert(STREAM.to_owned(), stamp(now - TimeDelta::minutes(12)));
            let config = GithubConfig {
                facts_query_budget: 1,
                ..watching_config()
            };
            assigned_issue(&git, "example-org/tasks", 111);
            // Each fetch: its window's end, its cursor after it, and how many fact queries have
            // asked about issue 111 by then.
            let fetches = [
                (now - TimeDelta::minutes(7), now - TimeDelta::minutes(7), 0),
                (now - TimeDelta::minutes(5), now - TimeDelta::minutes(7), 1),
                (
                    now - TimeDelta::seconds(100),
                    now - TimeDelta::seconds(100),
                    2,
                ),
            ];
            let mut stored = BTreeSet::new();
            for (fetch, (end, cursor, reads)) in fetches.into_iter().enumerate() {
                request.window_end = end;
                let read = run(&git, &request, &config)?;
                let cursor_after = Some(stamp(cursor));
                assert_eq!(
                    cursor_of(&read, STREAM)?,
                    cursor_after,
                    "fetch {fetch}'s cursor"
                );
                let read_111 = item_reads(&git, "tasks", 111);
                assert_eq!(read_111, reads, "#111's fact reads by fetch {fetch}");
                stored.extend(pointers(&read));
                request = next_request(&request, &read)?;
            }
            assert!(
                stored.contains(&format!("{STREAM}#120/comment/1120")),
                "{stored:?}"
            );
            let assigned = format!("{STREAM}#111/assigned/");
            assert!(
                stored.iter().any(|pointer| pointer.starts_with(&assigned)),
                "no assignment of #111 was stored: {stored:?}"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// A dropped window gives back the mark of an item its read found gone, as of any other item it
/// read: the read's records are not stored, so the next fetch reads the item again. Issue 112 is
/// marked as the run starts, and GitHub no longer has it; the window is dropped for a comment
/// changed after its end.
#[test]
fn a_dropped_window_gives_back_the_mark_of_an_item_it_found_gone() -> Result<()> {
    scenario(
        "a_dropped_window_gives_back_the_mark_of_an_item_it_found_gone",
        |now| {
            let written = now - TimeDelta::seconds(190);
            let changed = now - TimeDelta::seconds(170);
            (live(now), vec![issue_comment(written, changed, 7)])
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            std::fs::create_dir_all(&request.state_dir)?;
            std::fs::write(
                request.state_dir.join(STATE_FILE),
                json!({"unread_items": {STREAM: {"unread": [112]}}}).to_string(),
            )?;
            request.window_end = now - TimeDelta::minutes(3);
            let read = run(&git, &request, &watching_config())?;
            assert_eq!(
                (
                    cursor_of(&read, STREAM)?,
                    item_reads(&git, "tasks", 112),
                    marked(&request, STREAM)?
                ),
                (
                    request.cursors.get(STREAM).cloned(),
                    1,
                    BTreeSet::from([112])
                ),
                "the cursor, the reads of #112 and the marks"
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// An installed repository's mark goes only once the fetch has stored the window of the read
/// that read the item in full: the run after that read drops it without a read when it is handed
/// the cursor that read proposed, and reads the item again when it is not. Issue 111, assigned to
/// the person, is marked when the first fetch's budget does not reach it; the second fetch reads
/// it in full, and no delivery of the third fetch's window names it. In one case the fetch does
/// not store the second window, so the third fetch is handed the first fetch's cursor and must
/// read the issue again for its assignment; in the other the fetch stores it, and the third fetch
/// reads nothing of the issue and lets its watch entry go.
#[test]
fn a_mark_goes_only_once_its_reads_window_is_stored() -> Result<()> {
    let written = |now: DateTime<Utc>, issue: u64| {
        now - TimeDelta::minutes(40)
            + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
    };
    scenario(
        "a_mark_goes_only_once_its_reads_window_is_stored",
        |now| {
            let rows: Vec<Value> = (101..=111)
                .map(|issue| {
                    let at = written(now, issue);
                    issue_comment(at, at - TimeDelta::seconds(5), issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let config = GithubConfig {
                facts_query_budget: 1,
                ..watching_config()
            };
            let assigned = format!("{STREAM}#111/assigned/");
            for stored in [false, true] {
                let (mut request, git) = fixture(now)?;
                request
                    .cursors
                    .insert(STREAM.to_owned(), stamp(now - TimeDelta::minutes(45)));
                assigned_issue(&git, "example-org/tasks", 111);
                request.window_end = now - TimeDelta::minutes(25);
                let first = run(&git, &request, &config)?;
                assert_eq!(item_reads(&git, "tasks", 111), 0, "the first fetch's reads");
                let mut second_request = next_request(&request, &first)?;
                second_request.window_end = now - TimeDelta::minutes(15);
                let second = run(&git, &second_request, &config)?;
                assert_eq!(
                    item_reads(&git, "tasks", 111),
                    1,
                    "the second fetch's reads"
                );
                assert!(
                    pointers(&second)
                        .iter()
                        .any(|pointer| pointer.starts_with(&assigned)),
                    "the second fetch read no assignment of #111: {:?}",
                    pointers(&second)
                );
                let mut third_request = if stored {
                    next_request(&second_request, &second)?
                } else {
                    // The fetch stored the first window, not the second.
                    next_request(&request, &first)?
                };
                third_request.window_end = now - TimeDelta::minutes(5);
                let third = run(&git, &third_request, &config)?;
                let reads = item_reads(&git, "tasks", 111);
                let found = pointers(&third)
                    .iter()
                    .any(|pointer| pointer.starts_with(&assigned));
                let watched = super::requests::watched_numbers(&third_request)?.contains(&111);
                assert_eq!(
                    (found, reads, watched),
                    (!stored, if stored { 1 } else { 2 }, !stored),
                    "stored {stored}: the third fetch's assignment of #111, the reads of #111 so \
                     far, and whether the watch list keeps it: {:?}",
                    pointers(&third)
                );
            }
            Ok(())
        },
    )?;
    Ok(())
}

/// An installed repository's stream whose read marks an item keeps its cursor when the source
/// cannot save the mark: else the cursor would pass the item's delivery with nothing left to
/// read the item again. Issue 111, assigned to the person, is marked when the first fetch's
/// budget does not reach it, and the state file can no longer be written from the first fact
/// query on. The next fetch, with the disk writable again, reads the window again and stores the
/// assignment.
#[test]
fn a_mark_that_cannot_be_saved_keeps_the_cursor() -> Result<()> {
    let written = |now: DateTime<Utc>, issue: u64| {
        now - TimeDelta::minutes(9)
            + TimeDelta::seconds(i64::try_from(issue.saturating_sub(100)).unwrap_or_default())
    };
    scenario(
        "a_mark_that_cannot_be_saved_keeps_the_cursor",
        |now| {
            let rows: Vec<Value> = (101..=111)
                .map(|issue| {
                    let at = written(now, issue);
                    issue_comment(at, at - TimeDelta::seconds(5), issue)
                })
                .collect();
            (live(now), rows)
        },
        |now| {
            let (mut request, git) = fixture(now)?;
            let start = stamp(now - TimeDelta::minutes(12));
            request.cursors.insert(STREAM.to_owned(), start.clone());
            assigned_issue(&git, "example-org/tasks", 111);
            let state_file = request.state_dir.join(STATE_FILE);
            git.unwritable_at_fact_query
                .replace(Some(state_file.clone()));
            request.window_end = now - TimeDelta::minutes(7);
            let first = run(
                &git,
                &request,
                &GithubConfig {
                    facts_query_budget: 1,
                    ..watching_config()
                },
            )?;
            let ended = first
                .streams
                .get(STREAM)
                .context("the repository has a stream result")?;
            assert_eq!(
                (&ended.status, ended.cursor.as_deref()),
                (&StreamStatus::Error, None),
                "the first fetch's stream end: {:?}",
                ended.error
            );
            assert!(first.error.is_some(), "the first fetch saved its state");
            std::fs::remove_dir(&state_file)?;
            let mut next = next_request(&request, &first)?;
            assert_eq!(next.cursors.get(STREAM), Some(&start), "the cursor kept");
            next.window_end = now - TimeDelta::minutes(5);
            let second = run(
                &git,
                &next,
                &GithubConfig {
                    facts_query_budget: 2,
                    ..watching_config()
                },
            )?;
            assert_eq!(
                cursor_of(&second, STREAM)?,
                Some(stamp(next.window_end)),
                "the second fetch's cursor"
            );
            let assigned = format!("{STREAM}#111/assigned/");
            assert!(
                pointers(&second)
                    .iter()
                    .any(|pointer| pointer.starts_with(&assigned)),
                "no assignment of #111 was stored: {:?}",
                pointers(&second)
            );
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn a_ruleset_delivery_rereads_each_watched_item_of_its_repository_once() -> Result<()> {
    scenario(
        "a_ruleset_delivery_rereads_each_watched_item_of_its_repository_once",
        |now| {
            let ruleset = row(
                now - TimeDelta::minutes(3),
                "repository_ruleset",
                "delivery-ruleset",
                "repository_ruleset",
                json!({"action":"edited", "repository_ruleset":{"id":7, "name":"main",
                    "target":"branch", "source_type":"Repository", "source":"example-org/tasks"},
                    "repository":repository(), "installation":{"id":42}}),
            );
            let protection = row(
                now - TimeDelta::minutes(2),
                "branch_protection_rule",
                "delivery-protection",
                "branch_protection_rule",
                json!({"action":"edited", "rule":{"id":8, "name":"main"},
                    "repository":repository(), "installation":{"id":42}}),
            );
            (live(now), vec![ruleset, protection])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58, 59], QUIET:[5]}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1);
            assert_eq!(item_reads(&git, "tasks", 59), 1);
            assert_eq!(item_reads(&git, "quiet", 5), 0, "another repository's rule");
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn an_organization_ruleset_delivery_rereads_watched_items_of_each_repository_it_owns() -> Result<()>
{
    scenario(
        "an_organization_ruleset_delivery_rereads_watched_items_of_each_repository_it_owns",
        |now| {
            let ruleset = delivery(
                now - TimeDelta::minutes(2),
                "example-org.unknown.repository_ruleset",
                "delivery-org-ruleset",
                "repository_ruleset",
                json!({"action":"created", "repository_ruleset":{"id":9,
                    "source_type":"Organization", "source":"example-org"},
                    "organization":{"login":"example-org", "id":5}, "installation":{"id":42}}),
            );
            let elsewhere = delivery(
                now - TimeDelta::minutes(2),
                "other-org.unknown.repository_ruleset",
                "delivery-other-org-ruleset",
                "repository_ruleset",
                json!({"action":"created", "repository_ruleset":{"id":10,
                    "source_type":"Organization", "source":"other-org"},
                    "organization":{"login":"other-org", "id":6}, "installation":{"id":42}}),
            );
            (live(now), vec![ruleset, elsewhere])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58], QUIET:[5]}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1);
            assert_eq!(item_reads(&git, "quiet", 5), 1);
            Ok(())
        },
    )?;
    Ok(())
}

/// A ruleset change as a listener that sends no body of it publishes it: its own summary alone,
/// under the repository's subject, or under `~organization` for an organization's ruleset.
fn ruleset_note(at: DateTime<Utc>, place: &str, key: &str, summary: &Value) -> Value {
    json!({"subject":format!("notifications.github.{place}.readiness"),
        "written_at_text":at.format("%Y-%m-%d %H:%M:%S%.3f").to_string(),
        "body":json!({"source":"github", "source_event_id":key,
            "dedupe_key":format!("github.{key}"), "issued_at":at.timestamp_millis(),
            "payload":summary.to_string()}).to_string()})
}

#[test]
fn a_ruleset_note_without_a_body_rereads_each_watched_item_of_its_repository() -> Result<()> {
    scenario(
        "a_ruleset_note_without_a_body_rereads_each_watched_item_of_its_repository",
        |now| {
            let note = ruleset_note(
                now - TimeDelta::minutes(2),
                "example-org.tasks",
                "delivery-ruleset",
                &json!({"kind":"ruleset", "action":"edited", "ruleset_id":"7",
                    "repo":"example-org/tasks"}),
            );
            (live(now), vec![note])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58, 59], QUIET:[5]}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1);
            assert_eq!(item_reads(&git, "tasks", 59), 1);
            assert_eq!(item_reads(&git, "quiet", 5), 0, "another repository's rule");
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn an_organization_ruleset_note_rereads_watched_items_of_each_repository_it_owns() -> Result<()> {
    scenario(
        "an_organization_ruleset_note_rereads_watched_items_of_each_repository_it_owns",
        |now| {
            let note = |org: &str, id: &str| {
                ruleset_note(
                    now - TimeDelta::minutes(2),
                    &format!("{org}.~organization"),
                    &format!("delivery-{org}-ruleset"),
                    &json!({"kind":"ruleset", "action":"created", "ruleset_id":id, "org":org}),
                )
            };
            (
                live(now),
                vec![note("example-org", "9"), note("other-org", "10")],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58], QUIET:[5]}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1);
            assert_eq!(item_reads(&git, "quiet", 5), 1);
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn a_check_delivery_without_a_number_rereads_the_watched_item_with_its_head() -> Result<()> {
    scenario(
        "a_check_delivery_without_a_number_rereads_the_watched_item_with_its_head",
        |now| {
            let at = now - TimeDelta::minutes(2);
            let run = row(
                at,
                "ci",
                "delivery-check-run",
                "check_run",
                json!({"action":"completed", "check_run":{"id":1, "head_sha":AFTER,
                    "status":"completed", "conclusion":"success", "pull_requests":[]},
                    "repository":repository(), "installation":{"id":42}}),
            );
            let suite = row(
                at,
                "ci",
                "delivery-check-suite",
                "check_suite",
                json!({"action":"completed", "check_suite":{"id":3, "head_sha":AFTER,
                    "pull_requests":[]}, "repository":repository(), "installation":{"id":42}}),
            );
            let status = row(
                at,
                "status",
                "delivery-status",
                "status",
                json!({"id":2, "sha":AFTER, "state":"success", "context":"ci",
                    "repository":repository(), "installation":{"id":42}}),
            );
            let quiet_status = delivery(
                at,
                "example-org.quiet.status",
                "delivery-quiet-status",
                "status",
                json!({"id":4, "sha":AFTER, "state":"success", "context":"ci",
                    "repository":quiet_repository(), "installation":{"id":42}}),
            );
            (live(now), vec![run, suite, status, quiet_status])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58, 59, 61], QUIET:[5]},
                    "pulls":{
                        STREAM:{"58":{"head":AFTER, "base":"main"}, "59":{"head":BEFORE, "base":"main"}},
                        QUIET:{"5":{"head":BEFORE, "base":"main"}}}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1, "the head the checks name");
            assert_eq!(item_reads(&git, "tasks", 59), 0, "another head");
            assert_eq!(
                item_reads(&git, "tasks", 61),
                1,
                "a watched item with no stored head"
            );
            assert_eq!(item_reads(&git, "quiet", 5), 0, "another head");
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn a_delivery_naming_a_watched_pull_rereads_it_once() -> Result<()> {
    scenario(
        "a_delivery_naming_a_watched_pull_rereads_it_once",
        |now| {
            let reviewed = row(
                now - TimeDelta::minutes(3),
                "pr.58.review",
                "delivery-review-58",
                "pull_request_review",
                json!({"action":"submitted", "pull_request":{"number":58},
                    "review":review(now, "approved"), "repository":repository(),
                    "installation":{"id":42}}),
            );
            let settled = row(
                now - TimeDelta::minutes(2),
                "pr.58.checks",
                "delivery-checks-58",
                "",
                Value::Null,
            );
            (live(now), vec![reviewed, settled])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(&request, &json!({"version":1, "items":{STREAM:[58, 59]}}))?;
            run(&git, &request, &watching_config())?;
            assert_eq!(item_reads(&git, "tasks", 58), 1);
            assert_eq!(item_reads(&git, "tasks", 59), 0, "no delivery names it");
            Ok(())
        },
    )?;
    Ok(())
}

#[test]
fn a_codeowners_push_to_a_base_rereads_the_watched_items_on_it() -> Result<()> {
    scenario(
        "a_codeowners_push_to_a_base_rereads_the_watched_items_on_it",
        |now| {
            let at = now - TimeDelta::minutes(2);
            let push = |branch: &str, key: &str, files: Value| {
                row(
                    at,
                    &format!("push.branch.{branch}"),
                    key,
                    "push",
                    json!({"ref":format!("refs/heads/{branch}"), "before":BEFORE, "after":AFTER,
                        "compare":format!("https://github.com/example-org/tasks/compare/{BEFORE}...{AFTER}"),
                        "size":1, "distinct_size":1, "forced":false,
                        "commits":[with_field(json!({"id":AFTER, "message":"change",
                            "timestamp":stamp(at), "author":{"name":"ada"},
                            "added":[], "removed":[]}), "modified", files)],
                        "repository":repository(), "installation":{"id":42}}),
                )
            };
            let owners = push("main", "delivery-push-main", json!([".github/CODEOWNERS"]));
            let readme = push("release", "delivery-push-release", json!(["README.md"]));
            let marked = with_field(
                row(
                    at,
                    "push.branch.develop",
                    "delivery-push-develop",
                    "push",
                    Value::Null,
                ),
                "body",
                json!(
                    json!({"source":"github", "dedupe_key":"github.push-develop",
                    "github_event":"push", "github_body_omitted":{"body_omitted":"size",
                    "body_bytes":1_000_000, "event":"push", "delivery":"push-develop",
                    "repository":"example-org/tasks", "object_name":"refs/heads/develop",
                    "head_sha":AFTER, "before":BEFORE}})
                    .to_string()
                ),
            );
            (live(now), vec![owners, readme, marked])
        },
        |now| {
            let (request, git) = fixture(now)?;
            watching(
                &request,
                &json!({"version":1, "items":{STREAM:[58, 59, 60]},
                    "pulls":{STREAM:{"58":{"head":BEFORE, "base":"main"},
                        "59":{"head":BEFORE, "base":"release"},
                        "60":{"head":BEFORE, "base":"develop"}}}}),
            )?;
            run(&git, &request, &watching_config())?;
            assert_eq!(
                item_reads(&git, "tasks", 58),
                1,
                "CODEOWNERS changed on main"
            );
            assert_eq!(item_reads(&git, "tasks", 59), 0, "no owner file changed");
            assert_eq!(item_reads(&git, "tasks", 60), 1, "the push lists no files");
            Ok(())
        },
    )?;
    Ok(())
}

/// An issue opened more than a day before the stream is read from, which a label or a close
/// carries, gives its text as history; one whose body an `edited` delivery's `changes` names
/// gives it as new, and so does one a label and such an edit both carry, in either order. An
/// `edited` delivery whose body was left out shows no `changes`, so its issue's text is new; one
/// labeled whose body was left out is history. Control: a label on an issue opened an hour
/// before is no history, and the window sends every text. An issue whose label and edit both
/// left the body out is read once, and its text is new.
#[test]
fn an_old_issue_a_label_carries_is_history_and_an_edit_of_its_text_is_new() -> Result<()> {
    scenario(
        "an_old_issue_a_label_carries_is_history_and_an_edit_of_its_text_is_new",
        |now| {
            let written = now - TimeDelta::minutes(2);
            let changed = stamp(now - TimeDelta::minutes(3));
            let old = stamp(now - TimeDelta::days(90));
            let opened = |number: u64, created: &str| {
                with_field(issue(number, &changed), "created_at", json!(created))
            };
            let delivered = |key: &str, number: u64, body: Value| {
                row(
                    written,
                    &format!("issue.{number}"),
                    key,
                    "issues",
                    with_field(body, "repository", repository()),
                )
            };
            let labeled = |number: u64, created: &str| {
                json!({"action":"labeled", "issue":opened(number, created),
                    "label":{"name":"widget"}})
            };
            let edited = |number: u64| {
                json!({"action":"edited", "issue":opened(number, &old),
                    "changes":{"body":{"from":"the first body"}}})
            };
            let bare = |action: &str, number: u64| {
                summarized(
                    written,
                    &format!("issue.{number}"),
                    &format!("{action}-{number}"),
                    json!({"kind":"issue", "action":action, "number":number.to_string()}),
                )
            };
            (
                live(now),
                vec![
                    delivered("labeled-7", 7, labeled(7, &old)),
                    delivered(
                        "closed-8",
                        8,
                        json!({"action":"closed", "issue":opened(8, &old)}),
                    ),
                    delivered("edited-9", 9, edited(9)),
                    delivered("labeled-10", 10, labeled(10, &old)),
                    delivered("edited-10", 10, edited(10)),
                    delivered("edited-11", 11, edited(11)),
                    delivered("labeled-11", 11, labeled(11, &old)),
                    delivered(
                        "labeled-14",
                        14,
                        labeled(14, &stamp(now - TimeDelta::hours(1))),
                    ),
                    bare("edited", 12),
                    bare("labeled", 13),
                    bare("labeled", 15),
                    bare("edited", 15),
                ],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let old = stamp(now - TimeDelta::days(90));
            let changed = stamp(now - TimeDelta::minutes(3));
            for number in [12, 13, 15] {
                git.page(
                    &object_url(&format!("issues/{number}")),
                    page(vec![with_field(
                        issue(number, &changed),
                        "created_at",
                        json!(old),
                    )]),
                );
            }
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            let item = |number: u64| format!("{STREAM}#{number}");
            assert_eq!(
                pointers(&read),
                BTreeSet::from([7, 8, 9, 10, 11, 12, 13, 14, 15].map(item)),
                "control: the window sends every text"
            );
            let reads = git.get_log.borrow();
            let both = reads.iter().filter(|url| **url == object_url("issues/15"));
            assert_eq!(both.count(), 1, "one read serves both deliveries");
            assert_eq!(read.history, BTreeSet::from([7, 8, 13].map(item)));
            Ok(())
        },
    )?;
    Ok(())
}

/// A listener can send an issue's text without the time it was opened, and an `edited` delivery
/// without its `changes`. The issue is then read alone: a labeled one opened 90 days before is
/// history, and an edited one is new. So is an old pull request whose body is whole and whose
/// edit shows no `changes`; one a close carries is history. Controls: an edit whose `changes`
/// names only the base is history, and the window sends every text. Only the issues are read.
#[test]
fn a_body_without_the_opening_time_or_the_changes_still_tells_old_text_from_new() -> Result<()> {
    scenario(
        "a_body_without_the_opening_time_or_the_changes_still_tells_old_text_from_new",
        |now| {
            let written = now - TimeDelta::minutes(2);
            let changed = stamp(now - TimeDelta::minutes(3));
            let old = stamp(now - TimeDelta::days(90));
            let undated = |action: &str, number: u64| {
                let mut object = issue(number, &changed);
                if let Some(fields) = object.as_object_mut() {
                    fields.remove("created_at");
                }
                row(
                    written,
                    &format!("issue.{number}"),
                    &format!("{action}-{number}"),
                    "issues",
                    json!({"action":action, "issue":object, "repository":repository()}),
                )
            };
            let old_pull = |action: &str, number: u64, edit: Option<Value>| {
                let object = with_field(pull(now), "number", json!(number));
                let body = json!({"action":action, "number":number, "repository":repository(),
                    "pull_request":with_field(object, "created_at", json!(old))});
                row(
                    written,
                    &format!("pr.{number}"),
                    &format!("{action}-{number}"),
                    "pull_request",
                    match edit {
                        Some(edit) => with_field(body, "changes", edit),
                        None => body,
                    },
                )
            };
            (
                live(now),
                vec![
                    undated("labeled", 20),
                    undated("edited", 21),
                    old_pull("edited", 22, None),
                    old_pull("closed", 23, None),
                    old_pull("edited", 24, Some(json!({"base":{"ref":{"from":"next"}}}))),
                ],
            )
        },
        |now| {
            let (request, git) = fixture(now)?;
            let old = stamp(now - TimeDelta::days(90));
            let changed = stamp(now - TimeDelta::minutes(3));
            for number in [20, 21] {
                git.page(
                    &object_url(&format!("issues/{number}")),
                    page(vec![with_field(
                        issue(number, &changed),
                        "created_at",
                        json!(old),
                    )]),
                );
            }
            let read = run(&git, &request, &config(vec![42], 60, 0))?;
            let item = |number: u64| format!("{STREAM}#{number}");
            assert_eq!(
                pointers(&read),
                BTreeSet::from([20, 21, 22, 23, 24].map(item)),
                "control: the window sends every text"
            );
            assert_eq!(read.history, BTreeSet::from([20, 23, 24].map(item)));
            let reads: BTreeSet<String> = git.get_log.borrow().iter().cloned().collect();
            assert_eq!(
                reads,
                BTreeSet::from([20, 21].map(|number| object_url(&format!("issues/{number}"))))
            );
            Ok(())
        },
    )?;
    Ok(())
}

/// GitHub answers `410 Gone` to a read of an issue deleted after its delivery: the issue gives
/// no record, and the stream stores the rest of the window and moves on. Control: another
/// refusal of the same read still fails the stream, which keeps its cursor.
#[test]
fn a_deleted_issue_github_answers_410_to_does_not_stop_its_stream() -> Result<()> {
    scenario(
        "a_deleted_issue_github_answers_410_to_does_not_stop_its_stream",
        |now| {
            let mut object = issue(20, &stamp(now - TimeDelta::minutes(3)));
            if let Some(fields) = object.as_object_mut() {
                fields.remove("created_at");
            }
            let labeled = row(
                now - TimeDelta::minutes(2),
                "issue.20",
                "labeled-20",
                "issues",
                json!({"action":"labeled", "issue":object, "repository":repository()}),
            );
            (live(now), vec![labeled, commented(now)])
        },
        |now| {
            let answered = |status: u16| -> Result<SourceOutcome> {
                let (request, git) = fixture(now)?;
                git.statuses
                    .borrow_mut()
                    .insert(object_url("issues/20"), status);
                run(&git, &request, &config(vec![42], 60, 0))
            };
            let read = answered(410)?;
            assert_eq!(
                pointers(&read),
                BTreeSet::from([format!("{STREAM}#7/comment/8")])
            );
            assert!(cursor_of(&read, STREAM)?.is_some());
            let refused = answered(422)?;
            let stream = refused.streams.get(STREAM).context("a stream result")?;
            assert_eq!(stream.status, StreamStatus::Error, "control");
            Ok(())
        },
    )?;
    Ok(())
}
