//! The `outside_items` key: the configured person's issues and pull requests in public
//! repositories that no installation lists and `public_repositories` does not name, found by
//! GitHub's issue search and by the person's public activity list, and read item by item.

use crate::config::TreeConfig;
use crate::eligibility::Eligibility;
use crate::exclude::Exclusion;

use super::super::outside::{events_url, search_url, Cursor};
use super::super::{check_rewind_stream, cursor_in_window, RestCounts};
use super::fixtures::*;
use super::requests::{tasks, PERSON};

/// The lists stream of [`PERSON`].
const STREAM: &str = "github:@example-person";
/// The repository the person takes part in, which nothing else reads.
const UPSTREAM: &str = "example-upstream/tasks";
const UPSTREAM_ID: u64 = 7001;
/// Where a first run starts: [`WINDOW_END`] less the request's 24 hours of backfill.
const START: &str = "2026-10-26T00:00:00Z";
/// Where the run after a finished one reads both lists from: its mark, [`WINDOW_END`], less
/// six hours.
const OVERLAPPED: &str = "2026-10-26T18:00:00Z";
const MAINTAINER: &str = "example-maintainer";

fn upstream() -> Repo {
    Repo {
        id: UPSTREAM_ID,
        ..repo("example-upstream", "tasks")
    }
}

fn upstream_stream() -> String {
    stream_id(&upstream())
}

/// GitHub's answer to `GET /repos/<full_name>`.
fn shown(full_name: &str, id: u64, private: bool) -> (u16, Value) {
    (
        200,
        json!({"id": id, "full_name": full_name, "private": private, "default_branch": "main"}),
    )
}

/// A GitHub whose installation 1 lists `installed`, and which answers [`UPSTREAM`] as public.
fn fake_listing(installed: Vec<Repo>) -> FakeGithub {
    FakeGithub {
        repos: BTreeMap::from([(1, installed)]),
        public: BTreeMap::from([(UPSTREAM.to_owned(), shown(UPSTREAM, UPSTREAM_ID, false))]),
        ..FakeGithub::default()
    }
}

fn fake() -> FakeGithub {
    fake_listing(Vec::new())
}

/// Installation 1, under the rule for [`PERSON`], with `outside_items` set to `outside`.
fn outside_config(outside: &Value) -> Result<GithubConfig> {
    parse_config(&json!({
        "installations": [1],
        "person_login": PERSON,
        "outside_items": outside,
    }))
}

/// Search answers `items` for the person's issues (or pull requests, `pulls`) changed from
/// `from` to `to`.
fn searched_range(
    fake: &FakeGithub,
    pulls: bool,
    from: &str,
    to: &str,
    items: Vec<Value>,
) -> Result<()> {
    search_answers(fake, pulls, at(from)?, Some(at(to)?), items);
    Ok(())
}

/// Search answers `items` for the person's issues (or pull requests, `pulls`) changed since
/// `from`.
fn searched(fake: &FakeGithub, pulls: bool, from: &str, items: Vec<Value>) -> Result<()> {
    search_answers(fake, pulls, at(from)?, None, items);
    Ok(())
}

/// Search answers `items` for the person's issues (or pull requests, `pulls`) changed from
/// `from` to `to`, or since `from` when `to` is `None`.
fn search_answers(
    fake: &FakeGithub,
    pulls: bool,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
    items: Vec<Value>,
) {
    let url = search_url(&api_base(), PERSON, pulls, from, to, &[]);
    let total = u64::try_from(items.len()).ok();
    fake.page(
        &url,
        Page {
            items,
            total,
            ..Page::default()
        },
    );
}

/// The person's activity list holds `events`, newest first.
fn active(fake: &FakeGithub, events: Vec<Value>) {
    fake.page(&events_url(&api_base(), PERSON), page(events));
}

/// Neither list names anything since `from`.
fn lists_quiet(fake: &FakeGithub, from: &str) -> Result<()> {
    searched(fake, false, from, Vec::new())?;
    searched(fake, true, from, Vec::new())?;
    active(fake, Vec::new());
    Ok(())
}

/// An item of `repository` as search answers it, written by the person.
fn found(repository: &str, number: u64, updated: &str, pull: bool) -> Value {
    let mut item = json!({
        "id": 900_000 + number,
        "number": number,
        "title": format!("Item {number}"),
        "body": "the item body",
        "user": {"login": PERSON, "id": 9, "type": "User"},
        "state": "open",
        "assignees": [],
        "updated_at": updated,
        "html_url": format!("https://github.com/{repository}/issues/{number}"),
        "repository_url": format!("{}/repos/{repository}", api_base()),
    });
    if pull {
        if let Some(fields) = item.as_object_mut() {
            fields.insert(
                "pull_request".to_owned(),
                json!({"url": format!("{}/repos/{repository}/pulls/{number}", api_base())}),
            );
        }
    }
    item
}

/// One event of the person's activity list.
fn acted(kind: &str, repository: &str, id: u64, number: u64, created: &str) -> Value {
    let payload = if kind.starts_with("PullRequestReview") {
        json!({"pull_request": {"number": number}})
    } else {
        json!({"issue": {"number": number}})
    };
    json!({
        "id": format!("{number}{created}"),
        "type": kind,
        "actor": {"login": PERSON},
        "repo": {"id": id, "name": repository},
        "payload": payload,
        "created_at": created,
    })
}

/// The person's comment on [`UPSTREAM`]'s item `number`, in the activity list.
fn commented(number: u64, created: &str) -> Value {
    acted("IssueCommentEvent", UPSTREAM, UPSTREAM_ID, number, created)
}

/// A comment by `login`.
fn said(id: u64, login: &str, updated: &str) -> Value {
    json!({
        "id": id,
        "body": format!("comment {id}"),
        "user": {"login": login, "id": id, "type": "User"},
        "created_at": updated,
        "updated_at": updated,
    })
}

/// `subject`'s item `number` has `comments`, and, as a pull request (`pull`), no review and no
/// review comment.
fn follow_ups(fake: &FakeGithub, subject: &Repo, number: u64, pull: bool, comments: Vec<Value>) {
    let base = api_base();
    fake.page(&issue_comments_url(&base, subject, number), page(comments));
    if pull {
        fake.page(&pull_reviews_url(&base, subject, number), page(Vec::new()));
        fake.page(
            &pull_review_comments_url(&base, subject, number),
            page(Vec::new()),
        );
    }
}

/// `GET /repos/<repo>/issues/<number>` answers `item`.
fn item_reads(fake: &FakeGithub, subject: &Repo, number: u64, item: Value) {
    fake.page(
        &format!(
            "{}/repos/{}/{}/issues/{number}",
            api_base(),
            subject.owner,
            subject.name
        ),
        page(vec![item]),
    );
}

fn sent(fake: &FakeGithub, part: &str) -> usize {
    fake.get_log
        .borrow()
        .iter()
        .filter(|url| url.contains(part))
        .count()
}

fn lists_cursor(outcome: &SourceOutcome) -> Result<String> {
    cursor_of(outcome, STREAM)?.context("the lists stream has a cursor")
}

#[test]
fn an_item_only_in_search_is_read() -> Result<()> {
    let fake = fake();
    searched(&fake, false, START, Vec::new())?;
    searched(
        &fake,
        true,
        START,
        vec![found(UPSTREAM, 12, "2026-10-26T10:00:00Z", true)],
    )?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &upstream(),
        12,
        true,
        vec![said(501, MAINTAINER, "2026-10-26T09:30:00Z")],
    );

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        pointers(&outcome),
        BTreeSet::from([
            "github:example-upstream/tasks#12".to_owned(),
            "github:example-upstream/tasks#12/comment/501".to_owned(),
        ])
    );
    assert!(outcome
        .records
        .iter()
        .all(|record| record.stream == upstream_stream()));
    assert!(!stopped_of(&outcome, &upstream_stream())?);
    assert!(!stopped_of(&outcome, STREAM)?);
    // Search gave the item's own text, so the item is not read again.
    assert_eq!(sent(&fake, "/issues/12?"), 0);
    assert!(!fake
        .get_log
        .borrow()
        .iter()
        .any(|url| url.ends_with("/issues/12")));
    assert!(lists_cursor(&outcome)?.ends_with(&format!("@{WINDOW_END}")));
    Ok(())
}

/// An item only the activity list names is read, and watched: the next run reads it again
/// though neither list names it, and stores a maintainer's later comment on it.
#[test]
fn an_item_only_in_the_activity_list_is_read_and_watched() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    searched(&fake, false, START, Vec::new())?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, vec![commented(5, "2026-10-26T12:00:00Z")]);
    item_reads(&fake, &subject, 5, issue(5, "2026-10-26T12:00:00Z"));
    follow_ups(
        &fake,
        &subject,
        5,
        false,
        vec![said(601, PERSON, "2026-10-26T12:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert_eq!(
        pointers(&read),
        BTreeSet::from([
            "github:example-upstream/tasks#5".to_owned(),
            "github:example-upstream/tasks#5/comment/601".to_owned(),
        ])
    );
    assert!(lists_cursor(&read)?.contains("example-upstream/tasks#5~"));

    // Neither list names the item again; a maintainer answers after the window.
    let second = next_request(&first, &read)?;
    lists_quiet(&fake, OVERLAPPED)?;
    item_reads(&fake, &subject, 5, issue(5, "2026-10-27T00:10:00Z"));
    follow_ups(
        &fake,
        &subject,
        5,
        false,
        vec![
            said(601, PERSON, "2026-10-26T12:00:00Z"),
            said(602, MAINTAINER, "2026-10-27T00:10:00Z"),
        ],
    );
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert_eq!(
        pointers(&again),
        BTreeSet::from([
            "github:example-upstream/tasks#5".to_owned(),
            "github:example-upstream/tasks#5/comment/602".to_owned(),
        ])
    );
    assert!(!stopped_of(&again, &upstream_stream())?);
    assert!(!stopped_of(&again, STREAM)?);
    Ok(())
}

/// Search returns private repositories an installation's token sees: the repository's own
/// answer says so, and nothing of it is read, stored or named.
#[test]
fn a_private_repositorys_item_in_search_is_not_stored() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        "example-org/secret".to_owned(),
        shown("example-org/secret", 7002, true),
    );
    searched(
        &fake,
        false,
        START,
        vec![found(
            "example-org/secret",
            3,
            "2026-10-26T10:00:00Z",
            false,
        )],
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(
        &fake,
        vec![acted(
            "IssueCommentEvent",
            "example-org/secret",
            7002,
            4,
            "2026-10-26T11:00:00Z",
        )],
    );

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
    assert_eq!(outcome.streams.keys().collect::<Vec<_>>(), vec![STREAM]);
    assert!(!lists_cursor(&outcome)?.contains("secret"));
    assert_eq!(sent(&fake, "example-org/secret"), 0);
    assert!(outcome
        .warnings
        .iter()
        .all(|warning| !warning.message.contains("secret")));
    assert!(fake
        .logged
        .borrow()
        .iter()
        .all(|event| !event.line().contains("secret")));
    assert!(!stopped_of(&outcome, STREAM)?);
    Ok(())
}

