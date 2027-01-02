//! The pre-pass, which asks only about public repositories, asks for only the changes the
//! configured source can store.
use super::fixtures::*;

fn after_first(ruled: bool, item_changed: bool) -> Result<(FakeGithub, Repo, SourceOutcome)> {
    let subject = repo("example-org", "tasks");
    let fake = public_github(&[&subject]);
    let base = api_base();
    quiet(&fake, &subject);
    fake.changed(&subject, "2026-10-20T00:00:00Z");
    let mut configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    if ruled {
        configured.person_login = Some("example-person".into());
    }
    let first_request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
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
        assert_eq!(query.contains("committedDate"), !ruled, "{query}");
        assert_eq!(query.contains("target"), !ruled, "{query}");
        if ruled {
            // A query before the hello asks the default branch's name alone, for what
            // `GET /repos` says of the repository, and nothing else of the branch.
            assert_eq!(
                query.matches("defaultBranchRef").count(),
                query.matches("defaultBranchRef { name }").count(),
                "{query}"
            );
        }
    }
    Ok(())
}
/// Under the rule, a settled name whose early answer holds its default branch's name is read
/// from that answer with no `GET /repos`; one whose early answer lacks it gets its
/// `GET /repos`, as before the change.
#[test]
fn a_ruled_name_gets_get_only_when_its_early_answer_lacks_the_branch_name() -> Result<()> {
    for named_branch in [true, false] {
        let subject = repo("example-org", "tasks");
        let fake = public_github(&[&subject]);
        quiet(&fake, &subject);
        fake.changed(&subject, "2026-10-20T00:00:00Z");
        let mut configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
        configured.person_login = Some("example-person".into());
        let first_request = request(BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]))?;
        let first = run(&fake, &first_request, &configured)?;
        let next = next_request(&first_request, &first)?;
        identify_all(&fake, &[&subject]);
        if !named_branch {
            if let Some(fields) = fake
                .identities
                .borrow_mut()
                .get_mut("example-org/tasks")
                .and_then(Value::as_object_mut)
            {
                fields.remove("defaultBranchRef");
            }
        }
        fake.public_reads.borrow_mut().clear();
        fake.graphql_log.borrow_mut().clear();
        let outcome = run(&fake, &next, &configured)?;
        assert!(
            outcome.error.is_none(),
            "{named_branch}: {:?}",
            outcome.error
        );
        let expected: Vec<String> = if named_branch {
            Vec::new()
        } else {
            vec!["example-org/tasks".to_owned()]
        };
        assert_eq!(read_by_get(&fake), expected, "{named_branch}");
        assert_eq!(fake.prepass_queries(), 1, "{named_branch}");
        let queries = fake.graphql_log.borrow();
        let query = queries
            .iter()
            .filter_map(|value| value.get("query").and_then(Value::as_str))
            .find(|query| query.contains("r0:"))
            .context("missing early query")?;
        assert!(query.contains("defaultBranchRef { name }"), "{query}");
        assert_eq!(
            query.matches("defaultBranchRef").count(),
            query.matches("defaultBranchRef { name }").count(),
            "{query}"
        );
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

/// Where GitHub's pre-pass says each quiet repository last changed: before every stored time
/// the tests use.
const QUIET_SINCE: &str = "2026-09-01T00:00:00Z";

/// The public repositories `example-org/repo-0` to `repo-<count - 1>`.
fn numbered(count: usize) -> Vec<Repo> {
    (0..count)
        .map(|index| repo("example-org", &format!("repo-{index}")))
        .collect()
}

/// Forgets what the fake logged, so a test reads only the run after.
fn clear(fake: &FakeGithub) {
    fake.public_reads.borrow_mut().clear();
    fake.graphql_log.borrow_mut().clear();
    fake.graphql_by.borrow_mut().clear();
    fake.get_log.borrow_mut().clear();
    fake.reads.borrow_mut().clear();
}

/// Runs a fetch of `configured` whose cursors name each of `subjects` at the tests' cursor. Each
/// is quiet, so the run reads its stream to the end and settles it. Returns the request of the
/// next run, with the fake's logs cleared.
fn settle(fake: &FakeGithub, configured: &GithubConfig, subjects: &[&Repo]) -> Result<TestRequest> {
    for subject in subjects {
        quiet(fake, subject);
        fake.changed(subject, QUIET_SINCE);
    }
    let first_request = request(
        subjects
            .iter()
            .map(|subject| (stream_id(subject), CURSOR.to_owned()))
            .collect(),
    )?;
    let first = run(fake, &first_request, configured)?;
    assert!(first.error.is_none(), "{:?}", first.error);
    let next = next_request(&first_request, &first)?;
    clear(fake);
    Ok(next)
}

/// GitHub's GraphQL API answers each of `subjects` as `GET /repos` does, with the id
/// [`public_github`] gives it.
fn identify_all(fake: &FakeGithub, subjects: &[&Repo]) {
    for (subject, id) in subjects.iter().zip(5001_u64..) {
        let name = format!("{}/{}", subject.owner, subject.name);
        fake.identify(&name, &name, id, false);
    }
}

/// Each repository the run read with `GET /repos`, in order.
fn read_by_get(fake: &FakeGithub) -> Vec<String> {
    fake.public_reads
        .borrow()
        .iter()
        .map(|(_, name)| name.clone())
        .collect()
}

