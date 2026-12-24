//! What one run's cursor carries to the next, and how the default branch's commits are read.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, Context as _, Result};
use ctx_memory::source::Message;
use serde_json::{json, Value};

use crate::fixtures::{
    against, busy_comment, busy_issue, fetch_busy, minute, pointers, run_fetch,
    run_fetch_excluding, run_fetch_until, scratch, stream_ends, Busy, BUSY, BUSY_ID, BUSY_STREAM,
};
use crate::support::fake_http::FakeHttp;

/// The cursor one stream proposed, which `ctx fetch` stores once its window is written.
fn proposed(messages: &[Message], stream: &str) -> Option<String> {
    stream_ends(messages)
        .into_iter()
        .find(|(name, ..)| name == stream)
        .and_then(|(_, _, cursor, _)| cursor)
}

#[test]
fn a_run_the_budget_stopped_reads_the_follow_up_it_did_not_reach_next_time() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [{ "id": 1004, "full_name": "example-org/example-repo", "default_branch": "main" }],
        })
        .to_string(),
    )?;
    api.json(
        "/repos/example-org/example-repo/issues",
        200,
        &json!([{
            "number": 1,
            "title": "An issue",
            "body": "the issue body",
            "user": {"login": "ada", "id": 1},
            "updated_at": "2026-10-26T10:00:00Z"
        }])
        .to_string(),
    )?;
    api.json(
        "/repos/example-org/example-repo/issues/1/comments",
        200,
        "[]",
    )?;
    api.json("/repos/example-org/example-repo/commits", 200, "[]")?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<(Option<String>, usize, Vec<Message>)> {
        let state = scratch("held")?;
        // One request is all the first run may spend, so it reads the issues feed and stops
        // before the comments listing with the cursor held.
        let first = run_fetch(
            json!({ "installations": [1_000_002], "request_budget": 1 }),
            state.to_path_buf(),
            BTreeMap::new(),
        )?;
        let held = proposed(&first, "github:example-org/example-repo");
        let boundary = api.requests()?.len();
        let cursors = held.clone().map_or_else(BTreeMap::new, |cursor| {
            BTreeMap::from([("github:example-org/example-repo".to_owned(), cursor)])
        });
        let second = run_fetch(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            cursors,
        )?;
        Ok((held, boundary, second))
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let (held, boundary, second) = outcome?;
    // The first run held its cursor at the window start it read from.
    assert_eq!(held.as_deref(), Some("2026-10-26T00:00:00Z"));
    let requests = api.requests()?;
    let after_hold: Vec<_> = requests.into_iter().skip(boundary).collect();
    assert!(
        after_hold
            .iter()
            .any(|request| request.path == "/repos/example-org/example-repo/issues/1/comments"),
        "the follow-up the held run never reached is read: {after_hold:?}"
    );
    assert_eq!(
        proposed(&second, "github:example-org/example-repo").as_deref(),
        Some("2026-10-27T00:00:00Z"),
        "the second run finished, so its cursor moves to the window end",
    );
    Ok(())
}

/// Registers one pull request whose review was submitted after the first run's window ended,
/// and a GraphQL API whose answer to the second run is stale: it names nothing after the first
/// run's window end.
fn a_review_held_over_two_runs(api: &FakeHttp) -> Result<()> {
    api.json(
        "/app/installations/1000002/access_tokens",
        201,
        &json!({ "token": "ghs_other", "expires_at": "2026-10-27T09:00:00Z" }).to_string(),
    )?;
    api.json(
        "/installation/repositories",
        200,
        &json!({
            "total_count": 1,
            "repositories": [{ "id": 1004, "full_name": "example-org/example-repo", "default_branch": "main" }],
        })
        .to_string(),
    )?;
    // The review submitted while the first run was under way moves the pull request's
    // `updated_at`, so the second run's feed names it again.
    let pull = |updated: &str| {
        json!([{
            "number": 2,
            "title": "A pull request",
            "body": "the pull request body",
            "pull_request": {"url": "https://api.github.com/repos/example-org/example-repo/pulls/2"},
            "user": {"login": "ada", "id": 1},
            "updated_at": updated
        }])
        .to_string()
    };
    api.json(
        "/repos/example-org/example-repo/issues",
        200,
        &pull("2026-10-26T11:00:00Z"),
    )?;
    api.then_json(
        "/repos/example-org/example-repo/issues",
        200,
        &pull("2026-10-27T00:03:00Z"),
    )?;
    api.json(
        "/repos/example-org/example-repo/issues/2/comments",
        200,
        "[]",
    )?;
    api.json(
        "/repos/example-org/example-repo/pulls/2/comments",
        200,
        "[]",
    )?;
    api.json("/repos/example-org/example-repo/commits", 200, "[]")?;
    api.json(
        "/repos/example-org/example-repo/pulls/2/reviews",
        200,
        &json!([{
            "id": 7005,
            "body": "submitted while the fetch was running",
            "state": "APPROVED",
            "user": {"login": "carol", "id": 3},
            "submitted_at": "2026-10-27T00:03:00Z"
        }])
        .to_string(),
    )?;
    api.json(
        "/graphql",
        200,
        &json!({ "data": { "r0": activity("2026-10-26T11:00:00Z") } }).to_string(),
    )
}

