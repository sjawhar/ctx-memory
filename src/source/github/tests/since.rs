//! The source only trusts a filtered comment listing when it fits in one answer.
use super::fixtures::*;

fn setup(stored: &str) -> Result<(FakeGithub, Repo, FetchRequest)> {
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let base = api_base();
    fake.page(&head_url(&base, &subject), page(Vec::new()));
    fake.page(
        &issues_url(&base, &subject, stored),
        page(vec![issue(1, "2026-10-26T15:00:00Z")]),
    );
    let config = request(
        "github",
        BTreeMap::from([(stream_id(&subject), stored.to_owned())]),
    )?;
    Ok((fake, subject, config))
}
fn filtered(base: &str) -> String {
    format!("{base}&since=2026-10-25T11%3A59%3A59Z")
}

#[test]
fn a_comment_listing_of_one_page_is_read_once_with_since() -> Result<()> {
    let (fake, subject, request) = setup("2026-10-25T12:00:00Z")?;
    let url = issue_comments_url(&api_base(), &subject, 1);
    let comments = vec![comment(9, "2026-10-25T12:01:00Z")];
    fake.page(&url, page(comments.clone()));
    fake.page(&filtered(&url), page(comments));
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;
    assert!(pointers(&outcome).contains("github:example-org/tasks#1/comment/9"));
    let log = fake.get_log.borrow();
    let reads: Vec<_> = log
        .iter()
        .filter(|s| s.contains("/issues/1/comments"))
        .cloned()
        .collect();
    assert_eq!(reads, vec![filtered(&url)]);
    Ok(())
}

#[test]
fn a_comment_listing_since_that_names_a_next_page_is_read_whole_last_page_first() -> Result<()> {
    let (fake, subject, request) = setup("2026-10-25T12:00:00Z")?;
    let url = issue_comments_url(&api_base(), &subject, 1);
    let second = format!("{url}&page=2");
    let third = format!("{url}&page=3");
    let mut filtered_first = page(vec![comment(9, "2026-10-25T12:01:00Z")]);
    filtered_first.next = Some("filtered-page-2".into());
    fake.page(&filtered(&url), filtered_first);
    let mut whole_first = page(vec![comment(1, "2026-10-25T12:01:00Z")]);
    whole_first.next = Some(second.clone());
    whole_first.last = Some(third.clone());
    fake.page(&url, whole_first);
    fake.page(&second, page(vec![comment(2, "2026-10-25T12:02:00Z")]));
    fake.page(&third, page(vec![comment(3, "2026-10-25T12:03:00Z")]));
    let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;
    let log = fake.get_log.borrow();
    let reads: Vec<_> = log
        .iter()
        .filter(|s| s.contains("/issues/1/comments"))
        .cloned()
        .collect();
    assert_eq!(reads, vec![filtered(&url), url.clone(), third, second, url]);
    for id in 1..=3 {
        assert!(pointers(&outcome).contains(&format!("github:example-org/tasks#1/comment/{id}")));
    }
    assert!(!pointers(&outcome).contains("github:example-org/tasks#1/comment/9"));
    Ok(())
}

#[test]
fn since_is_one_second_before_the_stored_time() -> Result<()> {
    let (fake, subject, request) = setup("2026-10-25T12:00:00Z")?;
    let url = issue_comments_url(&api_base(), &subject, 1);
    fake.page(&url, page(vec![]));
    fake.page(&filtered(&url), page(vec![]));
    run(&fake, &request, &config(vec![1], 600, 2000))?;
    assert!(fake.get_log.borrow().contains(&filtered(&url)));
    Ok(())
}

#[test]
fn a_comment_changed_in_the_stored_second_is_kept() -> Result<()> {
    let (fake, subject, request) = setup("2026-10-25T12:00:00Z")?;
    let url = issue_comments_url(&api_base(), &subject, 1);
    let comments = vec![
        comment(1, "2026-10-25T11:59:59Z"),
        comment(2, "2026-10-25T12:00:00Z"),
    ];
    fake.page(&url, page(comments.clone()));
    fake.page(&filtered(&url), page(comments));
    let result = run(&fake, &request, &config(vec![1], 600, 2000))?;
    let pointers = pointers(&result);
    assert!(pointers.contains("github:example-org/tasks#1/comment/2"));
    assert!(!pointers.contains("github:example-org/tasks#1/comment/1"));
    assert!(fake.get_log.borrow().contains(&filtered(&url)));
    Ok(())
}