/// The text of the first GraphQL query the run sent.
fn first_query(fake: &FakeGithub) -> Result<String> {
    fake.graphql_log
        .borrow()
        .first()
        .and_then(|request| request.get("query"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .context("the run sent no GraphQL query")
}

/// The repository names each GraphQL query asked about, by query.
fn names_asked(fake: &FakeGithub) -> Vec<Vec<String>> {
    fake.graphql_log
        .borrow()
        .iter()
        .map(|request| {
            (0..)
                .map_while(|index| {
                    request
                        .pointer(&format!("/variables/n{index}"))
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                })
                .collect()
        })
        .collect()
}

/// Whether the run listed `subject`'s issues through REST from its stored time.
fn listed_issues(fake: &FakeGithub, subject: &Repo) -> bool {
    fake.get_log
        .borrow()
        .contains(&issues_url(&api_base(), subject, WINDOW_END))
}

fn warned(outcome: &SourceOutcome, words: &str) -> bool {
    outcome
        .warnings
        .iter()
        .any(|warning| warning.message.contains(words))
}

/// (a) A public repository whose stream is settled is asked about in the pre-pass query the
/// run owes for it, and that query also asks what `GET /repos` says of the repository: its id,
/// whether it is private, its name and its default branch. So the run sends no `GET /repos`,
/// and no other query, and reads the quiet repository through no REST listing, as before.
#[test]
fn a_settled_public_repository_is_resolved_by_the_query_the_run_owes() -> Result<()> {
    for ruled in [false, true] {
        let subject = repo("example-org", "tasks");
        let fake = public_github(&[&subject]);
        let mut configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
        if ruled {
            configured.person_login = Some("example-person".into());
        }
        let next = settle(&fake, &configured, &[&subject])?;
        identify_all(&fake, &[&subject]);
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(read_by_get(&fake), Vec::<String>::new(), "ruled {ruled}");
        assert_eq!(fake.asked(), vec![1], "ruled {ruled}");
        let query = first_query(&fake)?;
        for field in [
            "databaseId",
            "isPrivate",
            "nameWithOwner",
            "defaultBranchRef { name",
        ] {
            assert!(query.contains(field), "ruled {ruled}: {query}");
        }
        assert!(!listed_issues(&fake, &subject), "ruled {ruled}");
        assert_eq!(
            cursor_of(&outcome, &stream_id(&subject))?.as_deref(),
            Some(LATER_END)
        );
    }
    Ok(())
}

/// (b) A public repository the run owes no query is read with `GET /repos` as before, and no
/// query asks about it: a cold one, which no cursor names, and one whose cursor no earlier run
/// settled.
#[test]
fn a_public_repository_the_run_owes_no_query_is_read_with_get() -> Result<()> {
    let subject = repo("example-org", "tasks");
    for cursors in [
        BTreeMap::new(),
        BTreeMap::from([(stream_id(&subject), CURSOR.to_owned())]),
    ] {
        let fake = public_github(&[&subject]);
        quiet(&fake, &subject);
        fake.changed(&subject, QUIET_SINCE);
        identify_all(&fake, &[&subject]);
        let configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
        let outcome = run(&fake, &request(cursors.clone())?, &configured)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(read_by_get(&fake), vec!["example-org/tasks"], "{cursors:?}");
        assert_eq!(fake.prepass_queries(), 0, "{cursors:?}");
    }
    Ok(())
}

/// Of a settled public repository and a cold one, the query asks only about the settled one,
/// and only the cold one is read with `GET /repos`.
#[test]
fn of_a_settled_and_a_cold_repository_only_the_cold_one_is_read_with_get() -> Result<()> {
    let settled = repo("example-org", "settled");
    let cold = repo("example-org", "cold");
    let fake = public_github(&[&settled, &cold]);
    let next = settle(
        &fake,
        &reading_public(config(vec![1], 600, 2000), &[&settled])?,
        &[&settled],
    )?;
    quiet(&fake, &cold);
    fake.changed(&cold, QUIET_SINCE);
    identify_all(&fake, &[&settled, &cold]);
    let both = reading_public(config(vec![1], 600, 2000), &[&settled, &cold])?;
    let outcome = run(&fake, &next, &both)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), vec!["example-org/cold"]);
    assert_eq!(names_asked(&fake), vec![vec!["settled".to_owned()]]);
    assert!(!listed_issues(&fake, &settled));
    Ok(())
}

/// The query before the hello adds only its own sends: after two answers lost in transit it is
/// answered on its third try, before the run reads the cold repository, whose `GET /repos` loses
/// its answer in each of its three tries. Before the change that `GET /repos` came first and
/// spent the run's tries, so the query after the hello had one try; here the query before the
/// hello takes its three, and the settled repository's `GET /repos` is not sent.
#[test]
fn a_query_before_the_hello_answered_on_its_third_try_adds_only_its_own_sends() -> Result<()> {
    use Scripted::Lost;
    let settled = repo("example-org", "settled");
    let cold = repo("example-org", "cold");
    let fake = public_github(&[&settled, &cold]);
    let next = settle(
        &fake,
        &reading_public(config(vec![1], 600, 2000), &[&settled])?,
        &[&settled],
    )?;
    quiet(&fake, &cold);
    fake.changed(&cold, QUIET_SINCE);
    identify_all(&fake, &[&settled, &cold]);
    fake.public_lost
        .borrow_mut()
        .insert("example-org/cold".to_owned(), 3);
    fake.prepass_script.borrow_mut().extend([Lost, Lost]);
    let both = reading_public(config(vec![1], 600, 2000), &[&settled, &cold])?;
    let outcome = run(&fake, &next, &both)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(names_asked(&fake), vec![vec!["settled".to_owned()]; 3]);
    assert_eq!(read_by_get(&fake), vec!["example-org/cold"; 3]);
    Ok(())
}