#[test]
fn a_review_held_past_the_window_is_read_by_the_next_run_whatever_graphql_says() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let api = FakeHttp::start()?;
    a_review_held_over_two_runs(&api)?;

    let credential = json!({
        "app_id": "1234567",
        "private_key": include_str!("../fixtures/jwt-signing-key.pem"),
    })
    .to_string();
    crate::support::fake_lane::set_for_this_process()?;
    std::env::set_var("CTX_GITHUB_API", api.url(""));
    std::env::set_var("CTX_CREDENTIAL_GITHUB_APP", &credential);

    let outcome = (|| -> Result<(Vec<Message>, usize, Vec<Message>)> {
        let state = scratch("held-review")?;
        let first = run_fetch(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::new(),
        )?;
        let cursor = proposed(&first, "github:example-org/example-repo")
            .context("the first run proposed a cursor")?;
        let boundary = api.requests()?.len();
        let second = run_fetch_until(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([("github:example-org/example-repo".to_owned(), cursor)]),
            "2026-10-27T01:00:00Z",
        )?;
        Ok((first, boundary, second))
    })();

    std::env::remove_var("CTX_CREDENTIAL_GITHUB_APP");
    std::env::remove_var("CTX_GITHUB_API");

    let (first, boundary, second) = outcome?;
    let review = "github:example-org/example-repo#2/review/7005".to_owned();
    assert!(
        !pointers(&first).contains(&review),
        "the first run's window ends before the review: {:?}",
        pointers(&first)
    );
    let requests = api.requests()?;
    let reviews = requests
        .iter()
        .skip(boundary)
        .filter(|request| request.path == "/repos/example-org/example-repo/pulls/2/reviews")
        .count();
    assert_eq!(reviews, 1, "the stream that held a review is read again");
    assert!(
        pointers(&second).contains(&review),
        "the held review reaches the next window: {:?}",
        pointers(&second)
    );
    Ok(())
}

/// One repository's answer to the GraphQL pre-pass, every time in it `newest`. The repositories
/// these tests serve have no commit, so the default branch is `null`, as GitHub answers then.
fn activity(newest: &str) -> Value {
    json!({
        "pushedAt": newest,
        "defaultBranchRef": null,
        "issues": { "nodes": [{ "updatedAt": newest }] },
        "pullRequests": { "nodes": [{ "updatedAt": newest }] },
    })
}

/// GitHub ties an `ETag` to the token that read the page, and every fetch mints its own
/// installation token, so no stored `ETag` ever answered `304` on a later run: hundreds of
/// conditional requests got no `304`. An unchanged repository must still cost no REST request on
/// the next run: the GraphQL pre-pass says nothing changed since its cursor. With no condition
/// sent any more, the test asserts that the second run sends no REST request at all.
#[test]
fn an_unchanged_listing_costs_nothing_on_the_next_run_under_its_new_token() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let busy = Busy {
        activity: Some(activity("2026-10-20T00:00:00Z")),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;

    let outcome = against(address, || {
        let state = scratch("unchanged")?;
        let first = run_fetch(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::new(),
        )?;
        let cursor = proposed(&first, BUSY_STREAM).context("the first run proposed a cursor")?;
        let boundary = shared
            .lock()
            .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
            .requests
            .len();
        let second = run_fetch_until(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), cursor)]),
            "2026-10-27T00:15:00Z",
        )?;
        Ok((boundary, second))
    });

    let (boundary, second) = outcome?;
    let busy = shared
        .lock()
        .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?;
    assert_eq!(busy.minted, 2, "each run minted its own token");
    let later: Vec<&String> = busy.requests.iter().skip(boundary).collect();
    assert!(
        later.iter().any(|target| target.starts_with("/graphql")),
        "the second run asked when the repository last changed: {later:?}"
    );
    assert!(
        !later.iter().any(|target| target.starts_with("/repos/")),
        "the second run paid for listings that had not changed: {later:?}"
    );
    assert_eq!(
        proposed(&second, BUSY_STREAM).as_deref(),
        Some("2026-10-27T00:15:00Z"),
        "the unchanged stream's cursor moves to the second run's window end"
    );
    Ok(())
}