/// An item of a repository an installation lists, or `public_repositories` names, is left to
/// that reader, whatever case or old name the lists give it.
#[test]
fn an_item_of_an_installed_or_listed_repository_is_not_read_twice() -> Result<()> {
    let installed = Repo {
        id: 1001,
        ..tasks()
    };
    let docs = Repo {
        id: 2003,
        ..repo("example-org", "docs")
    };
    let mut fake = fake_listing(vec![installed.clone()]);
    fake.public.insert(
        "example-org/docs".to_owned(),
        shown("example-org/docs", 2003, false),
    );
    quiet(&fake, &installed);
    quiet(&fake, &docs);
    searched(
        &fake,
        false,
        START,
        vec![
            found("example-org/tasks", 1, "2026-10-26T10:00:00Z", false),
            found("Example-Org/Docs", 2, "2026-10-26T10:00:00Z", false),
        ],
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(
        &fake,
        vec![
            acted(
                "IssueCommentEvent",
                "example-org/tasks",
                1001,
                1,
                "2026-10-26T12:00:00Z",
            ),
            acted(
                "IssueCommentEvent",
                "example-org/docs",
                2003,
                2,
                "2026-10-26T12:00:00Z",
            ),
            // An old name GitHub still gives the installed repository's id.
            acted(
                "IssueCommentEvent",
                "example-org/old-tasks",
                1001,
                3,
                "2026-10-26T12:00:00Z",
            ),
        ],
    );
    let config = parse_config(&json!({
        "installations": [1],
        "person_login": PERSON,
        "public_repositories": ["example-org/docs"],
        "outside_items": {},
    }))?;
    let request = request(BTreeMap::from([
        (stream_id(&installed), CURSOR.to_owned()),
        (stream_id(&docs), CURSOR.to_owned()),
    ]))?;

    let outcome = run(&fake, &request, &config)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        outcome.streams.keys().cloned().collect::<BTreeSet<_>>(),
        BTreeSet::from([stream_id(&docs), stream_id(&installed), STREAM.to_owned()])
    );
    for number in 1..=3 {
        assert_eq!(sent(&fake, &format!("/issues/{number}")), 0, "#{number}");
    }
    assert_eq!(
        fake.public_reads.borrow().clone(),
        vec![(1, "example-org/docs".to_owned())]
    );
    let cursor = lists_cursor(&outcome)?;
    assert!(!cursor.contains("example-org"), "{cursor}");
    Ok(())
}

/// A search answer GitHub marks incomplete is no full answer: what it lists is read, and the
/// mark stays where that search started, so the next run searches the range again, and stores
/// nothing twice.
#[test]
fn incomplete_search_results_hold_the_mark() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let issues = search_url(&api_base(), PERSON, false, at(START)?, None, &[]);
    fake.page(
        &issues,
        Page {
            items: vec![found(UPSTREAM, 8, "2026-10-26T10:00:00Z", false)],
            total: Some(40),
            incomplete_listing: true,
            ..Page::default()
        },
    );
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &subject,
        8,
        false,
        vec![said(801, MAINTAINER, "2026-10-26T10:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;

    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(pointers(&read).contains("github:example-upstream/tasks#8/comment/801"));
    assert!(stopped_of(&read, STREAM)?);
    assert_eq!(stop_label(&fake, STREAM)?, Some("search-incomplete"));
    assert!(lists_cursor(&read)?.ends_with(&format!("@{START}")));

    let second = next_request(&first, &read)?;
    let from = "2026-10-25T18:00:00Z";
    searched(
        &fake,
        false,
        from,
        vec![found(UPSTREAM, 8, "2026-10-26T10:00:00Z", false)],
    )?;
    searched(&fake, true, from, Vec::new())?;
    let comments_before = sent(&fake, "/issues/8/comments");
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert!(again.records.is_empty(), "{:?}", pointers(&again));
    assert_eq!(sent(&fake, "/issues/8/comments"), comments_before);
    assert!(!stopped_of(&again, STREAM)?);
    assert!(lists_cursor(&again)?.ends_with(&format!("@{LATER_END}")));
    Ok(())
}

/// A run that reaches the key's request limit keeps the items it did not read for the next
/// run, which reads them though no list names them again.
#[test]
fn a_reached_limit_keeps_the_unread_items_for_the_next_run() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    searched(
        &fake,
        false,
        START,
        vec![
            found(UPSTREAM, 21, "2026-10-26T10:00:00Z", false),
            found(UPSTREAM, 22, "2026-10-26T11:00:00Z", false),
            found(UPSTREAM, 23, "2026-10-26T12:00:00Z", false),
        ],
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    for number in 21..=23 {
        follow_ups(
            &fake,
            &subject,
            number,
            false,
            vec![said(number * 10, MAINTAINER, "2026-10-26T12:00:00Z")],
        );
    }
    // Three requests find the items and one reads their repository; two are left to read them.
    let config = outside_config(&json!({"request_budget": 6}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;

    assert!(read.error.is_none(), "{:?}", read.error);
    let stored = pointers(&read);
    assert!(stored.contains("github:example-upstream/tasks#21/comment/210"));
    assert!(stored.contains("github:example-upstream/tasks#22/comment/220"));
    assert!(
        !stored.iter().any(|pointer| pointer.contains("#23")),
        "{stored:?}"
    );
    assert!(stopped_of(&read, &upstream_stream())?);
    assert!(stopped_of(&read, STREAM)?);
    assert_eq!(
        stop_label(&fake, &upstream_stream())?,
        Some("outside-budget")
    );
    assert!(lists_cursor(&read)?.contains("example-upstream/tasks#23~"));

    let second = next_request(&first, &read)?;
    lists_quiet(&fake, OVERLAPPED)?;
    item_reads(
        &fake,
        &subject,
        23,
        found(UPSTREAM, 23, "2026-10-26T12:00:00Z", false),
    );
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert_eq!(
        pointers(&again),
        BTreeSet::from([
            "github:example-upstream/tasks#23".to_owned(),
            "github:example-upstream/tasks#23/comment/230".to_owned(),
        ])
    );
    assert!(!stopped_of(&again, &upstream_stream())?);
    assert!(!stopped_of(&again, STREAM)?);
    assert!(!lists_cursor(&again)?.contains("pending"));
    Ok(())
}

/// A repository GitHub gives no answer on is not named, and the mark stays, so the next run
/// finds its items again.
#[test]
fn a_repository_github_does_not_answer_holds_the_mark() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (502, json!({"message": "Bad Gateway"})),
    );
    searched(
        &fake,
        false,
        START,
        vec![found(UPSTREAM, 9, "2026-10-26T10:00:00Z", false)],
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.records.is_empty());
    assert_eq!(outcome.streams.keys().collect::<Vec<_>>(), vec![STREAM]);
    assert!(stopped_of(&outcome, STREAM)?);
    assert_eq!(
        lists_cursor(&outcome)?,
        format!("items=held~{WINDOW_END}@{START}")
    );
    Ok(())
}

/// A watched item is read again for 30 days after its last activity, then dropped. Control: an
/// item active since stays watched.
#[test]
fn a_watched_item_is_dropped_thirty_days_after_its_last_activity() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    lists_quiet(&fake, OVERLAPPED)?;
    item_reads(&fake, &subject, 5, issue(5, "2026-09-01T00:00:00Z"));
    item_reads(&fake, &subject, 6, issue(6, "2026-10-20T00:00:00Z"));
    let cursor = concat!(
        "items=example-upstream/tasks#5~2026-10-26T00:00:00Z~2026-10-01T00:00:00Z,",
        "example-upstream/tasks#6~2026-10-26T00:00:00Z~2026-10-01T00:00:00Z",
        "@2026-10-27T00:00:00Z"
    );
    // The window ends at the mark, so this run searches the six hours before it.
    let request = request(BTreeMap::from([(STREAM.to_owned(), cursor.to_owned())]))?;
    let outcome = run(&fake, &request, &outside_config(&json!({}))?)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
    let kept = lists_cursor(&outcome)?;
    assert!(!kept.contains("tasks#5~"), "{kept}");
    assert!(
        kept.contains("example-upstream/tasks#6~2026-10-27T00:00:00Z~2026-11-19T00:00:00Z"),
        "{kept}"
    );
    Ok(())
}