/// How many pre-pass query sends went before the hello, which ask what `GET /repos` says of each
/// repository, and how many after it.
fn sends_around_the_hello(fake: &FakeGithub) -> (usize, usize) {
    let queries: Vec<String> = fake
        .graphql_log
        .borrow()
        .iter()
        .filter_map(|request| request.get("query").and_then(Value::as_str))
        .filter(|query| query.contains("r0:"))
        .map(str::to_owned)
        .collect();
    let before = queries
        .iter()
        .filter(|query| query.contains("nameWithOwner"))
        .count();
    (before, queries.len() - before)
}

/// The answers the query before the hello loses do not spend the tries the run's later reads
/// have: after three lost answers end it, a `GET /repos` whose first answer is lost is sent
/// again and resolves the repository, as before the change, and the pre-pass asks about it
/// after the hello.
#[test]
fn three_lost_answers_before_the_hello_leave_a_get_its_tries() -> Result<()> {
    use Scripted::Lost;
    let settled = repo("example-org", "settled");
    let fake = public_github(&[&settled]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&settled])?;
    let next = settle(&fake, &configured, &[&settled])?;
    identify_all(&fake, &[&settled]);
    fake.prepass_script.borrow_mut().extend([Lost, Lost, Lost]);
    fake.public_lost
        .borrow_mut()
        .insert("example-org/settled".to_owned(), 1);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        read_by_get(&fake),
        vec!["example-org/settled", "example-org/settled"]
    );
    assert_eq!(sends_around_the_hello(&fake), (3, 1));
    assert!(!warned(&outcome, "settled"), "{:?}", outcome.warnings);
    Ok(())
}