/// A linear history `c000001` … of `count` commits, one minute apart from 2026-10-25T08:01,
/// and its newest commit.
fn linear(count: u64) -> (BTreeMap<String, (Vec<String>, String)>, String) {
    let mut commits = BTreeMap::new();
    let mut parent: Option<String> = None;
    for index in 1..=count {
        let sha = format!("c{index:06x}");
        commits.insert(
            sha.clone(),
            (parent.iter().cloned().collect(), minute(index)),
        );
        parent = Some(sha);
    }
    (commits, parent.unwrap_or_default())
}

fn busy_commit(sha: &str) -> String {
    format!("github:example-org/busy@{sha}")
}

/// A force push between two runs replaces the default branch with a history that shares only
/// its first commit with the one stored, and whose commits were made before the first run's
/// window ended. A listing by time from the stored time never reaches them; comparing the head
/// the first run stored with the new one lists them.
#[test]
fn a_force_push_between_runs_leaves_no_rewritten_commit_unread() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (mut commits, head) = linear(3);
    commits.insert(
        "f000001".to_owned(),
        (
            vec!["c000001".to_owned()],
            "2026-10-26T05:00:00Z".to_owned(),
        ),
    );
    commits.insert(
        "f000002".to_owned(),
        (
            vec!["f000001".to_owned()],
            "2026-10-26T06:00:00Z".to_owned(),
        ),
    );
    let busy = Busy {
        commits,
        main: Some(head),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;

    let (first, second) = against(address, || {
        let state = scratch("force-push-between")?;
        let first = run_fetch(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), "2026-10-01T00:00:00Z".to_owned())]),
        )?;
        let cursor = proposed(&first, BUSY_STREAM).context("the first run proposed a cursor")?;
        shared
            .lock()
            .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
            .main = Some("f000002".to_owned());
        let second = run_fetch_until(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), cursor)]),
            "2026-10-27T00:15:00Z",
        )?;
        Ok((first, second))
    })?;

    for sha in ["c000001", "c000002", "c000003"] {
        assert!(
            pointers(&first).contains(&busy_commit(sha)),
            "{sha} is read"
        );
    }
    for sha in ["f000001", "f000002"] {
        assert!(
            pointers(&second).contains(&busy_commit(sha)),
            "the rewritten commit {sha} is read: {:?}",
            pointers(&second)
        );
    }
    Ok(())
}

/// Two runs of `example-org/busy`: the first stores the linear history `c000001`…`c000003` and its
/// head; then 150 commits `d000001`… dated by `dated` land on top of it, and the comparison
/// from the stored head lists only the oldest 100 of them, as GitHub cuts a long one short.
/// Returns the second run's messages.
fn a_comparison_cut_short(label: &str, dated: fn(u64) -> String) -> Result<Vec<Message>> {
    let (commits, head) = linear(3);
    let busy = Busy {
        commits,
        main: Some(head),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;
    against(address, || {
        let state = scratch(label)?;
        let first = run_fetch(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), "2026-10-01T00:00:00Z".to_owned())]),
        )?;
        let cursor = proposed(&first, BUSY_STREAM).context("the first run proposed a cursor")?;
        assert!(cursor.contains("head=c000003"), "{cursor}");
        {
            let mut busy = shared
                .lock()
                .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?;
            let mut parent = "c000003".to_owned();
            for index in 1..=150 {
                let sha = format!("d{index:06x}");
                busy.commits
                    .insert(sha.clone(), (vec![parent.clone()], dated(index)));
                parent = sha;
            }
            busy.main = Some(parent);
            busy.compare_cap = Some(100);
        }
        run_fetch_until(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), cursor)]),
            "2026-10-27T00:15:00Z",
        )
    })
}

