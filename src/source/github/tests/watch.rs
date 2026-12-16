//! The watch list: seeding it, reading it, resuming from it, and a list that cannot be read.

use super::fixtures::*;
use super::requests::*;

use super::super::{github_item, record_item, seed_watch};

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
fn a_settled_stream_writes_its_watched_requests_under_the_configured_scheme() -> Result<()> {
    let fake = fake();
    feed(&fake, vec![rest_pull(61)]);
    fake.page(&head_url(&api_base(), &tasks()), page(Vec::new()));
    fake.changed(&tasks(), UPDATED);
    let mut first_request = request(BTreeMap::from([(stream_id(&tasks()), CURSOR.to_owned())]))?;
    first_request.source.scheme = "gh-alt".to_owned();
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
    let first = run(&fake, &first_request, &ruled(60))?;
    assert!(first.error.is_none(), "{:?}", first.error);
    assert_eq!(watched_numbers(&first_request)?, vec![61]);
    fake.get_log.borrow_mut().clear();
    fake.graphql_log.borrow_mut().clear();
    let next = next_request(&first_request, &first)?;
    let second = run(&fake, &next, &ruled(60))?;

    assert!(second.error.is_none(), "{:?}", second.error);
    assert!(fake
        .graphql_log
        .borrow()
        .iter()
        .any(|query| !is_fact_query(query)));
    assert!(
        !fake
            .get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/issues?")),
        "{:?}",
        fake.get_log.borrow()
    );
    let requests = labelled(&second, "review-request");
    assert_eq!(requests.len(), 1);
    assert!(requests.first().is_some_and(|record| record
        .pointer
        .starts_with("gh-alt:example-org/tasks#61/review-request/")));
    Ok(())
}

/// A stream the pre-pass found unchanged reads only its watched items; one whose fact budget
/// leaves some of them for a later run stopped short of the window end all the same.
#[test]
fn an_unchanged_stream_whose_fact_budget_ran_out_ends_stopped() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    fake.page(&head_url(&api_base(), &tasks()), page(Vec::new()));
    fake.changed(&tasks(), UPDATED);
    let first_request = first_request()?;
    let first = run(&fake, &first_request, &ruled(60))?;
    assert!(!stopped_of(&first, &stream_id(&tasks()))?);
    seed_watch(
        &first_request.state_dir,
        &BTreeMap::from([(stream_id(&tasks()), (1..=12).collect())]),
    )?;
    fake.get_log.borrow_mut().clear();
    let second = run(&fake, &next_request(&first_request, &first)?, &ruled(1))?;

    assert!(
        !fake
            .get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/issues?")),
        "the stream was read as changed: {:?}",
        fake.get_log.borrow()
    );
    assert_eq!(watched_numbers(&first_request)?, vec![11, 12]);
    assert!(stopped_of(&second, &stream_id(&tasks()))?);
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
fn a_record_under_a_configured_scheme_names_its_github_item() -> Result<()> {
    let expected = Some(("github:example-org/tasks".to_owned(), 58));
    for (pointer, stream, item) in [
        (
            "gh-alt:example-org/tasks#58",
            "github:example-org/tasks",
            expected.clone(),
        ),
        (
            "gh-alt:example-org/tasks#58/comment/1",
            "github:example-org/tasks",
            expected.clone(),
        ),
        (
            "github:example-org/tasks#58/assigned/1792951800",
            "github:example-org/tasks",
            expected.clone(),
        ),
        ("github:example-org/tasks#58", "", expected),
        (
            "gh-alt:example-org/tasks@d56570d",
            "github:example-org/tasks",
            None,
        ),
        (
            "gh-alt:example-org/other#58",
            "github:example-org/tasks",
            None,
        ),
        (
            "gh-alt:example-org/tasks#58x",
            "github:example-org/tasks",
            None,
        ),
        ("slack:C0EXAMPLE01/1", "C0EXAMPLE01", None),
    ] {
        let record = serde_json::from_value(json!({
            "pointer": pointer, "stream": stream,
            "ts": "2026-10-25T12:00:00Z", "text": "an item",
        }))?;
        assert_eq!(record_item(&record), item, "{pointer} in {stream}");
    }
    Ok(())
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
    assert!(
        stopped_of(&unread, &stream_id(&tasks()))?,
        "a stream that holds its cursor while facts cannot be read did not read to its end"
    );

    std::fs::remove_file(&path)?;
    let readable = run(&fake, &next_request(&first, &unread)?, &ruled(60))?;
    let requests = labelled(&readable, "review-request");
    assert!(!stopped_of(&readable, &stream_id(&tasks()))?);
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