/// The rate limit the query before the hello waits out is the run's one wait, as the one the
/// pre-pass query of the same repositories waits out before the change: among 51 names, the query
/// before the hello waits out a rate limit and is answered, and a second rate limit, on the query
/// of the last name, stops the run. Before the change the query of the first 50 waited out the
/// same limit and the query of the last met the same second one: 3 sends on both, and the
/// script's last three entries are left over.
#[test]
fn a_limit_waited_out_before_the_hello_is_the_runs_one_wait() -> Result<()> {
    use Scripted::{Answered, Limited, Lost};
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.prepass_script
        .borrow_mut()
        .extend([Limited, Answered, Limited, Lost, Lost, Answered]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(fake.asked(), vec![50, 50, 1]);
    assert_eq!(fake.prepass_script.borrow().len(), 3);
    Ok(())
}

/// When GitHub's answers are fixed by the order of the sends, the pre-pass queries send at most
/// 3k + 2 more than before the change, k the pre-pass queries after the hello; here k is 1, and
/// the most, 5 more. Three lost answers end the query before the hello (3 sends) without
/// spending the run's tries, so the query after the hello reads the token secret again after a
/// refused token between two lost answers and the third, waits out a rate limit and is answered
/// (5 sends). Before the change the query took the three lost answers and ended: 3 sends. The
/// script's last entry is left over.
#[test]
fn answers_fixed_by_send_order_cost_at_most_five_sends_more_with_one_query_after_the_hello(
) -> Result<()> {
    use Scripted::{Answered, Limited, Lost, Refused};
    let settled = repo("example-org", "settled");
    let fake = public_github(&[&settled]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&settled])?;
    let next = settle(&fake, &configured, &[&settled])?;
    identify_all(&fake, &[&settled]);
    fake.prepass_script.borrow_mut().extend([
        Lost, Lost, Lost, Lost, Lost, Refused, Limited, Answered, Lost,
    ]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(sends_around_the_hello(&fake), (3, 5));
    assert_eq!(fake.prepass_script.borrow().len(), 1);
    Ok(())
}

/// With two pre-pass queries after the hello (k = 2) the most under send order is 8 more. Among
/// 51 names, three lost answers end the query before the hello (3 sends); the query of the first
/// 50 is answered after two lost answers and a refused token (4 sends), and the query of the last
/// after two lost answers, a refused token and a rate limit the run waits out (5 sends). Before
/// the change the query of the first 50 took the three lost answers, which spent the run's tries,
/// and the query of the last met the fourth lost answer with its one try: 4 sends. The script's
/// last entry is left over.
#[test]
fn answers_fixed_by_send_order_cost_at_most_eight_sends_more_with_two_queries_after_the_hello(
) -> Result<()> {
    use Scripted::{Answered, Limited, Lost, Refused};
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.prepass_script.borrow_mut().extend([
        Lost, Lost, Lost, Lost, Lost, Refused, Answered, Lost, Lost, Refused, Limited, Answered,
        Lost,
    ]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    let mut sizes = vec![50; 7];
    sizes.extend([1; 5]);
    assert_eq!(fake.asked(), sizes);
    assert_eq!(sends_around_the_hello(&fake), (3, 9));
    assert_eq!(*fake.graphql_by.borrow(), vec![1; 12]);
    assert_eq!(fake.prepass_script.borrow().len(), 1);
    Ok(())
}

/// A pre-pass query GitHub refuses with its GraphQL rate limit spent (remaining 0) ends the
/// pre-pass's queries with that installation's token, as the run before the change stopped: the
/// query before the hello waits out a rate limit and ends on a refused token, the query of the
/// first 50 of 51 names is refused with the limit spent, and the query of the last is not sent.
/// Before the change the same three answers took the run's one query: it waited out the limit,
/// read the token secret again, and the spent limit stopped the run. 3 sends on both; the
/// script's last three entries are left over.
#[test]
fn a_spent_graphql_limit_ends_the_pre_pass_queries_of_its_token() -> Result<()> {
    use Scripted::{Limited, Lost, Refused, Spent};
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.prepass_script
        .borrow_mut()
        .extend([Limited, Refused, Spent, Lost, Lost, Refused]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(fake.asked(), vec![50, 50, 50]);
    assert_eq!(fake.prepass_script.borrow().len(), 3);
    Ok(())
}

/// GitHub answers a query past the installation's GraphQL rate limit with a `200` whose error is
/// `RATE_LIMITED`, and that answer ends the pre-pass's queries with the installation's token as
/// a refusal with the limit spent does: the query before the hello waits out a rate limit and
/// ends on a refused token, the query of the first 50 of 51 names gets that answer, and the query
/// of the last is not sent. Before the change the query of the first 50 waited out the limit,
/// read the token secret again and got that answer, and the query of the last was sent into the
/// next answers: 7 sends against 3. The script's last three entries are left over.
#[test]
fn a_rate_limited_answer_ends_the_pre_pass_queries_of_its_token() -> Result<()> {
    use Scripted::{Limited, Lost, RateLimited, Refused};
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.prepass_script
        .borrow_mut()
        .extend([Limited, Refused, RateLimited, Lost, Lost, Refused]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(fake.asked(), vec![50, 50, 50]);
    assert_eq!(fake.prepass_script.borrow().len(), 3);
    Ok(())
}

/// Under send order a repository the query before the change found quiet can be read through its
/// REST listings, as a repository whose query goes unanswered is read. Among 51 settled names,
/// the first 50 changed and the last quiet, three lost answers end the query before the hello;
/// the query after the hello of the first 50 is answered, and the query of the last loses each
/// of its three answers, so the last is listed too. Before the change the query of the first 50
/// took the three lost answers, and the query of the last was answered and found it quiet: only
/// the first 50 were listed. The script's last entry is left over.
#[test]
fn under_send_order_a_repository_found_quiet_before_can_be_read_through_rest() -> Result<()> {
    use Scripted::{Answered, Lost};
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    let (last, changed) = subjects.split_last().context("51 names")?;
    for subject in changed {
        fake.changed(subject, "2026-10-27T00:05:00Z");
    }
    fake.prepass_script
        .borrow_mut()
        .extend([Lost, Lost, Lost, Answered, Lost, Lost, Lost, Lost]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(
        listed_issues(&fake, last),
        "the quiet repository was not listed"
    );
    assert!(changed.iter().all(|subject| listed_issues(&fake, subject)));
    assert_eq!(fake.asked(), vec![50, 50, 50, 50, 1, 1, 1]);
    assert_eq!(fake.prepass_script.borrow().len(), 1);
    Ok(())
}

/// A query GitHub answers with an error that names no repository says nothing of any: each is
/// read with `GET /repos` and through its REST listings, with the warning as before, and the
/// run asks nothing again.
#[test]
fn a_failed_query_leaves_each_repository_to_get_and_is_not_sent_again() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = public_github(&[&subject]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    let next = settle(&fake, &configured, &[&subject])?;
    identify_all(&fake, &[&subject]);
    *fake.graphql_errors.borrow_mut() = Some(json!([{"message": "Something went wrong"}]));
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), vec!["example-org/tasks"]);
    assert_eq!(fake.prepass_queries(), 1);
    assert!(listed_issues(&fake, &subject));
    assert!(
        warned(&outcome, "did not say when 1 repositories last changed"),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// A failed query with a name whose `GET /repos` GitHub does not answer either, while GitHub's
/// answer names no fault of it: the query counts as the pre-pass's failed query, which would
/// have asked the one repository the run reads, and the run warns of that one and asks nothing
/// again.
#[test]
fn a_failed_query_whose_other_name_get_fails_too_is_not_sent_again() -> Result<()> {
    let answered = repo("example-org", "answered");
    let flaky = repo("example-org", "flaky");
    let mut fake = public_github(&[&answered, &flaky]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&answered, &flaky])?;
    let next = settle(&fake, &configured, &[&answered, &flaky])?;
    identify_all(&fake, &[&answered, &flaky]);
    fake.public
        .insert("example-org/flaky".to_owned(), (502, json!({})));
    *fake.graphql_errors.borrow_mut() = Some(json!([{"message": "Something went wrong"}]));
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert!(read_by_get(&fake).contains(&"example-org/answered".to_owned()));
    assert!(read_by_get(&fake).contains(&"example-org/flaky".to_owned()));
    assert_eq!(fake.prepass_queries(), 1);
    assert!(listed_issues(&fake, &answered));
    assert!(
        warned(&outcome, "did not say when 1 repositories last changed"),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// A name GitHub cannot resolve fails its query whole, as an error in the pre-pass does: each
/// name it asked is read with `GET /repos`, and the pre-pass after the hello asks only the
/// repository `GET /repos` found, as before; quiet, that one is read through no REST listing.
#[test]
fn a_name_github_cannot_resolve_leaves_its_query_to_get_and_the_pre_pass() -> Result<()> {
    let answered = repo("example-org", "answered");
    let gone = repo("example-org", "gone");
    let mut fake = public_github(&[&answered, &gone]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&answered, &gone])?;
    let next = settle(&fake, &configured, &[&answered, &gone])?;
    identify_all(&fake, &[&answered]);
    fake.public.remove("example-org/gone");
    fake.activity.borrow_mut().remove("example-org/gone");
    fake.unresolved
        .borrow_mut()
        .insert("example-org/gone".to_owned());
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        read_by_get(&fake),
        vec!["example-org/answered", "example-org/gone"]
    );
    assert_eq!(
        names_asked(&fake),
        vec![vec!["answered", "gone"], vec!["answered"]]
    );
    assert!(!listed_issues(&fake, &answered));
    assert!(
        !warned(&outcome, "did not say when"),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// A name the query before the hello fails on, one GitHub cannot resolve or one GitHub's answer
/// leaves out, whose `GET /repos` GitHub does not answer either, among 50 and among 51: the
/// failed query names that name, so the pre-pass's one query would not have asked it, and the
/// run asks the others it reads after the hello in one query, one query more than the
/// pre-pass's one, and reads none of them through its REST listings.
#[test]
fn a_name_a_failed_query_names_whose_get_fails_too_costs_no_rest_listing() -> Result<()> {
    for count in [50, 51] {
        for left_out in [true, false] {
            let subjects = numbered(count);
            let refs: Vec<&Repo> = subjects.iter().collect();
            let mut fake = public_github(&refs);
            let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
            let next = settle(&fake, &configured, &refs)?;
            identify_all(&fake, &refs);
            fake.public
                .insert("example-org/repo-0".to_owned(), (502, json!({})));
            if left_out {
                fake.activity.borrow_mut().remove("example-org/repo-0");
                fake.identities.borrow_mut().remove("example-org/repo-0");
            } else {
                fake.unresolved
                    .borrow_mut()
                    .insert("example-org/repo-0".to_owned());
            }
            let outcome = run(&fake, &next, &configured)?;
            let case = format!("{count} names, left out {left_out}");
            assert!(outcome.error.is_none(), "{case}: {:?}", outcome.error);
            let read: BTreeSet<String> = read_by_get(&fake).into_iter().collect();
            assert_eq!(read.len(), count, "{case}");
            assert_eq!(fake.asked(), vec![50, count - 1], "{case}");
            assert!(
                subjects
                    .iter()
                    .skip(1)
                    .all(|subject| !listed_issues(&fake, subject)),
                "{case}"
            );
        }
    }
    Ok(())
}

/// 50 settled public repositories take one query and no `GET /repos`; 51 take two queries, of
/// 50 before the hello and of 1 after it, as before the change, and one `GET /repos`, for the
/// 51st: only one query goes before the hello.
#[test]
fn fifty_names_take_one_query_and_fifty_one_take_two() -> Result<()> {
    for (count, batches, got) in [
        (50, vec![50], Vec::<String>::new()),
        (51, vec![50, 1], vec!["example-org/repo-50".to_owned()]),
    ] {
        let subjects = numbered(count);
        let refs: Vec<&Repo> = subjects.iter().collect();
        let fake = public_github(&refs);
        let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
        let next = settle(&fake, &configured, &refs)?;
        identify_all(&fake, &refs);
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        assert_eq!(read_by_get(&fake), got, "{count}");
        assert_eq!(fake.asked(), batches, "{count}");
        assert!(
            subjects
                .iter()
                .all(|subject| !listed_issues(&fake, subject)),
            "{count}"
        );
    }
    Ok(())
}

/// One name GitHub cannot resolve among 51 the run owes a query: the one query before the hello
/// fails, the run reads each name with `GET /repos`, and asks the 50 it reads in one query
/// after the hello, one query more than the pre-pass's one.
#[test]
fn a_deleted_name_among_fifty_one_costs_at_most_one_query_more() -> Result<()> {
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let mut fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.public.remove("example-org/repo-0");
    fake.activity.borrow_mut().remove("example-org/repo-0");
    fake.unresolved
        .borrow_mut()
        .insert("example-org/repo-0".to_owned());
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake).len(), 51);
    assert_eq!(fake.asked(), vec![50, 50]);
    Ok(())
}

/// Makes GitHub answer the pre-pass query sends of the next run, for `case`, with answers lost in
/// transit ("lost" once, "lost three times"), a refused token ("refused token"), or rate limits a
/// run waits out ("limit once", "limit twice", "limit then" before the rest); "answered" changes
/// nothing.
fn unanswered(fake: &FakeGithub, case: &str) {
    use Scripted::{Limited, Lost, Refused};
    let script: &[Scripted] = match case {
        "lost" => &[Lost],
        "lost three times" => &[Lost, Lost, Lost],
        "refused token" => &[Refused],
        "limit once" => &[Limited],
        "limit twice" => &[Limited, Limited],
        "limit then refused token" => &[Limited, Refused],
        "limit then lost three times" => &[Limited, Lost, Lost, Lost],
        _ => &[],
    };
    fake.prepass_script
        .borrow_mut()
        .extend(script.iter().copied());
}

/// GitHub's refusal of a read for longer than a run waits, which stops the run.
fn long_refusal() -> crate::api::github::Throttled {
    crate::api::github::Throttled {
        status: 403,
        retry_after: Some(std::time::Duration::from_secs(61)),
        remaining: Some(4000),
        resource: None,
    }
}

/// One query alone goes before the hello, and it takes at most four sends: after a name with no
/// cursor come 100 settled ones, and GitHub refuses the first name's `GET /repos` for longer than
/// a run waits, which stops the run before the pre-pass asks anything. The query gets the tries a
/// read gets: after an answer lost in transit it is sent again, in three tries at most, and after
/// a rate limit the run waits out it is sent again; a refused token ends it, and a second rate
/// limit stops the run. After its last try, or a refused token, each name is read with
/// `GET /repos`, the first name's first. Each send asks at most 50 names, and no `GET /repos` but
/// the first name's is sent. Before the change the run sent no query.
#[test]
fn a_stop_after_the_query_before_the_hello_follows_at_most_four_sends() -> Result<()> {
    for (case, sends) in [
        ("limit then lost three times", 4),
        ("limit then refused token", 2),
        ("limit once", 2),
        ("limit twice", 2),
        ("answered", 1),
        ("lost", 2),
        ("lost three times", 3),
        ("refused token", 1),
    ] {
        let subjects = numbered(100);
        let refs: Vec<&Repo> = subjects.iter().collect();
        let cold = repo("example-org", "cold");
        let mut all = refs.clone();
        all.push(&cold);
        let fake = public_github(&all);
        let next = settle(
            &fake,
            &reading_public(config(vec![1], 600, 2000), &refs)?,
            &refs,
        )?;
        identify_all(&fake, &refs);
        let mut order = vec![&cold];
        order.extend(refs.iter().copied());
        let configured = reading_public(config(vec![1], 600, 2000), &order)?;
        fake.public_throttles
            .borrow_mut()
            .insert("example-org/cold".to_owned(), long_refusal());
        unanswered(&fake, case);
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{case}: {:?}", outcome.error);
        let asked = fake.asked();
        assert!(
            asked.len() == sends && asked.iter().all(|names| *names <= 50),
            "{case}: {asked:?}"
        );
        let read = read_by_get(&fake);
        assert!(
            read.iter().all(|name| name == "example-org/cold"),
            "{case}: {read:?}"
        );
    }
    Ok(())
}

/// The query before the hello gets the tries a read gets: after an answer lost in transit it is
/// sent again, and its answer saves both names' `GET /repos`. When each of its three tries loses
/// its answer, or GitHub refuses its token, it is not sent again: the run reads each name with
/// `GET /repos` and asks about them after the hello, as before the change, and reads none
/// through its REST listings.
#[test]
fn a_query_before_the_hello_gets_the_tries_of_a_read_then_leaves_the_run_to_the_pre_pass(
) -> Result<()> {
    for (case, queries, gets) in [
        ("lost", vec![2, 2], 0),
        ("lost three times", vec![2, 2, 2, 2], 2),
        ("refused token", vec![2, 2], 2),
    ] {
        let subjects = numbered(2);
        let refs: Vec<&Repo> = subjects.iter().collect();
        let fake = public_github(&refs);
        let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
        let next = settle(&fake, &configured, &refs)?;
        identify_all(&fake, &refs);
        unanswered(&fake, case);
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{case}: {:?}", outcome.error);
        assert_eq!(fake.asked(), queries, "{case}");
        assert_eq!(read_by_get(&fake).len(), gets, "{case}");
        assert!(
            subjects
                .iter()
                .all(|subject| !listed_issues(&fake, subject)),
            "{case}"
        );
        assert!(
            !warned(&outcome, "did not say when"),
            "{case}: {:?}",
            outcome.warnings
        );
    }
    Ok(())
}

/// After the query before the hello falls back, the query after the hello takes what it takes
/// before the change, and the query before the hello adds only its own sends, with the first
/// installation's token: two answers lost in transit and a refused token end the query before
/// the hello (3 sends), and the query after the hello then takes the most one query takes before
/// the change: a rate limit the run waits out, a refused token after which the token secret is
/// read again, and three tries (5 sends). The script's ninth entry is left over: no ninth send.
#[test]
fn a_query_before_the_hello_that_falls_back_adds_only_its_own_sends() -> Result<()> {
    use Scripted::{Limited, Lost, Refused};
    let subjects = numbered(2);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.prepass_script.borrow_mut().extend([
        Lost, Lost, Refused, Limited, Refused, Lost, Lost, Lost, Lost,
    ]);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        fake.prepass_queries(),
        8,
        "sends: {:?}",
        *fake.graphql_by.borrow()
    );
    assert_eq!(fake.prepass_script.borrow().len(), 1);
    Ok(())
}

/// A refusal on a `GET /repos` the run no longer sends is not met: GitHub would refuse the first
/// of 100 settled names' `GET /repos`, which stopped the run before the change, but the query
/// before the hello answers that name. The run costs what it cost before the change without the
/// refusal: queries of 50 and 50, and 50 `GET /repos` where it sent 100.
#[test]
fn a_refusal_on_a_get_the_run_no_longer_sends_is_not_met() -> Result<()> {
    let subjects = numbered(100);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.public_throttles
        .borrow_mut()
        .insert("example-org/repo-0".to_owned(), long_refusal());
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(fake.asked(), vec![50, 50]);
    let read = read_by_get(&fake);
    assert_eq!(read.len(), 50, "{read:?}");
    assert!(!read.contains(&"example-org/repo-0".to_owned()), "{read:?}");
    Ok(())
}

/// A query before the hello that GitHub leaves one name out of, whose `GET /repos` GitHub
/// answers, while another name of it gets no answer to its `GET /repos`, among 51: the failed
/// query counts as the pre-pass's failed query, and the 51st name takes a query of its own
/// after the hello, one query more than the pre-pass's one.
#[test]
fn a_left_out_name_and_another_names_unanswered_get_cost_one_query_more() -> Result<()> {
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let mut fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    fake.activity.borrow_mut().remove("example-org/repo-0");
    fake.identities.borrow_mut().remove("example-org/repo-0");
    fake.public
        .insert("example-org/repo-1".to_owned(), (502, json!({})));
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake).len(), 51);
    assert_eq!(fake.asked(), vec![50, 1]);
    Ok(())
}

/// A query holds the names of one installation only: beside a second installation and its own
/// repository, the 51 public repositories, which the first installation's token reads, take
/// two queries with that token, of the first 50 before the hello and of the 51st after it, which
/// is read with `GET /repos`, and neither names the installed repository.
#[test]
fn a_query_asks_one_installations_names() -> Result<()> {
    let subjects = numbered(51);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let installed = Repo {
        id: 9001,
        ..repo("example-org", "installed")
    };
    let mut fake = public_github(&refs);
    fake.repos.insert(2, vec![installed.clone()]);
    let configured = reading_public(config(vec![1, 2], 600, 2000), &refs)?;
    let mut all = refs.clone();
    all.push(&installed);
    let next = settle(&fake, &configured, &all)?;
    identify_all(&fake, &refs);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), vec!["example-org/repo-50"]);
    assert_eq!(fake.asked(), vec![50, 1]);
    assert_eq!(*fake.graphql_by.borrow(), vec![1, 1]);
    assert!(names_asked(&fake)
        .iter()
        .flatten()
        .all(|name| name != "installed"));
    Ok(())
}