/// GitHub answers a comparison with `total_commits`, and may list fewer commits than that
/// across its pages. A run that stored the head after such an answer would never read the
/// rest: the next comparison starts from that head (round-4 review of d5655fc, N4-5). The
/// commits it did not list are read from the head's history since the stored time.
#[test]
fn a_comparison_github_cuts_short_leaves_no_commit_unread() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let second = a_comparison_cut_short("compare-short", |index| {
        format!("2026-10-27T00:{:02}:{:02}Z", 1 + index / 60, index % 60)
    })?;

    let stored = pointers(&second);
    let missing: Vec<String> = (1..=150)
        .map(|index| format!("d{index:06x}"))
        .filter(|sha| !stored.contains(&busy_commit(sha)))
        .collect();
    assert!(missing.is_empty(), "commits never read: {missing:?}");
    let cursor = proposed(&second, BUSY_STREAM).context("the second run proposed a cursor")?;
    assert!(cursor.contains("head=d000096"), "{cursor}");
    Ok(())
}

/// When the commits a short comparison left out are older than the stored time, the history
/// since that time does not reach them either, so the run holds the head it was given: the
/// next run compares from it again rather than from a head past commits never read.
#[test]
fn a_comparison_cut_short_past_older_commits_holds_the_stored_head() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let second = a_comparison_cut_short("compare-short-old", |index| {
        format!("2026-10-26T10:{:02}:{:02}Z", index / 60, index % 60)
    })?;

    let cursor = proposed(&second, BUSY_STREAM).context("the second run proposed a cursor")?;
    assert!(
        cursor.contains("head=c000003"),
        "the head moved past commits never read: {cursor}"
    );
    let stored = pointers(&second);
    for index in 1..=100 {
        let sha = format!("d{index:06x}");
        assert!(stored.contains(&busy_commit(&sha)), "{sha} is read");
    }
    Ok(())
}

/// A force push during the read: the default branch drops its ten newest commits right after
/// the run's first request for commits. A listing that names the branch moves every later
/// commit ten places up, so ten commits that stay on the branch fall between its first and
/// second page. A listing that names the head read first cannot change.
#[test]
fn a_force_push_during_the_read_hides_no_commit_that_stays_on_the_branch() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (commits, head) = linear(150);
    let busy = Busy {
        commits,
        main: Some(head),
        change: Some((
            format!("{BUSY}/commits"),
            Box::new(|busy: &mut Busy| busy.main = Some(format!("c{:06x}", 140))),
        )),
        ..Busy::default()
    };
    let (address, _) = busy.serve()?;

    let stored = fetch_busy(address, "force-push-during")?;

    for index in 1..=140 {
        let pointer = busy_commit(&format!("c{index:06x}"));
        assert!(stored.contains(&pointer), "{pointer} is read");
    }
    Ok(())
}

/// 150 issues changed in one second, each with a comment, read at 50 requests a run. A run
/// lists the whole second (two pages), finishes 48 issues in the order of their numbers and
/// names the last one, so the next run goes on after it. Four runs read every comment: 150
/// comment listings, two feed pages a run and the branch head come to 159 requests, more than
/// three runs' 150. A position that names only a time sent every run back to the start of the
/// second, so the same issues were read on every run and the rest never.
#[test]
fn a_second_with_more_issues_than_one_runs_budget_is_finished_across_runs() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let busy = Busy {
        issues: (1..=150)
            .map(|number| busy_issue(number, "2026-10-26T12:00:00Z"))
            .collect(),
        comments: (1..=150)
            .map(|number| {
                (
                    number,
                    vec![busy_comment(10_000 + number, "2026-10-26T12:00:00Z")],
                )
            })
            .collect(),
        ..Busy::default()
    };
    let (address, _) = busy.serve()?;

    let (stored, cursors) = against(address, || {
        let state = scratch("same-second")?;
        let mut cursors =
            BTreeMap::from([(BUSY_STREAM.to_owned(), "2026-10-01T00:00:00Z".to_owned())]);
        let mut stored = BTreeSet::new();
        let mut proposals = Vec::new();
        for _ in 0..6 {
            let messages = run_fetch(
                json!({ "installations": [1_000_002], "request_budget": 50 }),
                state.to_path_buf(),
                cursors.clone(),
            )?;
            stored.extend(pointers(&messages));
            let cursor = proposed(&messages, BUSY_STREAM).context("a cursor is proposed")?;
            proposals.push(cursor.clone());
            if cursor == "2026-10-27T00:00:00Z" {
                break;
            }
            cursors.insert(BUSY_STREAM.to_owned(), cursor);
        }
        Ok((stored, proposals))
    })?;

    for number in 1..=150 {
        let pointer = format!(
            "github:example-org/busy#{number}/comment/{}",
            10_000 + number
        );
        assert!(
            stored.contains(&pointer),
            "{pointer} is read: cursors {cursors:?}"
        );
    }
    assert_eq!(
        cursors,
        vec![
            "feed=2026-10-26T12:00:00Z,issue=48@2026-10-01T00:00:00Z".to_owned(),
            "feed=2026-10-26T12:00:00Z,issue=96@2026-10-01T00:00:00Z".to_owned(),
            "feed=2026-10-26T12:00:00Z,issue=144@2026-10-01T00:00:00Z".to_owned(),
            "2026-10-27T00:00:00Z".to_owned(),
        ]
    );
    Ok(())
}