/// An item search names needs no watch, though the activity list names it too: its next change
/// moves it into a later search's range. An item only the activity list names is watched, until
/// search names it.
#[test]
fn only_an_item_search_does_not_name_is_watched() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    searched(
        &fake,
        false,
        START,
        vec![found(UPSTREAM, 31, "2026-10-26T12:00:00Z", false)],
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(
        &fake,
        vec![
            commented(32, "2026-10-26T13:00:00Z"),
            commented(31, "2026-10-26T12:00:00Z"),
        ],
    );
    follow_ups(
        &fake,
        &subject,
        31,
        false,
        vec![said(3101, PERSON, "2026-10-26T12:00:00Z")],
    );
    item_reads(&fake, &subject, 32, issue(32, "2026-10-26T13:00:00Z"));
    follow_ups(
        &fake,
        &subject,
        32,
        false,
        vec![said(3201, PERSON, "2026-10-26T13:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert_eq!(
        lists_cursor(&read)?,
        concat!(
            "items=example-upstream/tasks#31~2026-10-27T00:00:00Z,",
            "example-upstream/tasks#32~2026-10-27T00:00:00Z~2026-11-25T13:00:00Z",
            "@2026-10-27T00:00:00Z"
        )
    );

    // Neither list names either item: the watched one is read, the other is not.
    let second = next_request(&first, &read)?;
    lists_quiet(&fake, OVERLAPPED)?;
    let reads_of_31 = sent(&fake, "/issues/31");
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert!(again.records.is_empty(), "{:?}", pointers(&again));
    assert_eq!(sent(&fake, "/issues/31"), reads_of_31);
    assert!(fake
        .get_log
        .borrow()
        .iter()
        .any(|url| url.ends_with("/issues/32")));

    // Search names the watched item, with a maintainer's answer: it is read, and no longer
    // watched.
    let third_end = "2026-10-27T00:30:00Z";
    let mut third = next_request(&second, &again)?;
    third.window_end = at(third_end)?;
    let from = "2026-10-26T18:15:00Z";
    searched(
        &fake,
        false,
        from,
        vec![found(UPSTREAM, 32, "2026-10-27T00:20:00Z", false)],
    )?;
    searched(&fake, true, from, Vec::new())?;
    follow_ups(
        &fake,
        &subject,
        32,
        false,
        vec![
            said(3201, PERSON, "2026-10-26T13:00:00Z"),
            said(3202, MAINTAINER, "2026-10-27T00:20:00Z"),
        ],
    );
    let last = run(&fake, &third, &config)?;
    assert!(last.error.is_none(), "{:?}", last.error);
    assert!(pointers(&last).contains("github:example-upstream/tasks#32/comment/3202"));
    assert_eq!(
        lists_cursor(&last)?,
        concat!(
            "items=example-upstream/tasks#31~2026-10-27T00:00:00Z,",
            "example-upstream/tasks#32~2026-10-27T00:30:00Z",
            "@2026-10-27T00:30:00Z"
        )
    );
    Ok(())
}

/// Watched items past what the key's limit leaves take turns: each run reads first the item
/// read longest ago, so each is read in the end.
#[test]
fn watched_items_past_the_limit_take_turns() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    for number in 41..=43 {
        item_reads(
            &fake,
            &subject,
            number,
            issue(number, "2026-10-20T00:00:00Z"),
        );
    }
    let cursor = concat!(
        "items=example-upstream/tasks#41~2026-10-26T01:00:00Z~2026-12-01T00:00:00Z,",
        "example-upstream/tasks#42~2026-10-26T02:00:00Z~2026-12-01T00:00:00Z,",
        "example-upstream/tasks#43~2026-10-26T03:00:00Z~2026-12-01T00:00:00Z",
        "@2026-10-27T00:00:00Z"
    );
    // Two searches, one page of the activity list and the read of the items' repository leave
    // one request: one item a run.
    let config = outside_config(&json!({"request_budget": 5}))?;
    let mut request = request(BTreeMap::from([(STREAM.to_owned(), cursor.to_owned())]))?;
    let mut turns = Vec::new();
    for (from, end) in [
        (OVERLAPPED, WINDOW_END),
        (OVERLAPPED, LATER_END),
        ("2026-10-26T18:15:00Z", "2026-10-27T00:30:00Z"),
    ] {
        request.window_end = at(end)?;
        lists_quiet(&fake, from)?;
        let before = fake.get_log.borrow().len();
        let outcome = run(&fake, &request, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(stopped_of(&outcome, &upstream_stream())?);
        let read: Vec<String> = fake
            .get_log
            .borrow()
            .iter()
            .skip(before)
            .filter_map(|url| {
                url.rsplit_once("/issues/")
                    .map(|(_, number)| number.to_owned())
            })
            .collect();
        turns.push(read);
        request = next_request(&request, &outcome)?;
    }
    assert_eq!(
        turns,
        vec![
            vec!["41".to_owned()],
            vec!["42".to_owned()],
            vec!["43".to_owned()]
        ]
    );
    Ok(())
}

/// A full search page splits its time range in two and asks each half, lower first; it never
/// asks again from a time GitHub returned, which can be an item's time after the change that
/// put it in the page. Here the page's item #99 changed after the window end, and a search from
/// its time names only it: the items after the page's last one would be lost.
#[test]
fn a_full_search_page_splits_its_range() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let time = |minute: u64| format!("2026-10-26T{:02}:{:02}:00Z", minute / 60, minute % 60);
    let changed = "2026-10-27T00:00:20Z";
    let item = |number: u64| match number {
        99 => found(UPSTREAM, 99, changed, false),
        100..=110 => found(UPSTREAM, number, &time(621 + number), false),
        _ => found(UPSTREAM, number, &time(number), false),
    };
    let full: Vec<Value> = (1..=100).map(item).collect();
    let issues = search_url(&api_base(), PERSON, false, at(START)?, None, &[]);
    fake.page(
        &issues,
        Page {
            items: full,
            total: Some(110),
            ..Page::default()
        },
    );
    // What a search from the time of the page's last item asks, and GitHub answers.
    searched(&fake, false, changed, vec![item(99)])?;
    searched_range(
        &fake,
        false,
        START,
        "2026-10-26T12:00:00Z",
        (1..=99).map(item).collect(),
    )?;
    searched(
        &fake,
        false,
        "2026-10-26T12:00:00Z",
        (100..=110).map(item).collect(),
    )?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    for number in 1..=110 {
        follow_ups(&fake, &subject, number, false, Vec::new());
    }
    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({"request_budget": 300}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let stored = pointers(&outcome);
    let missing: Vec<u64> = (1..=110)
        .filter(|number| !stored.contains(&format!("github:example-upstream/tasks#{number}")))
        .collect();
    // Item #99 changed after the window end: it is read, and its own record waits for a later
    // run, as the record builders hold back what is after the window end.
    assert_eq!(missing, vec![99]);
    assert_eq!(sent(&fake, "/issues/99/comments"), 1);
    assert!(!stopped_of(&outcome, STREAM)?);
    assert!(lists_cursor(&outcome)?.ends_with(&format!("@{WINDOW_END}")));
    Ok(())
}

/// A full page of a range too short to split in two whole seconds, whose total GitHub says is
/// more than it holds, is no full answer: what it lists is read, and the mark stays where the
/// range starts.
#[test]
fn a_full_page_of_a_range_too_short_to_split_holds_the_mark() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let start = "2026-10-26T23:59:59Z";
    fake.page(
        &search_url(&api_base(), PERSON, false, at(start)?, None, &[]),
        Page {
            items: (1..=100)
                .map(|number| found(UPSTREAM, number, start, false))
                .collect(),
            total: Some(101),
            ..Page::default()
        },
    );
    searched(&fake, true, start, Vec::new())?;
    active(&fake, Vec::new());
    for number in 1..=100 {
        follow_ups(&fake, &subject, number, false, Vec::new());
    }
    let request = request(BTreeMap::from([(STREAM.to_owned(), start.to_owned())]))?;
    let outcome = run(
        &fake,
        &request,
        &outside_config(&json!({"request_budget": 300}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(pointers(&outcome).contains("github:example-upstream/tasks#100"));
    assert!(stopped_of(&outcome, STREAM)?);
    assert_eq!(stop_label(&fake, STREAM)?, Some("search-incomplete"));
    assert_eq!(sent(&fake, "/search/issues"), 2);
    assert!(lists_cursor(&outcome)?.ends_with(&format!("@{start}")));
    Ok(())
}

/// A change the search index shows hours late is found by the next run, which searches six
/// hours back from the last run's mark, and read once: a run that finds the item again
/// unchanged sends no request for it.
#[test]
fn a_change_the_search_index_shows_late_is_read_once() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    // The last run searched to its mark, WINDOW_END, before the index showed the item, which
    // changed three hours before that mark. An hour back from the mark, search does not name
    // it; six hours back, it does.
    let changed = "2026-10-26T21:00:00Z";
    let late = found(UPSTREAM, 61, changed, false);
    lists_quiet(&fake, "2026-10-26T23:00:00Z")?;
    searched(&fake, false, "2026-10-26T18:00:00Z", vec![late.clone()])?;
    searched(&fake, true, "2026-10-26T18:00:00Z", Vec::new())?;
    follow_ups(
        &fake,
        &subject,
        61,
        false,
        vec![said(6101, MAINTAINER, changed)],
    );
    let config = outside_config(&json!({}))?;
    let mut first = request(BTreeMap::from([(
        STREAM.to_owned(),
        format!("items=@{WINDOW_END}"),
    )]))?;
    first.window_end = at(LATER_END)?;
    let read = run(&fake, &first, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(
        pointers(&read).contains("github:example-upstream/tasks#61/comment/6101"),
        "{:?}",
        pointers(&read)
    );

    // The next run finds it again, unchanged: no request is sent for it.
    let end = "2026-10-27T00:30:00Z";
    let mut second = next_request(&first, &read)?;
    second.window_end = at(end)?;
    searched(&fake, false, "2026-10-26T18:15:00Z", vec![late])?;
    searched(&fake, true, "2026-10-26T18:15:00Z", Vec::new())?;
    let reads = sent(&fake, "/issues/61");
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert!(again.records.is_empty(), "{:?}", pointers(&again));
    assert_eq!(sent(&fake, "/issues/61"), reads);
    Ok(())
}

/// An activity list that ends, at GitHub's 300 events, after the time the run reads it from is
/// warned of, and no fourth page is asked for. Control: one that reaches that time is not.
#[test]
fn an_activity_list_that_ends_before_the_time_it_is_read_from_is_warned_of() -> Result<()> {
    let first = events_url(&api_base(), PERSON);
    let pages: Vec<String> = (1..=4)
        .map(|page| {
            if page == 1 {
                first.clone()
            } else {
                format!("{first}&page={page}")
            }
        })
        .collect();
    // 300 events, one a minute back from 23:59, newest first; `oldest` dates the last.
    let listing = |oldest: &str| -> Result<FakeGithub> {
        let fake = fake();
        lists_quiet(&fake, START)?;
        let mut events: Vec<Value> = (0..300_u64)
            .map(|index| {
                let minute = 23 * 60 + 59 - index;
                json!({
                    "id": index.to_string(),
                    "type": "WatchEvent",
                    "repo": {"id": 7003, "name": "example-org/other"},
                    "created_at": format!("2026-10-26T{:02}:{:02}:00Z", minute / 60, minute % 60),
                })
            })
            .collect();
        if let Some(last) = events.last_mut().and_then(Value::as_object_mut) {
            last.insert("created_at".to_owned(), json!(oldest));
        }
        let mut chunks = events.chunks(100);
        for (url, next) in pages.iter().zip(pages.iter().skip(1)) {
            fake.page(
                url,
                Page {
                    items: chunks.next().map(<[Value]>::to_vec).unwrap_or_default(),
                    next: Some(next.clone()),
                    ..Page::default()
                },
            );
        }
        if let Some(last) = pages.last() {
            fake.page(last, page(Vec::new()));
        }
        Ok(fake)
    };
    let gap = |fake: &FakeGithub| -> Result<bool> {
        let outcome = run(
            fake,
            &request(BTreeMap::new())?,
            &outside_config(&json!({}))?,
        )?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(!stopped_of(&outcome, STREAM)?);
        Ok(outcome.warnings.iter().any(|warning| {
            warning
                .message
                .contains("activity list ends at its 300 events")
        }))
    };

    let short = listing("2026-10-26T19:00:00Z")?;
    assert!(gap(&short)?);
    let fourth = pages.last().context("four pages")?;
    assert_eq!(sent(&short, fourth), 0);
    let reached = listing("2026-10-25T23:00:00Z")?;
    assert!(!gap(&reached)?);
    Ok(())
}

/// A failed item read is warned of in the source's own words, under the item's pointer, so a
/// pattern that names the item drops the warning; GitHub's answer reaches only the job log.
#[test]
fn a_failed_item_read_is_warned_of_without_githubs_answer() -> Result<()> {
    let fake = fake();
    lists_quiet(&fake, START)?;
    active(&fake, vec![commented(15, "2026-10-26T12:00:00Z")]);
    fake.failures.borrow_mut().insert(
        format!("{}/repos/{UPSTREAM}/issues/15", api_base()),
        "GitHub answered 500 Internal Server Error example-answer-text".to_owned(),
    );
    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let warning = outcome
        .warnings
        .iter()
        .find(|warning| warning.message.contains("#15"))
        .context("the failed read is warned of")?;
    assert!(
        !warning.message.contains("example-answer-text"),
        "{}",
        warning.message
    );
    assert!(
        warning.whole().contains("example-answer-text"),
        "{}",
        warning.whole()
    );
    assert_eq!(
        warning.about.as_deref(),
        Some("github:example-upstream/tasks#15")
    );
    assert!(stopped_of(&outcome, &upstream_stream())?);
    assert!(lists_cursor(&outcome)?.contains("example-upstream/tasks#15~"));
    Ok(())
}

/// Without the key, the source sends no search, reads no activity list and plans no lists
/// stream.
#[test]
fn no_configuration_sends_no_new_request() -> Result<()> {
    let fake = fake();
    let config = parse_config(&json!({"installations": [1], "person_login": PERSON}))?;
    let outcome = run(&fake, &request(BTreeMap::new())?, &config)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.streams.is_empty(), "{:?}", outcome.streams.keys());
    assert!(
        fake.get_log.borrow().is_empty(),
        "{:?}",
        fake.get_log.borrow()
    );
    assert!(fake.public_reads.borrow().is_empty());
    Ok(())
}

#[test]
fn the_key_needs_the_person_and_reads_its_own_fields() -> Result<()> {
    let old = parse_config(&json!({"installations": [1], "person_login": PERSON}))?;
    assert!(old.outside_items.is_none());
    let set = outside_config(&json!({"exclude_owners": ["example-org"], "request_budget": 50}))?;
    let settings = set.outside_items.context("the key is read")?;
    assert_eq!(settings.exclude_owners, vec!["example-org".to_owned()]);
    assert_eq!(settings.request_budget, 50);
    assert_eq!(
        outside_config(&json!({}))?
            .outside_items
            .context("the key is read")?
            .request_budget,
        100
    );
    let refused = |config: Value, says: &str| -> Result<()> {
        let error = parse_config(&config)
            .err()
            .with_context(|| format!("{config} was taken"))?;
        assert!(format!("{error:#}").contains(says), "{error:#}");
        Ok(())
    };
    refused(json!({"outside_items": {}}), "person_login")?;
    refused(
        json!({"person_login": "example/person", "outside_items": {}}),
        "person_login",
    )?;
    refused(
        json!({"person_login": PERSON, "outside_items": {"request_budget": 0}}),
        "request_budget",
    )?;
    refused(
        json!({"person_login": PERSON, "outside_items": {"exclude_owners": ["example org"]}}),
        "example org",
    )?;
    let many: Vec<String> = (0..11)
        .map(|index| format!("example-org-{index}"))
        .collect();
    refused(
        json!({"person_login": PERSON, "outside_items": {"exclude_owners": many}}),
        "exclude_owners",
    )?;
    refused(
        json!({"person_login": PERSON, "outside_items": {"owners": []}}),
        "owners",
    )?;
    Ok(())
}

/// The search names the person, the kind and the owners left out, and asks for items changed
/// since its start, with no upper bound; a range a full page splits has an end.
#[test]
fn the_search_names_the_person_the_kind_the_range_and_the_owners_left_out() -> Result<()> {
    let owners = ["example-org".to_owned()];
    let url = search_url(
        "https://api.github.com",
        PERSON,
        true,
        at(START)?,
        None,
        &owners,
    );
    assert_eq!(
        url,
        concat!(
            "https://api.github.com/search/issues?q=involves%3Aexample-person%20is%3Apr%20",
            "updated%3A%3E%3D2026-10-26T00%3A00%3A00Z%20-user%3Aexample-org",
            "&sort=updated&order=asc&per_page=100"
        )
    );
    let range = search_url(
        "https://api.github.com",
        PERSON,
        false,
        at(START)?,
        Some(at(WINDOW_END)?),
        &owners,
    );
    assert_eq!(
        range,
        concat!(
            "https://api.github.com/search/issues?q=involves%3Aexample-person%20is%3Aissue%20",
            "updated%3A2026-10-26T00%3A00%3A00Z..2026-10-27T00%3A00%3A00Z%20-user%3Aexample-org",
            "&sort=updated&order=asc&per_page=100"
        )
    );
    assert_eq!(
        events_url("https://api.github.com", PERSON),
        "https://api.github.com/users/example-person/events/public?per_page=100"
    );
    Ok(())
}

/// The lists cursor reads back as it was written, a rewind keeps its watched items and reads
/// each from the rewind's time, and a window holds it without an item a pattern names.
#[test]
fn the_lists_cursor_round_trips_rewinds_and_drops_named_items() -> Result<()> {
    let written = concat!(
        "items=example-upstream/tasks#5~2026-10-27T00:00:00Z~2026-11-26T00:00:00Z,",
        "example-upstream/tasks#6~2026-10-27T00:00:00Z,",
        "example-upstream/tasks#7~2026-10-26T00:00:00Z~pending",
        "@2026-10-27T00:00:00Z"
    );
    let cursor = Cursor::parse(written).context("an outside cursor")??;
    assert_eq!(cursor.to_string(), written);
    assert!(Cursor::parse(WINDOW_END).is_none());
    assert!(Cursor::parse("feed=2026-10-25T10:00:00Z,issue=7@2026-10-01T00:00:00Z").is_none());
    assert!(Cursor::parse(
        "items=example-upstream/tasks#x~2026-10-27T00:00:00Z@2026-10-27T00:00:00Z"
    )
    .is_some_and(|read| read.is_err()));
    assert_eq!(crate::source::cursor_time(written), Some(at(WINDOW_END)?));

    let rewound =
        crate::source::rewind_cursor("github", Some(written), at("2026-10-26T12:00:00Z")?);
    assert_eq!(
        rewound,
        concat!(
            "items=example-upstream/tasks#5~2026-10-26T12:00:00Z~2026-11-26T00:00:00Z,",
            "example-upstream/tasks#6~2026-10-26T12:00:00Z,",
            "example-upstream/tasks#7~2026-10-26T00:00:00Z~pending",
            "@2026-10-26T12:00:00Z"
        )
    );
    // A first run told to read from a fixed time starts there.
    assert_eq!(
        crate::source::rewind_cursor("github", None, at("2026-10-26T02:00:00Z")?),
        "2026-10-26T02:00:00Z"
    );
    check_rewind_stream(STREAM)?;
    for refused in [
        "github:@",
        "github:@example person",
        "github:@example/person",
    ] {
        assert!(check_rewind_stream(refused).is_err(), "{refused}");
    }

    let exclusion = Exclusion::new(&["github:example-upstream/tasks#6".to_owned()])?
        .with_github_schemes(["github".to_owned()]);
    assert_eq!(
        cursor_in_window(STREAM, written, "github", &exclusion).as_deref(),
        Some(concat!(
            "items=example-upstream/tasks#5~2026-10-27T00:00:00Z~2026-11-26T00:00:00Z,",
            "example-upstream/tasks#7~2026-10-26T00:00:00Z~pending",
            "@2026-10-27T00:00:00Z"
        ))
    );
    Ok(())
}

/// The run's first fetch reads from the time a rewind of the lists stream gives it.
#[test]
fn a_first_run_starts_at_the_time_a_rewind_gives() -> Result<()> {
    let fake = fake();
    let from = "2026-10-20T02:00:00Z";
    lists_quiet(&fake, from)?;
    let request = request(BTreeMap::from([(STREAM.to_owned(), from.to_owned())]))?;
    let outcome = run(&fake, &request, &outside_config(&json!({}))?)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!stopped_of(&outcome, STREAM)?);
    assert_eq!(sent(&fake, "updated%3A%3E%3D2026-10-20T02%3A00%3A00Z"), 2);
    Ok(())
}

/// The rule keeps a maintainer's comment on the person's own pull request, as the source
/// stores it.
#[test]
fn a_maintainers_comment_on_the_persons_pull_request_passes_the_rule() -> Result<()> {
    let fake = fake();
    searched(&fake, false, START, Vec::new())?;
    searched(
        &fake,
        true,
        START,
        vec![found(UPSTREAM, 14, "2026-10-26T10:00:00Z", true)],
    )?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &upstream(),
        14,
        true,
        vec![said(1401, MAINTAINER, "2026-10-26T10:00:00Z")],
    );
    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;
    let comment = outcome
        .records
        .iter()
        .find(|record| record.pointer == "github:example-upstream/tasks#14/comment/1401")
        .context("the maintainer's comment is stored")?;

    let tree: TreeConfig = toml::from_str(concat!(
        "version = 1\nid = \"example\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\n",
        "person_login = \"example-person\"\noutside_items = { exclude_owners = [\"example-org\"] }\n"
    ))?;
    let rule = Eligibility::configured(&tree)?;
    assert!(rule.admits(comment));
    // Control: the rule is on, and drops a bot's comment on the same pull request.
    let mut bot = comment.clone();
    bot.raw = json!({"author_type": "Bot"});
    bot.author = Some("example-reviewer[bot]".to_owned());
    assert!(!rule.admits(&bot));
    Ok(())
}

#[test]
fn searches_and_activity_pages_are_counted_apart() -> Result<()> {
    let mut counts = RestCounts::default();
    counts.charge(&search_url(
        "https://api.github.com",
        PERSON,
        false,
        at(START)?,
        None,
        &[],
    ));
    counts.charge(&events_url("https://api.github.com", PERSON));
    counts.charge("https://api.github.com/user/9/events/public?per_page=100&page=2");
    counts.charge("https://api.github.com/repos/example-upstream/tasks/issues/5");
    assert_eq!(
        serde_json::to_value(counts)?,
        json!({"search": 1, "user-events": 2, "comment-parent": 1})
    );
    assert_eq!(counts.total(), 4);
    Ok(())
}

/// A run whose cursor watches [`UPSTREAM`]'s item #5 until 20 November, with the mark at the
/// window end.
fn watching_5() -> Result<TestRequest> {
    request(BTreeMap::from([(
        STREAM.to_owned(),
        concat!(
            "items=example-upstream/tasks#5~2026-10-26T12:00:00Z~2026-11-20T00:00:00Z",
            "@2026-10-27T00:00:00Z"
        )
        .to_owned(),
    )]))
}

/// GitHub answers a watched item that moved with the item it became there: it is no longer
/// read, and nothing of the other item is stored under this repository's name. Each guard stops
/// it alone: an answer from another repository with the same number, and an answer from this
/// repository with another number.
#[test]
fn an_item_moved_to_another_repository_is_no_longer_read() -> Result<()> {
    for (repository, number) in [("example-org/elsewhere", 5), (UPSTREAM, 77)] {
        let fake = fake();
        let subject = upstream();
        lists_quiet(&fake, OVERLAPPED)?;
        let mut moved = issue(number, "2026-10-26T22:00:00Z");
        if let Some(fields) = moved.as_object_mut() {
            let url = format!("{}/repos/{repository}/issues/{number}", api_base());
            fields.insert("url".to_owned(), json!(url));
        }
        item_reads(&fake, &subject, 5, moved);
        follow_ups(
            &fake,
            &subject,
            number,
            false,
            vec![said(7701, MAINTAINER, "2026-10-26T22:00:00Z")],
        );
        let outcome = run(&fake, &watching_5()?, &outside_config(&json!({}))?)?;

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(
            outcome.records.is_empty(),
            "{repository}#{number}: {:?}",
            pointers(&outcome)
        );
        assert_eq!(sent(&fake, "/comments"), 0, "{repository}#{number}");
        let cursor = lists_cursor(&outcome)?;
        assert!(!cursor.contains("tasks#5~"), "{cursor}");
        let warning = outcome
            .warnings
            .iter()
            .find(|warning| warning.message.contains("#5"))
            .context("the move is warned of")?;
        assert!(
            !warning.whole().contains("elsewhere"),
            "{}",
            warning.whole()
        );
    }
    Ok(())
}

/// GitHub answers `410 Gone` to an item deleted after the person took part in it: it is no
/// longer read, as one GitHub answers `404` to, and both streams read to their end.
#[test]
fn a_deleted_item_github_answers_410_to_is_no_longer_read() -> Result<()> {
    let fake = fake();
    lists_quiet(&fake, OVERLAPPED)?;
    fake.statuses
        .borrow_mut()
        .insert(format!("{}/repos/{UPSTREAM}/issues/5", api_base()), 410);
    let outcome = run(&fake, &watching_5()?, &outside_config(&json!({}))?)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let cursor = lists_cursor(&outcome)?;
    assert!(!cursor.contains("tasks#5~"), "{cursor}");
    assert!(!stopped_of(&outcome, &upstream_stream())?);
    assert!(!stopped_of(&outcome, STREAM)?);
    Ok(())
}

/// The activity list names the person's action on every run for hours after it: a run after
/// the one that read the item sends no request for its comments and stores nothing again.
#[test]
fn an_action_the_activity_list_names_again_is_not_read_again() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let acted_at = "2026-10-26T23:50:00Z";
    searched(&fake, false, START, Vec::new())?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, vec![commented(71, acted_at)]);
    item_reads(&fake, &subject, 71, issue(71, acted_at));
    follow_ups(
        &fake,
        &subject,
        71,
        false,
        vec![said(7101, PERSON, acted_at)],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(pointers(&read).contains("github:example-upstream/tasks#71/comment/7101"));

    // The list names the same action on the next run.
    let second = next_request(&first, &read)?;
    searched(&fake, false, OVERLAPPED, Vec::new())?;
    searched(&fake, true, OVERLAPPED, Vec::new())?;
    let comment_reads = sent(&fake, "/issues/71/comments");
    let again = run(&fake, &second, &config)?;
    assert!(again.error.is_none(), "{:?}", again.error);
    assert!(again.records.is_empty(), "{:?}", pointers(&again));
    assert_eq!(sent(&fake, "/issues/71/comments"), comment_reads);
    Ok(())
}