/// A partial answer is no answer: a repository whose alias lacks any of the repository's fields
/// is read with `GET /repos` as before; the other is not.
#[test]
fn a_repository_the_query_answers_in_part_is_read_with_get() -> Result<()> {
    for missing in [
        "databaseId",
        "isPrivate",
        "nameWithOwner",
        "defaultBranchRef",
    ] {
        let whole = repo("example-org", "whole");
        let part = repo("example-org", "part");
        let fake = public_github(&[&whole, &part]);
        let configured = reading_public(config(vec![1], 600, 2000), &[&whole, &part])?;
        let next = settle(&fake, &configured, &[&whole, &part])?;
        identify_all(&fake, &[&whole, &part]);
        if let Some(fields) = fake
            .identities
            .borrow_mut()
            .get_mut("example-org/part")
            .and_then(Value::as_object_mut)
        {
            fields.remove(missing);
        }
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{missing}: {:?}", outcome.error);
        assert_eq!(read_by_get(&fake), vec!["example-org/part"], "{missing}");
        assert_eq!(fake.prepass_queries(), 1, "{missing}");
        assert!(!listed_issues(&fake, &whole), "{missing}");
        assert!(outcome.streams.contains_key(&stream_id(&part)), "{missing}");
    }
    Ok(())
}