/// The commit records a run sent, in the order it sent them.
fn commit_records(messages: &[Message]) -> Vec<String> {
    messages
        .iter()
        .filter_map(|message| match message {
            Message::Record(record) if record.pointer.contains('@') => Some(record.pointer.clone()),
            _ => None,
        })
        .collect()
}

/// 350 commits since the stored time, read at four requests a run: the issues feed, the head
/// and two pages of 100 commits fit in the first run. The second run reads the same listing of
/// the same commit from page 3, though the branch moved on meanwhile, and stores that commit as
/// the head; the third compares it with the new head. Every commit is sent once. Listing the
/// moving head's history from its top on every run sent its newest 200 commits again each time
/// and never reached the rest.
#[test]
fn a_history_longer_than_one_runs_budget_is_read_across_runs_and_each_commit_once() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (mut commits, head) = linear(350);
    commits.insert(
        "d000001".to_owned(),
        (vec![head.clone()], "2026-10-27T00:05:00Z".to_owned()),
    );
    let busy = Busy {
        commits,
        main: Some(head.clone()),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;
    let config = json!({ "installations": [1_000_002], "request_budget": 4 });

    let (runs, cursors, second_requests) = against(address, || {
        let state = scratch("long-history")?;
        let mut cursor = "2026-10-01T00:00:00Z".to_owned();
        let mut runs = Vec::new();
        let mut cursors = Vec::new();
        let mut second_requests = Vec::new();
        for (run, window_end) in [
            "2026-10-27T00:00:00Z",
            "2026-10-27T00:15:00Z",
            "2026-10-27T00:30:00Z",
        ]
        .into_iter()
        .enumerate()
        {
            if run == 1 {
                // The branch moves on between the first run and the second.
                shared
                    .lock()
                    .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
                    .main = Some("d000001".to_owned());
            }
            let before = shared
                .lock()
                .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
                .requests
                .len();
            let messages = run_fetch_until(
                config.clone(),
                state.to_path_buf(),
                BTreeMap::from([(BUSY_STREAM.to_owned(), cursor.clone())]),
                window_end,
            )?;
            if run == 1 {
                second_requests = shared
                    .lock()
                    .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
                    .requests
                    .iter()
                    .skip(before)
                    .cloned()
                    .collect();
            }
            cursor = proposed(&messages, BUSY_STREAM).context("a cursor is proposed")?;
            cursors.push(cursor.clone());
            runs.push(commit_records(&messages));
        }
        Ok((runs, cursors, second_requests))
    })?;

    assert_eq!(
        cursors,
        vec![
            format!("feed=2026-10-27T00:00:00Z,reading={head}:2@2026-10-01T00:00:00Z"),
            format!("feed=2026-10-27T00:15:00Z,head={head}@2026-10-27T00:15:00Z"),
            "feed=2026-10-27T00:30:00Z,head=d000001@2026-10-27T00:30:00Z".to_owned(),
        ]
    );
    assert!(
        second_requests
            .iter()
            .any(|target| target.contains(&format!("sha={head}")) && target.contains("page=3")),
        "the second run goes on at page 3 of the first run's listing: {second_requests:?}"
    );
    assert!(
        !second_requests
            .iter()
            .any(|target| target.contains("sha=d000001") || target.contains("sha=main")),
        "the second run does not list the new head's history: {second_requests:?}"
    );
    let sent = runs.iter().flatten().cloned().collect::<Vec<_>>();
    let unique = sent.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(sent.len(), unique.len(), "no commit is sent twice");
    assert_eq!(unique.len(), 351, "every commit is sent");
    assert!(unique.contains(&busy_commit("c000001")));
    assert!(unique.contains(&busy_commit("d000001")));
    Ok(())
}

