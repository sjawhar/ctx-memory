//! The pre-pass asks for only the changes the configured source can store.
use super::fixtures::*;

fn after_first(ruled: bool, item_changed: bool) -> Result<(FakeGithub, Repo, SourceOutcome)> {
    let subject = repo("example-org", "tasks");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let base = api_base();
    quiet(&fake, &subject);
    fake.changed(&subject, "2026-10-20T00:00:00Z");
    let mut configured = config(vec![1], 600, 2000);
    if ruled {
        configured.person_login = Some("example-person".into());
    }
    let first_request = request(
        "github",
        BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]),
    )?;
    let first = run(&fake, &first_request, &configured)?;
    let next = next_request(&first_request, &first)?;
    let (push, item) = if item_changed {
        ("2026-10-20T00:00:00Z", "2026-10-27T00:12:00Z")
    } else {
        ("2026-10-27T00:08:00Z", "2026-10-20T00:00:00Z")
    };
    fake.activity.borrow_mut().insert(
        "example-org/tasks".into(),
        json!({
            "pushedAt":push,
            "defaultBranchRef":{"target":{"oid":NO_HEAD,"committedDate":push}},
            "issues":{"nodes":[{"updatedAt":item}]}, "pullRequests":{"nodes":[]}
        }),
    );
    if item_changed {
        fake.page(
            &issues_url(&base, &subject, WINDOW_END),
            page(vec![issue(1, item)]),
        );
        fake.page(
            &issue_comments_url(&base, &subject, 1),
            page(vec![comment(9001, item)]),
        );
    }
    fake.get_log.borrow_mut().clear();
    let outcome = run(&fake, &next, &configured)?;
    Ok((fake, subject, outcome))
}

#[test]
fn the_ruled_pre_pass_asks_only_issues_and_pull_requests() -> Result<()> {
    for ruled in [true, false] {
        let (fake, _, _) = after_first(ruled, false)?;
        let queries = fake.graphql_log.borrow();
        let query = queries
            .iter()
            .filter_map(|value| value.get("query").and_then(Value::as_str))
            .find(|query| query.contains("r0:"))
            .context("missing pre-pass query")?;
        assert!(
            query.contains("issues(") && query.contains("pullRequests("),
            "{query}"
        );
        assert_eq!(query.contains("pushedAt"), !ruled, "{query}");
        assert_eq!(query.contains("defaultBranchRef"), !ruled, "{query}");
    }
    Ok(())
}
#[test]
fn a_push_only_repository_is_quiet_under_the_rule() -> Result<()> {
    let (fake, subject, outcome) = after_first(true, false)?;
    assert!(!fake
        .get_log
        .borrow()
        .contains(&issues_url(&api_base(), &subject, WINDOW_END)));
    assert_eq!(
        cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
        Some(LATER_END)
    );
    Ok(())
}
#[test]
fn without_the_rule_a_push_only_repository_is_read_as_before() -> Result<()> {
    let (fake, subject, _) = after_first(false, false)?;
    assert!(fake
        .get_log
        .borrow()
        .contains(&issues_url(&api_base(), &subject, WINDOW_END)));
    Ok(())
}
#[test]
fn an_issue_change_with_no_push_is_read_under_the_rule() -> Result<()> {
    let (fake, subject, outcome) = after_first(true, true)?;
    assert!(fake
        .get_log
        .borrow()
        .contains(&issues_url(&api_base(), &subject, WINDOW_END)));
    assert!(
        pointers(&outcome).contains("github:example-org/tasks#1/comment/9001"),
        "{:?}",
        pointers(&outcome)
    );
    Ok(())
}