/// A query whose answer leaves a repository out fails whole, as the pre-pass's did: each
/// repository it asked about is read with `GET /repos` and through its REST listings, with the
/// warning as before, and the run asks nothing again.
#[test]
fn a_query_that_leaves_a_repository_out_fails_whole() -> Result<()> {
    let whole = repo("example-org", "whole");
    let left_out = repo("example-org", "left-out");
    let fake = public_github(&[&whole, &left_out]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&whole, &left_out])?;
    let next = settle(&fake, &configured, &[&whole, &left_out])?;
    identify_all(&fake, &[&whole, &left_out]);
    fake.activity.borrow_mut().remove("example-org/left-out");
    fake.identities.borrow_mut().remove("example-org/left-out");
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        read_by_get(&fake),
        vec!["example-org/whole", "example-org/left-out"]
    );
    assert_eq!(fake.prepass_queries(), 1);
    assert!(listed_issues(&fake, &whole));
    assert!(listed_issues(&fake, &left_out));
    assert!(
        warned(&outcome, "did not say when 2 repositories last changed"),
        "{:?}",
        outcome.warnings
    );
    Ok(())
}

/// A repository renamed since the run that settled its stream: the query asks it by the name
/// the key gives, GitHub answers it under its new name, and the run reads it under that name,
/// as the `GET /repos` it no longer sends does.
#[test]
fn a_renamed_repository_is_read_under_the_name_the_query_gives() -> Result<()> {
    let old = repo("example-org", "old-name");
    let mut fake = public_github(&[&old]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&old])?;
    let next = settle(&fake, &configured, &[&old])?;
    let renamed = Repo {
        id: 5001,
        ..repo("example-org", "new-name")
    };
    quiet(&fake, &renamed);
    fake.page(
        &issues_url(&api_base(), &renamed, "2026-10-26T00:15:00Z"),
        page(Vec::new()),
    );
    fake.public.insert(
        "example-org/old-name".to_owned(),
        (
            200,
            json!({"id": 5001, "full_name": "example-org/new-name", "private": false}),
        ),
    );
    fake.identify("example-org/old-name", "example-org/new-name", 5001, false);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), Vec::<String>::new());
    assert_eq!(names_asked(&fake), vec![vec!["old-name".to_owned()]]);
    assert!(outcome.streams.contains_key(&stream_id(&renamed)));
    assert!(!outcome.streams.contains_key(&stream_id(&old)));
    Ok(())
}