/// A deployment that excludes a repository's commits gets its issues and none of its commits,
/// and the run spends no request on the commits.
#[test]
fn an_excluded_commit_stream_is_not_read() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (commits, head) = linear(3);
    let busy = Busy {
        commits,
        main: Some(head),
        issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;

    let messages = against(address, || {
        let state = scratch("excluded-commits")?;
        run_fetch_excluding(
            json!({ "installations": [1_000_002] }),
            state.to_path_buf(),
            BTreeMap::from([(BUSY_STREAM.to_owned(), "2026-10-01T00:00:00Z".to_owned())]),
            "2026-10-27T00:00:00Z",
            &["github:example-org/busy@*"],
        )
    })?;

    let sent = pointers(&messages);
    assert!(sent.contains("github:example-org/busy#1"), "{sent:?}");
    assert!(commit_records(&messages).is_empty(), "{sent:?}");
    let requests = shared
        .lock()
        .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
        .requests
        .clone();
    assert!(
        !requests
            .iter()
            .any(|target| target.starts_with(&format!("{BUSY}/commits"))
                || target.starts_with(&format!("{BUSY}/compare"))),
        "no commit is asked for: {requests:?}"
    );
    assert_eq!(
        proposed(&messages, BUSY_STREAM).as_deref(),
        Some("2026-10-27T00:00:00Z"),
        "the stream is read to the window end, with no head to compare from"
    );
    Ok(())
}

/// A repository `CTX_GITHUB_EXCLUDE_REPOSITORY_IDS` names by GitHub's id of it is not read at
/// all: the source lists no stream for it and sends no request about it, so a renamed or
/// transferred repository, whose pointers no longer match a pattern written for its old name,
/// stays out. Control: the same run without the variable reads its issue.
#[test]
fn a_repository_the_environment_excludes_by_id_is_not_read() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    ctx_memory::source::enable_content_net();
    for excluded in [true, false] {
        let busy = Busy {
            issues: vec![busy_issue(1, "2026-10-26T12:00:00Z")],
            ..Busy::default()
        };
        let (address, shared) = busy.serve()?;
        let messages = against(address, || {
            let state = scratch(&format!("excluded-by-id-{excluded}"))?;
            if excluded {
                std::env::set_var(
                    "CTX_GITHUB_EXCLUDE_REPOSITORY_IDS",
                    format!("9000000003,{BUSY_ID}"),
                );
            }
            let run = run_fetch(
                json!({ "installations": [1_000_002] }),
                state.to_path_buf(),
                BTreeMap::from([(BUSY_STREAM.to_owned(), "2026-10-01T00:00:00Z".to_owned())]),
            );
            std::env::remove_var("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS");
            run
        })?;
        let requests = shared
            .lock()
            .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
            .requests
            .clone();
        let read = requests.iter().any(|target| target.starts_with(BUSY));
        let streams = stream_ends(&messages)
            .into_iter()
            .map(|(stream, ..)| stream)
            .collect::<Vec<_>>();
        if excluded {
            assert!(pointers(&messages).is_empty(), "{:?}", pointers(&messages));
            assert!(streams.is_empty(), "{streams:?}");
            assert!(!read, "no request names the repository: {requests:?}");
        } else {
            assert!(
                pointers(&messages).contains("github:example-org/busy#1"),
                "{:?}",
                pointers(&messages)
            );
            assert_eq!(streams, [BUSY_STREAM]);
            assert!(read, "{requests:?}");
        }
    }
    Ok(())
}