/// The `rest` counts of the last `request-counts` line `fake` logged for `stream`, as JSON.
fn counts_of(fake: &FakeGithub, stream: &str) -> Result<Value> {
    let lines = fake.logged.borrow();
    let rest = lines
        .iter()
        .rev()
        .find_map(|event| match event {
            Event::RequestCounts {
                stream: named,
                rest,
                ..
            } if named == stream => Some(*rest),
            _ => None,
        })
        .context("missing request-counts line")?;
    Ok(serde_json::to_value(rest)?)
}

/// Each repository the lists name is asked of GitHub once a run, however many of its items they
/// name, and the read is charged to the key's limit and counted as `repository`. Control: a run
/// whose limit the lists spent asks it nothing, and holds the mark for the items it could not
/// read.
#[test]
fn a_repository_read_is_charged_to_the_limit_and_counted() -> Result<()> {
    let items = vec![
        found(UPSTREAM, 91, "2026-10-26T10:00:00Z", false),
        found(UPSTREAM, 92, "2026-10-26T11:00:00Z", false),
    ];
    let listing = |budget: u32| -> Result<(FakeGithub, SourceOutcome)> {
        let fake = fake();
        searched(&fake, false, START, items.clone())?;
        searched(&fake, true, START, Vec::new())?;
        active(&fake, Vec::new());
        for number in [91, 92] {
            follow_ups(&fake, &upstream(), number, false, Vec::new());
        }
        let config = outside_config(&json!({ "request_budget": budget }))?;
        let outcome = run(&fake, &request(BTreeMap::new())?, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        Ok((fake, outcome))
    };

    let (read, outcome) = listing(100)?;
    assert_eq!(read.public_reads.borrow().len(), 1);
    assert_eq!(counts_of(&read, STREAM)?.get("repository"), Some(&json!(1)));
    assert_eq!(pointers(&outcome).len(), 2, "{:?}", pointers(&outcome));
    // Two searches and one page of the activity list spend a limit of three.
    let (spent, outcome) = listing(3)?;
    assert!(spent.public_reads.borrow().is_empty());
    assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
    assert!(stopped_of(&outcome, STREAM)?);
    assert_eq!(lists_cursor(&outcome)?, format!("items=@{START}"));
    Ok(())
}

/// A repository GitHub never answers, as when it keeps failing with `500`: its watched
/// item is kept until its watch ends, an item whose watch ended is dropped, the window's words
/// do not name it, and the mark moves, since no item a list named waits on it.
#[test]
fn a_repository_that_never_answers_lets_its_watches_end_and_the_mark_move() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (500, json!({"message": "Server Error"})),
    );
    lists_quiet(&fake, OVERLAPPED)?;
    let cursor = concat!(
        "items=example-upstream/tasks#5~2026-10-26T12:00:00Z~2026-11-20T00:00:00Z,",
        "example-upstream/tasks#6~2026-09-20T00:00:00Z~2026-10-20T00:00:00Z",
        "@2026-10-27T00:00:00Z"
    );
    let mut request = request(BTreeMap::from([(STREAM.to_owned(), cursor.to_owned())]))?;
    request.window_end = at(LATER_END)?;
    let outcome = run(&fake, &request, &outside_config(&json!({}))?)?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
    assert_eq!(
        lists_cursor(&outcome)?,
        concat!(
            "items=example-upstream/tasks#5~2026-10-26T12:00:00Z~2026-11-20T00:00:00Z",
            "@2026-10-27T00:15:00Z"
        )
    );
    assert!(!stopped_of(&outcome, STREAM)?);
    assert!(outcome
        .warnings
        .iter()
        .all(|warning| !warning.message.contains("example-upstream")));
    Ok(())
}