/// A configured name that a run already read under GitHub's new name, whose stream is settled
/// under that name: no cursor names the configured one, so the run cannot tell that the pre-pass
/// asks about it, and asks nothing before the hello. Each name is read with `GET /repos`, and
/// one query asks about both, as before, rather than one before the hello and one after.
#[test]
fn a_stale_configured_name_leaves_every_name_to_get_and_one_query() -> Result<()> {
    let other = repo("example-org", "other");
    let renamed = repo("example-org", "new-name");
    let mut fake = public_github(&[&other, &renamed]);
    let before = reading_public(config(vec![1], 600, 2000), &[&other, &renamed])?;
    let next = settle(&fake, &before, &[&other, &renamed])?;
    identify_all(&fake, &[&other, &renamed]);
    fake.public.insert(
        "example-org/old-name".to_owned(),
        (
            200,
            json!({"id": 5002, "full_name": "example-org/new-name", "private": false}),
        ),
    );
    let old = repo("example-org", "old-name");
    let configured = reading_public(config(vec![1], 600, 2000), &[&other, &old])?;
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(
        read_by_get(&fake),
        vec!["example-org/other", "example-org/old-name"]
    );
    assert_eq!(names_asked(&fake), vec![vec!["other", "new-name"]]);
    assert!(!listed_issues(&fake, &other));
    assert!(!listed_issues(&fake, &renamed));
    Ok(())
}