/// 350 commits dated before the stored time land on the stored head, so only the comparison
/// lists them, oldest first. Read at four requests a run, the comparison goes on from the page
/// after the last one read, and every commit is sent once. Comparing from page 1 on every run
/// sent the same first pages again and never reached the rest.
#[test]
fn a_comparison_longer_than_one_runs_budget_is_read_across_runs_and_each_commit_once() -> Result<()>
{
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (mut commits, head) = linear(3);
    let mut parent = head.clone();
    let mut newest = head.clone();
    for index in 1..=350_u64 {
        let sha = format!("d{index:06x}");
        commits.insert(
            sha.clone(),
            (
                vec![parent.clone()],
                format!("2026-10-26T{:02}:{:02}:00Z", 1 + index / 60, index % 60),
            ),
        );
        parent.clone_from(&sha);
        newest = sha;
    }
    let busy = Busy {
        commits,
        main: Some(head.clone()),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;
    let config = json!({ "installations": [1_000_002], "request_budget": 4 });

    let (runs, cursors) = against(address, || {
        let state = scratch("long-comparison")?;
        let mut cursor = "2026-10-01T00:00:00Z".to_owned();
        let mut runs = Vec::new();
        let mut cursors = Vec::new();
        for (run, window_end) in [
            "2026-10-27T00:00:00Z",
            "2026-10-27T00:15:00Z",
            "2026-10-27T00:30:00Z",
        ]
        .into_iter()
        .enumerate()
        {
            if run == 1 {
                shared
                    .lock()
                    .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
                    .main = Some(newest.clone());
            }
            let messages = run_fetch_until(
                config.clone(),
                state.to_path_buf(),
                BTreeMap::from([(BUSY_STREAM.to_owned(), cursor.clone())]),
                window_end,
            )?;
            cursor = proposed(&messages, BUSY_STREAM).context("a cursor is proposed")?;
            cursors.push(cursor.clone());
            runs.push(commit_records(&messages));
        }
        Ok((runs, cursors))
    })?;

    assert_eq!(
        cursors.get(1),
        Some(&format!(
            "feed=2026-10-27T00:15:00Z,head={head},comparing={newest}:2@2026-10-27T00:00:00Z"
        )),
        "the second run names the comparison and the two pages it read: {cursors:?}"
    );
    assert_eq!(
        cursors.get(2),
        Some(&format!(
            "feed=2026-10-27T00:30:00Z,head={newest}@2026-10-27T00:30:00Z"
        ))
    );
    let sent = runs.iter().skip(1).flatten().cloned().collect::<Vec<_>>();
    let unique = sent.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(sent.len(), unique.len(), "no commit is sent twice");
    assert_eq!(unique.len(), 350, "every commit on top is sent");
    Ok(())
}

/// A comparison GitHub cuts short, of commits dated before the stored time, whose fill from the
/// head's history the budget stops: the stream keeps the stored head and compares from it
/// again, because the history since the stored time can never reach the commits the
/// comparison left out, and storing the new head would skip them.
#[test]
fn a_stopped_fill_of_a_short_comparison_keeps_the_stored_head() -> Result<()> {
    if !crate::support::test_environment::isolate()? {
        return Ok(());
    }
    let (mut commits, head) = linear(3);
    let mut parent = head.clone();
    for index in 1..=350_u64 {
        let sha = format!("d{index:06x}");
        commits.insert(
            sha.clone(),
            (
                vec![parent.clone()],
                format!("2026-10-26T{:02}:{:02}:00Z", 1 + index / 60, index % 60),
            ),
        );
        parent = sha;
    }
    let busy = Busy {
        commits,
        main: Some(head.clone()),
        compare_cap: Some(100),
        ..Busy::default()
    };
    let (address, shared) = busy.serve()?;

    let cursors = against(address, || {
        let state = scratch("short-fill")?;
        let mut cursor = "2026-10-01T00:00:00Z".to_owned();
        let mut cursors = Vec::new();
        for (run, window_end) in [
            "2026-10-27T00:00:00Z",
            "2026-10-27T00:15:00Z",
            "2026-10-27T00:30:00Z",
        ]
        .into_iter()
        .enumerate()
        {
            if run == 1 {
                shared
                    .lock()
                    .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
                    .main = Some(parent.clone());
            }
            let messages = run_fetch_until(
                json!({ "installations": [1_000_002], "request_budget": 3 }),
                state.to_path_buf(),
                BTreeMap::from([(BUSY_STREAM.to_owned(), cursor.clone())]),
                window_end,
            )?;
            cursor = proposed(&messages, BUSY_STREAM).context("a cursor is proposed")?;
            cursors.push(cursor.clone());
        }
        Ok(cursors)
    })?;

    for cursor in cursors.iter().skip(1) {
        assert!(
            cursor.contains(&format!("head={head}")) && !cursor.contains(&parent),
            "the stream keeps the stored head and names no new one: {cursors:?}"
        );
    }
    Ok(())
}