/// The run after one that held the mark for a repository GitHub gave no answer on reads the
/// repository's item once GitHub answers, and moves the mark.
#[test]
fn the_run_after_a_repository_answers_again_reads_its_items() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (502, json!({"message": "Bad Gateway"})),
    );
    let item = found(UPSTREAM, 9, "2026-10-26T10:00:00Z", false);
    searched(&fake, false, START, vec![item.clone()])?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &upstream(),
        9,
        false,
        vec![said(901, MAINTAINER, "2026-10-26T10:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let held = run(&fake, &first, &config)?;
    assert!(held.records.is_empty(), "{:?}", pointers(&held));
    assert_eq!(
        lists_cursor(&held)?,
        format!("items=held~{WINDOW_END}@{START}")
    );

    fake.public
        .insert(UPSTREAM.to_owned(), shown(UPSTREAM, UPSTREAM_ID, false));
    let second = next_request(&first, &held)?;
    let from = "2026-10-25T18:00:00Z";
    searched(&fake, false, from, vec![item])?;
    searched(&fake, true, from, Vec::new())?;
    let read = run(&fake, &second, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(pointers(&read).contains("github:example-upstream/tasks#9/comment/901"));
    assert!(lists_cursor(&read)?.ends_with(&format!("@{LATER_END}")));
    Ok(())
}

/// GitHub refuses the person's issue search twice to protect its rate limit: the run stores
/// nothing, and holds the mark where the search began, so the next run searches again.
#[test]
fn a_search_github_refuses_holds_the_mark() -> Result<()> {
    let fake = fake();
    let refused = Page {
        kind: PageKind::Throttled(crate::api::github::Throttled {
            status: 403,
            retry_after: Some(std::time::Duration::ZERO),
            remaining: Some(4000),
            resource: None,
        }),
        ..Page::default()
    };
    let issues = search_url(&api_base(), PERSON, false, at(START)?, None, &[]);
    fake.page(&issues, refused);
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
    assert!(stopped_of(&outcome, STREAM)?);
    assert_eq!(stop_label(&fake, STREAM)?, Some("rest-throttled"));
    assert_eq!(lists_cursor(&outcome)?, format!("items=@{START}"));
    Ok(())
}

/// An item whose last change is after the window end is found by the search of the window,
/// which has no upper bound: GitHub's search bounded at the window end does not name it, and
/// the next run's starts after the maintainer's comment within the window. The comment within
/// the window is stored now; the one after the window end is held back, and stored by the next
/// run.
#[test]
fn an_item_changed_after_the_window_end_is_read_to_the_window_end() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let after = "2026-10-27T00:00:20Z";
    let item = found(UPSTREAM, 81, after, false);
    // What GitHub answers a search bounded at the window end: the item changed after it.
    searched_range(&fake, false, START, WINDOW_END, Vec::new())?;
    searched_range(&fake, true, START, WINDOW_END, Vec::new())?;
    searched(&fake, false, START, vec![item.clone()])?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &subject,
        81,
        false,
        vec![
            said(8101, MAINTAINER, "2026-10-26T04:00:00Z"),
            said(8102, MAINTAINER, after),
        ],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;

    assert!(read.error.is_none(), "{:?}", read.error);
    let stored = pointers(&read);
    assert!(
        stored.contains("github:example-upstream/tasks#81/comment/8101"),
        "{stored:?}"
    );
    assert!(
        !stored.contains("github:example-upstream/tasks#81/comment/8102"),
        "{stored:?}"
    );

    let second = next_request(&first, &read)?;
    searched(&fake, false, OVERLAPPED, vec![item])?;
    searched(&fake, true, OVERLAPPED, Vec::new())?;
    let later = run(&fake, &second, &config)?;
    assert!(later.error.is_none(), "{:?}", later.error);
    let stored = pointers(&later);
    assert!(
        stored.contains("github:example-upstream/tasks#81/comment/8102"),
        "{stored:?}"
    );
    assert!(
        !stored.contains("github:example-upstream/tasks#81/comment/8101"),
        "{stored:?}"
    );
    Ok(())
}

/// A full page that holds every item GitHub says match (`total_count`) is a full answer, however
/// short its range: the mark moves.
#[test]
fn a_full_page_that_holds_the_whole_total_is_complete() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let start = "2026-10-26T23:59:59Z";
    searched(
        &fake,
        false,
        start,
        (1..=100)
            .map(|number| found(UPSTREAM, number, start, false))
            .collect(),
    )?;
    searched(&fake, true, start, Vec::new())?;
    active(&fake, Vec::new());
    for number in 1..=100 {
        follow_ups(&fake, &subject, number, false, Vec::new());
    }
    let request = request(BTreeMap::from([(STREAM.to_owned(), start.to_owned())]))?;
    let outcome = run(
        &fake,
        &request,
        &outside_config(&json!({"request_budget": 300}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(!stopped_of(&outcome, STREAM)?);
    assert_eq!(sent(&fake, "/search/issues"), 2);
    assert!(lists_cursor(&outcome)?.ends_with(&format!("@{WINDOW_END}")));
    Ok(())
}

/// Repositories past what the key's limit leaves take turns, the one read longest ago first, and
/// a repository is checked only while the limit left after the check covers the items of those
/// already checked: every run reads items, and every item is read in the end.
#[test]
fn repositories_past_the_limit_take_turns_and_every_run_reads_items() -> Result<()> {
    let mut fake = fake();
    let items = six_repositories(&mut fake, "2026-10-26");
    searched(&fake, false, START, items.clone())?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    // Two searches and one activity page leave six requests: three repositories and their items.
    let config = outside_config(&json!({"request_budget": 9}))?;
    let first = request(BTreeMap::new())?;
    let one = run(&fake, &first, &config)?;
    assert!(one.error.is_none(), "{:?}", one.error);
    let mut read = pointers(&one);
    assert_eq!(read.len(), 3, "{read:?}");

    let second = next_request(&first, &one)?;
    let from = "2026-10-25T18:00:00Z";
    searched(&fake, false, from, items)?;
    searched(&fake, true, from, Vec::new())?;
    let two = run(&fake, &second, &config)?;
    assert!(two.error.is_none(), "{:?}", two.error);
    let stored = pointers(&two);
    assert_eq!(stored.len(), 3, "{stored:?}");
    assert!(stored.is_disjoint(&read), "{stored:?} {read:?}");
    read.extend(stored);
    assert_eq!(read.len(), 6, "{read:?}");
    assert!(lists_cursor(&two)?.ends_with(&format!("@{LATER_END}")));
    Ok(())
}

/// GitHub answers `451` for a repository blocked by law, a refusal as `403` and `404` are: the
/// item search keeps naming is dropped, nothing names it, and the mark moves on each run.
#[test]
fn a_repository_blocked_by_law_is_refused() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (451, json!({"message": "Unavailable For Legal Reasons"})),
    );
    let item = found(UPSTREAM, 9, "2026-10-26T10:00:00Z", false);
    let config = outside_config(&json!({}))?;
    let mut request = request(BTreeMap::new())?;
    for (from, end) in [(START, WINDOW_END), (OVERLAPPED, LATER_END)] {
        searched(&fake, false, from, vec![item.clone()])?;
        searched(&fake, true, from, Vec::new())?;
        active(&fake, Vec::new());
        request.window_end = at(end)?;
        let outcome = run(&fake, &request, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
        assert_eq!(lists_cursor(&outcome)?, format!("items=@{end}"));
        assert!(!stopped_of(&outcome, STREAM)?);
        request = next_request(&request, &outcome)?;
    }
    Ok(())
}

/// A repository GitHub keeps giving no answer on holds the mark, for an item search keeps
/// naming, for 24 hours of runs, counted from the window end of the run that began the hold,
/// which the cursor keeps; then the mark moves on, and the cursor never names the item.
#[test]
fn an_unanswered_repository_holds_the_mark_for_a_day_of_runs() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (500, json!({"message": "Server Error"})),
    );
    let item = found(UPSTREAM, 9, "2026-10-26T10:00:00Z", false);
    let config = outside_config(&json!({}))?;
    let held = "items=held~2026-10-27T00:00:00Z@2026-10-26T00:00:00Z";
    let mut request = request(BTreeMap::new())?;
    for (from, end, cursor) in [
        (START, WINDOW_END, held),
        ("2026-10-25T18:00:00Z", "2026-10-27T12:00:00Z", held),
        (
            "2026-10-25T18:00:00Z",
            "2026-10-28T00:00:00Z",
            "items=@2026-10-28T00:00:00Z",
        ),
    ] {
        searched(&fake, false, from, vec![item.clone()])?;
        searched(&fake, true, from, Vec::new())?;
        active(&fake, Vec::new());
        request.window_end = at(end)?;
        let outcome = run(&fake, &request, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert!(outcome.records.is_empty(), "{:?}", pointers(&outcome));
        assert_eq!(lists_cursor(&outcome)?, cursor, "{end}");
        request = next_request(&request, &outcome)?;
    }
    Ok(())
}

/// A comment whose own address names another repository or another number, as when the item
/// moved between the search answer and the request for its comments, is not stored, and the item
/// is kept for the next run, whose own read of it decides. Each guard stops it alone; control: a comment of the item itself is stored.
#[test]
fn a_comment_of_another_item_is_not_stored() -> Result<()> {
    for (repository, number, kept) in [
        (UPSTREAM, 83, true),
        ("example-org/private", 83, false),
        (UPSTREAM, 84, false),
    ] {
        let fake = fake();
        let found_item = found(UPSTREAM, 83, "2026-10-26T10:00:00Z", false);
        searched(&fake, false, START, vec![found_item])?;
        searched(&fake, true, START, Vec::new())?;
        active(&fake, Vec::new());
        let mut comment = said(8301, MAINTAINER, "2026-10-26T10:00:00Z");
        if let Some(fields) = comment.as_object_mut() {
            let url = format!("{}/repos/{repository}/issues/{number}", api_base());
            fields.insert("issue_url".to_owned(), json!(url));
        }
        follow_ups(&fake, &upstream(), 83, false, vec![comment]);
        let outcome = run(
            &fake,
            &request(BTreeMap::new())?,
            &outside_config(&json!({}))?,
        )?;

        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let stored = pointers(&outcome);
        let case = format!("{repository}#{number}: {stored:?}");
        assert_eq!(
            stored.contains("github:example-upstream/tasks#83/comment/8301"),
            kept,
            "{case}"
        );
        if !kept {
            assert!(stored.is_empty(), "{case}");
            assert!(lists_cursor(&outcome)?.contains("tasks#83~"), "{case}");
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|warning| warning.message.contains("#83")),
                "{case}"
            );
            assert!(
                outcome
                    .warnings
                    .iter()
                    .all(|warning| !warning.whole().contains("private")),
                "{case}"
            );
        }
    }
    Ok(())
}