/// A stale name configured before the name GitHub gives now, whose stream is settled under the
/// new name: the query asks the new name before the hello, the stale name's `GET /repos`
/// answers the same repository, and the run judges it by the early answer on the name it has
/// now, with no second query, as the pre-pass's one query did; so too when that answer lacks
/// the repository's id.
#[test]
fn a_stale_name_before_the_current_one_costs_no_query_more() -> Result<()> {
    for identified in [true, false] {
        let renamed = repo("example-org", "new-name");
        let mut fake = public_github(&[&renamed]);
        let before = reading_public(config(vec![1], 600, 2000), &[&renamed])?;
        let next = settle(&fake, &before, &[&renamed])?;
        identify_all(&fake, &[&renamed]);
        if !identified {
            if let Some(fields) = fake
                .identities
                .borrow_mut()
                .get_mut("example-org/new-name")
                .and_then(Value::as_object_mut)
            {
                fields.remove("databaseId");
            }
        }
        fake.public.insert(
            "example-org/old-name".to_owned(),
            (
                200,
                json!({"id": 5001, "full_name": "example-org/new-name", "private": false}),
            ),
        );
        let old = repo("example-org", "old-name");
        let configured = reading_public(config(vec![1], 600, 2000), &[&old, &renamed])?;
        let outcome = run(&fake, &next, &configured)?;
        assert!(outcome.error.is_none(), "{identified}: {:?}", outcome.error);
        assert_eq!(
            read_by_get(&fake),
            vec!["example-org/old-name"],
            "{identified}"
        );
        assert_eq!(names_asked(&fake), vec![vec!["new-name"]], "{identified}");
        assert!(!listed_issues(&fake, &renamed), "{identified}");
    }
    Ok(())
}

/// An answer that lacks a field and gives an id other than the one `GET /repos` then gives is
/// of another repository, as when GitHub gave the name to another one between the two: the run
/// does not keep it, and the pre-pass after the hello asks about the repository it reads.
#[test]
fn a_partial_answer_with_another_id_is_not_kept_for_the_repository_read() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = public_github(&[&subject]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    let next = settle(&fake, &configured, &[&subject])?;
    identify_all(&fake, &[&subject]);
    fake.identities.borrow_mut().insert(
        "example-org/tasks".to_owned(),
        json!({"databaseId": 9999, "isPrivate": false, "nameWithOwner": "example-org/tasks"}),
    );
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), vec!["example-org/tasks"]);
    assert_eq!(names_asked(&fake), vec![vec!["tasks"], vec!["tasks"]]);
    Ok(())
}

/// A repository made private since its stream settled: the query says so, and the run warns of
/// it and reads none of it, as when `GET /repos` says so, with no `GET /repos`.
#[test]
fn a_repository_the_query_answers_private_is_not_read() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let mut fake = public_github(&[&subject]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    let next = settle(&fake, &configured, &[&subject])?;
    fake.public.insert(
        "example-org/tasks".to_owned(),
        (
            200,
            json!({"id": 5001, "full_name": "example-org/tasks", "private": true}),
        ),
    );
    fake.identify("example-org/tasks", "example-org/tasks", 5001, true);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), Vec::<String>::new());
    assert!(
        warned(&outcome, "GitHub answers that it is private"),
        "{:?}",
        outcome.warnings
    );
    assert!(!outcome.streams.contains_key(&stream_id(&subject)));
    Ok(())
}

/// A repository whose id the deployment excludes since its stream settled, which the state
/// knows by that id, is not asked about: it is read with `GET /repos` and withheld as before.
/// One whose every pointer the deployment's patterns name is neither asked about nor read, as
/// before.
#[test]
fn an_excluded_repository_is_not_asked_about() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let fake = public_github(&[&subject]);
    let configured = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    let next = settle(&fake, &configured, &[&subject])?;
    identify_all(&fake, &[&subject]);
    let mut by_id = reading_public(config(vec![1], 600, 2000), &[&subject])?;
    by_id.exclude_repository_ids = vec![5001];
    let outcome = run(&fake, &next, &by_id)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), vec!["example-org/tasks"]);
    assert_eq!(fake.prepass_queries(), 0);
    assert!(!outcome.streams.contains_key(&stream_id(&subject)));
    assert!(
        warned(
            &outcome,
            "repository 5001, which the deployment excludes by id"
        ),
        "{:?}",
        outcome.warnings
    );

    let mut patterned = settle(&fake, &configured, &[&subject])?;
    patterned.exclude = vec!["github:example-org/tasks*".to_owned()];
    let outcome = run(&fake, &patterned, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), Vec::<String>::new());
    assert_eq!(fake.prepass_queries(), 0);
    assert!(!outcome.streams.contains_key(&stream_id(&subject)));
    Ok(())
}

/// A fetch down more than 12 hours resolves each repository once in its first run, by the query
/// the run owes, with no `GET /repos`.
#[test]
fn a_run_after_twelve_hours_down_resolves_each_repository_once() -> Result<()> {
    let subjects = numbered(3);
    let refs: Vec<&Repo> = subjects.iter().collect();
    let fake = public_github(&refs);
    let configured = reading_public(config(vec![1], 600, 2000), &refs)?;
    let mut next = settle(&fake, &configured, &refs)?;
    identify_all(&fake, &refs);
    next.window_end = at(LATER_END)? + chrono::TimeDelta::hours(13);
    let outcome = run(&fake, &next, &configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    assert_eq!(read_by_get(&fake), Vec::<String>::new());
    assert_eq!(fake.asked(), vec![3]);
    Ok(())
}