/// Six public repositories, `example-upstream/repo-1` to `repo-6`, each with its item of the
/// same number, which search answers as changed on `day` (`YYYY-MM-DD`): the items, in order.
fn six_repositories(fake: &mut FakeGithub, day: &str) -> Vec<Value> {
    let mut items = Vec::new();
    for number in 1..=6_u64 {
        let name = format!("repo-{number}");
        let full_name = format!("example-upstream/{name}");
        fake.public
            .insert(full_name.clone(), shown(&full_name, 7100 + number, false));
        let subject = Repo {
            id: 7100 + number,
            ..repo("example-upstream", &name)
        };
        follow_ups(fake, &subject, number, false, Vec::new());
        items.push(found(
            &full_name,
            number,
            &format!("{day}T1{number}:00:00Z"),
            false,
        ));
    }
    items
}

/// A rewind of several days whose items take more than one run's limit holds the mark where the
/// rewind began until every item is read: none is dropped, however far behind the window end.
#[test]
fn a_rewind_of_days_past_the_limit_reads_every_item() -> Result<()> {
    let mut fake = fake();
    let rewound = "2026-10-22T00:00:00Z";
    let items = six_repositories(&mut fake, "2026-10-22");
    searched(&fake, false, rewound, items.clone())?;
    searched(&fake, true, rewound, Vec::new())?;
    active(&fake, Vec::new());
    let config = outside_config(&json!({"request_budget": 9}))?;
    let first = request(BTreeMap::from([(STREAM.to_owned(), rewound.to_owned())]))?;
    let one = run(&fake, &first, &config)?;
    assert!(one.error.is_none(), "{:?}", one.error);
    let mut read = pointers(&one);
    assert_eq!(read.len(), 3, "{read:?}");
    assert!(lists_cursor(&one)?.ends_with(&format!("@{rewound}")));

    let second = next_request(&first, &one)?;
    let from = "2026-10-21T18:00:00Z";
    searched(&fake, false, from, items)?;
    searched(&fake, true, from, Vec::new())?;
    let two = run(&fake, &second, &config)?;
    assert!(two.error.is_none(), "{:?}", two.error);
    read.extend(pointers(&two));
    assert_eq!(read.len(), 6, "{read:?}");
    assert!(lists_cursor(&two)?.ends_with(&format!("@{LATER_END}")));
    Ok(())
}

/// A rewind of several days whose first run gets no answer on a repository, and whose second
/// does: the repository's item is read from where the rewind began.
#[test]
fn a_rewind_reads_a_repository_that_answers_on_the_next_run() -> Result<()> {
    let mut fake = fake();
    fake.public.insert(
        UPSTREAM.to_owned(),
        (500, json!({"message": "Server Error"})),
    );
    let rewound = "2026-10-22T00:00:00Z";
    let item = found(UPSTREAM, 9, "2026-10-22T10:00:00Z", false);
    searched(&fake, false, rewound, vec![item.clone()])?;
    searched(&fake, true, rewound, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &upstream(),
        9,
        false,
        vec![said(901, MAINTAINER, "2026-10-22T10:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::from([(STREAM.to_owned(), rewound.to_owned())]))?;
    let held = run(&fake, &first, &config)?;
    assert!(held.records.is_empty(), "{:?}", pointers(&held));
    assert_eq!(
        lists_cursor(&held)?,
        format!("items=held~{WINDOW_END}@{rewound}")
    );

    fake.public
        .insert(UPSTREAM.to_owned(), shown(UPSTREAM, UPSTREAM_ID, false));
    let second = next_request(&first, &held)?;
    let from = "2026-10-21T18:00:00Z";
    searched(&fake, false, from, vec![item])?;
    searched(&fake, true, from, Vec::new())?;
    let read = run(&fake, &second, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(pointers(&read).contains("github:example-upstream/tasks#9/comment/901"));
    let cursor = lists_cursor(&read)?;
    assert!(!cursor.contains("held~"), "{cursor}");
    assert!(cursor.ends_with(&format!("@{LATER_END}")), "{cursor}");
    Ok(())
}

/// Watched pull requests in three repositories, each taking four requests, with a limit that
/// leaves six: a run reserves what a pull request takes before it checks another repository, so
/// each run reads one to its end, and all are read in the end.
#[test]
fn watched_pull_requests_in_many_repositories_are_each_read_to_their_end() -> Result<()> {
    let mut fake = fake();
    six_repositories(&mut fake, "2026-10-26");
    for number in 1..=3_u64 {
        let subject = Repo {
            id: 7100 + number,
            ..repo("example-upstream", &format!("repo-{number}"))
        };
        let mut pull = issue(number, "2026-10-26T20:00:00Z");
        if let Some(fields) = pull.as_object_mut() {
            let url = format!(
                "{}/repos/example-upstream/repo-{number}/pulls/{number}",
                api_base()
            );
            fields.insert("pull_request".to_owned(), json!({ "url": url }));
        }
        item_reads(&fake, &subject, number, pull);
        follow_ups(
            &fake,
            &subject,
            number,
            true,
            vec![said(number * 100, MAINTAINER, "2026-10-26T20:00:00Z")],
        );
    }
    let cursor = concat!(
        "items=example-upstream/repo-1#1~2026-10-26T01:00:00Z~2026-12-01T00:00:00Z,",
        "example-upstream/repo-2#2~2026-10-26T02:00:00Z~2026-12-01T00:00:00Z,",
        "example-upstream/repo-3#3~2026-10-26T03:00:00Z~2026-12-01T00:00:00Z",
        "@2026-10-27T00:00:00Z"
    );
    let config = outside_config(&json!({"request_budget": 9}))?;
    let mut request = request(BTreeMap::from([(STREAM.to_owned(), cursor.to_owned())]))?;
    let mut turns = Vec::new();
    for (from, end) in [
        (OVERLAPPED, WINDOW_END),
        (OVERLAPPED, LATER_END),
        ("2026-10-26T18:15:00Z", "2026-10-27T00:30:00Z"),
    ] {
        request.window_end = at(end)?;
        lists_quiet(&fake, from)?;
        let outcome = run(&fake, &request, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let comments: Vec<String> = pointers(&outcome)
            .into_iter()
            .filter(|pointer| pointer.contains("/comment/"))
            .collect();
        turns.push(comments);
        request = next_request(&request, &outcome)?;
    }
    assert_eq!(
        turns,
        vec![
            vec!["github:example-upstream/repo-1#1/comment/100".to_owned()],
            vec!["github:example-upstream/repo-2#2/comment/200".to_owned()],
            vec!["github:example-upstream/repo-3#3/comment/300".to_owned()],
        ]
    );
    Ok(())
}

/// A repository read GitHub refuses to protect its rate limit, with none of it left, on every run
/// for more than 24 hours of window ends is a limit stop: it holds the mark with no bound and
/// begins no hold for a repository that does not answer. The item is read once the refusal ends.
#[test]
fn a_repository_read_refused_for_the_rate_limit_holds_the_mark_until_it_is_read() -> Result<()> {
    let fake = fake();
    let item = found(UPSTREAM, 9, "2026-10-26T10:00:00Z", false);
    follow_ups(
        &fake,
        &upstream(),
        9,
        false,
        vec![said(901, MAINTAINER, "2026-10-26T10:00:00Z")],
    );
    let config = outside_config(&json!({}))?;
    let mut request = request(BTreeMap::new())?;
    for (from, end, refused) in [
        (START, WINDOW_END, true),
        ("2026-10-25T18:00:00Z", "2026-10-27T12:00:00Z", true),
        ("2026-10-25T18:00:00Z", "2026-10-28T00:00:00Z", true),
        ("2026-10-25T18:00:00Z", "2026-10-28T00:15:00Z", false),
    ] {
        searched(&fake, false, from, vec![item.clone()])?;
        searched(&fake, true, from, Vec::new())?;
        active(&fake, Vec::new());
        if refused {
            fake.public_throttles.borrow_mut().insert(
                UPSTREAM.to_owned(),
                crate::api::github::Throttled {
                    status: 403,
                    retry_after: Some(std::time::Duration::ZERO),
                    remaining: Some(0),
                    resource: None,
                },
            );
        }
        request.window_end = at(end)?;
        let outcome = run(&fake, &request, &config)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let stored = pointers(&outcome);
        let cursor = lists_cursor(&outcome)?;
        if refused {
            assert!(stored.is_empty(), "{end}: {stored:?}");
            assert_eq!(cursor, format!("items=@{START}"), "{end}");
        } else {
            assert!(
                stored.contains("github:example-upstream/tasks#9/comment/901"),
                "{stored:?}"
            );
            assert!(cursor.ends_with(&format!("@{end}")), "{cursor}");
        }
        request = next_request(&request, &outcome)?;
    }
    Ok(())
}

/// A rewind more than 30 days back keeps, as it was, a pending entry whose repository the limit
/// defers: the limit, not GitHub, kept the run from reading it, so its place is not lost.
#[test]
fn a_rewind_past_thirty_days_keeps_a_pending_entry_the_limit_defers() -> Result<()> {
    let fake = fake();
    let stored = "items=example-upstream/tasks#5~2026-10-26T12:00:00Z~pending@2026-10-27T00:00:00Z";
    let cursor = Cursor::parse(stored)
        .context("a lists cursor")??
        .rewound(at("2026-09-20T00:00:00Z")?)
        .to_string();
    lists_quiet(&fake, "2026-09-19T18:00:00Z")?;
    // Two searches and one activity page leave one request, too few to check a repository.
    let config = outside_config(&json!({"request_budget": 4}))?;
    let request = request(BTreeMap::from([(STREAM.to_owned(), cursor)]))?;
    let outcome = run(&fake, &request, &config)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let cursor = lists_cursor(&outcome)?;
    assert!(
        cursor.contains("example-upstream/tasks#5~2026-09-20T00:00:00Z~pending"),
        "{cursor}"
    );
    Ok(())
}

/// A repository renamed between the search answer and the request for an item's comments: the
/// comment, which names the new name, is not stored, and the item is kept. The next run, whose
/// lists no longer name the item, finds the repository's new name through the old one, and reads
/// the item there from where it was read through.
#[test]
fn an_item_whose_repository_is_renamed_between_two_requests_is_read_under_its_new_name(
) -> Result<()> {
    let mut fake = fake();
    let renamed = "example-upstream/renamed";
    let comment = |id: u64| {
        let mut comment = said(id, MAINTAINER, "2026-10-26T10:00:00Z");
        if let Some(fields) = comment.as_object_mut() {
            let url = format!("{}/repos/{renamed}/issues/85", api_base());
            fields.insert("issue_url".to_owned(), json!(url));
        }
        comment
    };
    let found_item = found(UPSTREAM, 85, "2026-10-26T10:00:00Z", false);
    searched(&fake, false, START, vec![found_item])?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(&fake, &upstream(), 85, false, vec![comment(8501)]);
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let kept = run(&fake, &first, &config)?;
    assert!(kept.records.is_empty(), "{:?}", pointers(&kept));
    let cursor = lists_cursor(&kept)?;
    assert!(cursor.contains("example-upstream/tasks#85~"), "{cursor}");

    let moved = Repo {
        id: UPSTREAM_ID,
        ..repo("example-upstream", "renamed")
    };
    fake.public
        .insert(UPSTREAM.to_owned(), shown(renamed, UPSTREAM_ID, false));
    let second = next_request(&first, &kept)?;
    lists_quiet(&fake, OVERLAPPED)?;
    item_reads(&fake, &moved, 85, issue(85, "2026-10-26T10:00:00Z"));
    follow_ups(&fake, &moved, 85, false, vec![comment(8501)]);
    let read = run(&fake, &second, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    let stored = pointers(&read);
    assert!(
        stored.contains("github:example-upstream/renamed#85/comment/8501"),
        "{stored:?}"
    );
    Ok(())
}

/// `item` as GitHub answers it, opened at `created`.
fn opened_at(mut item: Value, created: &str) -> Value {
    if let Some(fields) = item.as_object_mut() {
        fields.insert("created_at".to_owned(), json!(created));
    }
    item
}

/// A review by `login`, of GitHub's account kind `kind`, submitted at `submitted`.
fn reviewed(id: u64, login: &str, kind: &str, submitted: &str) -> Value {
    json!({
        "id": id,
        "body": format!("review {id}"),
        "state": "COMMENTED",
        "user": {"login": login, "id": id, "type": kind},
        "submitted_at": submitted,
    })
}

/// [`UPSTREAM`]'s pull request `number` has `comments`, `reviews` and no review comment.
fn pull_follow_ups(fake: &FakeGithub, number: u64, comments: Vec<Value>, reviews: Vec<Value>) {
    let base = api_base();
    let subject = upstream();
    fake.page(&issue_comments_url(&base, &subject, number), page(comments));
    fake.page(&pull_reviews_url(&base, &subject, number), page(reviews));
    fake.page(
        &pull_review_comments_url(&base, &subject, number),
        page(Vec::new()),
    );
}

/// The pointer of `part` of [`UPSTREAM`]'s item `number`: its own text when `part` is empty.
fn upstream_pointer(number: u64, part: &str) -> String {
    format!("github:{UPSTREAM}#{number}{part}")
}

/// Pull request 40, opened two months before the run, whose head branch was just deleted: that
/// moved its `updated_at` into the run's search, and nothing was written on it since its bots'
/// reviews long ago.
fn old_pull_with_its_branch_deleted(fake: &FakeGithub, comments: Vec<Value>) -> Result<()> {
    let pull = opened_at(
        found(UPSTREAM, 40, "2026-10-26T10:00:00Z", true),
        "2026-08-20T09:00:00Z",
    );
    searched(fake, false, START, Vec::new())?;
    searched(fake, true, START, vec![pull])?;
    active(fake, Vec::new());
    pull_follow_ups(
        fake,
        40,
        comments,
        vec![
            reviewed(4001, "example-reviewer[bot]", "Bot", "2026-08-21T09:00:00Z"),
            reviewed(4002, MAINTAINER, "User", "2026-08-22T09:00:00Z"),
        ],
    );
    Ok(())
}

/// An item the store may never have held is read whole when it changed, so the reader names
/// each record it sends that was written more than a day before the time the item is read from
/// (`history`): the fetch keeps such a record only where the store holds its message. Of an old
/// pull request whose only change is its deleted branch, that is everything: its text, opened
/// months before the run's lists begin, and each review, submitted months before then.
#[test]
fn an_old_pull_request_whose_branch_was_deleted_names_all_it_sends_as_history() -> Result<()> {
    let fake = fake();
    old_pull_with_its_branch_deleted(&fake, Vec::new())?;

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let sent = BTreeSet::from([
        upstream_pointer(40, ""),
        upstream_pointer(40, "/review/4001"),
        upstream_pointer(40, "/review/4002"),
    ]);
    assert_eq!(pointers(&outcome), sent, "control: the reader sends them");
    assert_eq!(outcome.history, sent);
    Ok(())
}

/// Of an old pull request with one new comment, the comment is not history: the fetch delivers
/// it, and the text and the reviews written before the run's lists begin go beside it only as
/// history. The number of requests stays that of any pull request: the item came with search,
/// so a comments, a reviews and a review comments listing.
#[test]
fn an_old_pull_request_with_a_new_comment_names_only_the_older_messages_as_history() -> Result<()> {
    let fake = fake();
    old_pull_with_its_branch_deleted(&fake, vec![said(4101, MAINTAINER, "2026-10-26T10:00:00Z")])?;

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(pointers(&outcome).contains(&upstream_pointer(40, "/comment/4101")));
    assert_eq!(
        outcome.history,
        BTreeSet::from([
            upstream_pointer(40, ""),
            upstream_pointer(40, "/review/4001"),
            upstream_pointer(40, "/review/4002"),
        ])
    );
    assert_eq!(sent(&fake, "/issues/40"), 1);
    assert_eq!(sent(&fake, "/pulls/40"), 2);
    Ok(())
}

/// An item opened after the run's lists begin is new whole: neither its text nor its review is
/// history, beside an old pull request whose text and reviews are.
#[test]
fn an_item_opened_since_the_last_run_is_no_history() -> Result<()> {
    let fake = fake();
    old_pull_with_its_branch_deleted(&fake, Vec::new())?;
    let fresh = opened_at(
        found(UPSTREAM, 41, "2026-10-26T11:00:00Z", true),
        "2026-10-26T09:00:00Z",
    );
    searched(
        &fake,
        true,
        START,
        vec![
            opened_at(
                found(UPSTREAM, 40, "2026-10-26T10:00:00Z", true),
                "2026-08-20T09:00:00Z",
            ),
            fresh,
        ],
    )?;
    pull_follow_ups(
        &fake,
        41,
        vec![said(4111, MAINTAINER, "2026-10-26T10:30:00Z")],
        vec![reviewed(4112, MAINTAINER, "User", "2026-10-26T11:00:00Z")],
    );

    let outcome = run(
        &fake,
        &request(BTreeMap::new())?,
        &outside_config(&json!({}))?,
    )?;

    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let stored = pointers(&outcome);
    for part in ["", "/comment/4111", "/review/4112"] {
        assert!(stored.contains(&upstream_pointer(41, part)), "{stored:?}");
    }
    assert_eq!(
        outcome.history,
        BTreeSet::from([
            upstream_pointer(40, ""),
            upstream_pointer(40, "/review/4001"),
            upstream_pointer(40, "/review/4002"),
        ])
    );
    Ok(())
}

/// An issue opened a minute before the window end and commented on after it: the first run
/// holds its text for the next window, yet reads the issue to the window end. The next run reads
/// the text from there, and the text is not history, as no window delivered it. Control: a pull
/// request opened months before, which the second run reads first, and its review submitted
/// months before, are history.
#[test]
fn an_item_held_past_the_window_end_is_no_history_in_the_next_run() -> Result<()> {
    let fake = fake();
    let subject = upstream();
    let after = "2026-10-27T00:00:20Z";
    let item = opened_at(found(UPSTREAM, 81, after, false), "2026-10-26T23:59:00Z");
    searched_range(&fake, false, START, WINDOW_END, Vec::new())?;
    searched_range(&fake, true, START, WINDOW_END, Vec::new())?;
    searched(&fake, false, START, vec![item.clone()])?;
    searched(&fake, true, START, Vec::new())?;
    active(&fake, Vec::new());
    follow_ups(
        &fake,
        &subject,
        81,
        false,
        vec![said(8101, "example-ci[bot]", after)],
    );
    let config = outside_config(&json!({}))?;
    let first = request(BTreeMap::new())?;
    let read = run(&fake, &first, &config)?;
    assert!(read.error.is_none(), "{:?}", read.error);
    assert!(
        !pointers(&read).contains(&upstream_pointer(81, "")),
        "run one holds the text: {:?}",
        pointers(&read)
    );

    let old = opened_at(
        found(UPSTREAM, 40, "2026-10-27T00:05:00Z", true),
        "2026-08-20T09:00:00Z",
    );
    searched(&fake, false, OVERLAPPED, vec![item])?;
    searched(&fake, true, OVERLAPPED, vec![old])?;
    pull_follow_ups(
        &fake,
        40,
        Vec::new(),
        vec![reviewed(4001, MAINTAINER, "User", "2026-08-21T09:00:00Z")],
    );
    let later = run(&fake, &next_request(&first, &read)?, &config)?;
    assert!(later.error.is_none(), "{:?}", later.error);
    assert!(
        pointers(&later).contains(&upstream_pointer(81, "")),
        "{:?}",
        pointers(&later)
    );
    assert!(
        later.history.is_superset(&BTreeSet::from([
            upstream_pointer(40, ""),
            upstream_pointer(40, "/review/4001"),
        ])),
        "control: {:?}",
        later.history
    );
    assert!(
        !later.history.contains(&upstream_pointer(81, "")),
        "{:?}",
        later.history
    );
    Ok(())
}
