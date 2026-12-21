//! GitHub record and default-branch commit tests.

use super::super::records::{
    comment_built, issue_built, review_built, review_comment_built, Built,
};
use super::fixtures::*;
use crate::record::Record;
/// A repository with no issue, whose default branch head is `head`, read once with the
/// commits `history` names since the cursor, and returned with the cursors it proposed.
fn a_branch_read_once(
    fake: &FakeGithub,
    subject: &Repo,
    head: &Value,
    history: Vec<Value>,
) -> Result<(TestRequest, SourceOutcome)> {
    quiet(fake, subject);
    branch_at(fake, subject, head);
    let sha = head.get("sha").and_then(Value::as_str).unwrap_or_default();
    fake.page(
        &commits_url(&api_base(), subject, sha, SINCE),
        page(history),
    );
    let first_request = request(BTreeMap::from([(stream_id(subject), CURSOR.to_owned())]))?;
    let first = run(fake, &first_request, &config(vec![1], 600, 2000))?;
    assert_eq!(
        cursor_of(&first, &stream_id(subject))?,
        Some(format!("feed={WINDOW_END},head={sha}@{WINDOW_END}"))
    );
    Ok((first_request, first))
}

#[test]
fn a_branch_whose_head_has_not_moved_lists_no_commit() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "steady");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let head = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &head, vec![head.clone()])?;

    fake.get_log.borrow_mut().clear();
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    assert_eq!(
        *fake.get_log.borrow(),
        vec![
            issues_url(&base, &subject, WINDOW_END),
            head_url(&base, &subject)
        ]
    );
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=aaaaaaa1@{LATER_END}"))
    );
    Ok(())
}

#[test]
fn a_moved_head_is_read_as_a_comparison_whatever_its_commits_dates() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "moved");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;

    // A merged branch brings a commit made before run one's window end, which no listing by
    // time from the stored time reaches, and the merge itself.
    let early = commit("ccccccc3", "2026-10-20T08:00:00Z");
    let merge = commit("bbbbbbb2", "2026-10-27T00:05:00Z");
    branch_at(&fake, &subject, &merge);
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "bbbbbbb2"),
        page(vec![early, merge]),
    );
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    let stored = pointers(&second);
    for pointer in [
        "github:example-org/moved@ccccccc3",
        "github:example-org/moved@bbbbbbb2",
    ] {
        assert!(stored.contains(pointer), "{pointer} is stored: {stored:?}");
    }
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=bbbbbbb2@{LATER_END}"))
    );
    Ok(())
}

#[test]
fn a_comparison_github_cannot_make_lists_the_new_head_since_the_stored_time() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "unrelated");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;

    // The branch now holds a history that shares nothing with the stored head, and GitHub
    // answers the comparison `404`.
    let fresh = commit("bbbbbbb2", "2026-10-27T00:05:00Z");
    branch_at(&fake, &subject, &fresh);
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "bbbbbbb2"),
        Page {
            kind: PageKind::Missing,
            ..Page::default()
        },
    );
    fake.page(
        &commits_url(&base, &subject, "bbbbbbb2", WINDOW_END),
        page(vec![fresh]),
    );
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    assert!(
        pointers(&second).contains("github:example-org/unrelated@bbbbbbb2"),
        "{:?}",
        pointers(&second)
    );
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=bbbbbbb2@{LATER_END}"))
    );
    Ok(())
}

#[test]
fn a_comparison_github_cannot_diff_reads_the_new_head_since_the_stored_time() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "joined");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;

    // A merge brought a whole branch in, and GitHub cannot generate the comparison's diff: it
    // answers `422` and lists none of its commits, on every request of it.
    let render = commit("bbbbbbb2", "2026-10-27T00:05:00Z");
    branch_at(&fake, &subject, &render);
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "bbbbbbb2"),
        Page {
            kind: PageKind::DiffUnavailable,
            ..Page::default()
        },
    );
    fake.page(
        &commits_url(&base, &subject, "bbbbbbb2", WINDOW_END),
        page(vec![render]),
    );
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    // The stream succeeds and moves on to the new head, rather than failing on the same
    // comparison run after run, and it says what the listing by time cannot reach.
    assert!(
        pointers(&second).contains("github:example-org/joined@bbbbbbb2"),
        "{:?}",
        pointers(&second)
    );
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=bbbbbbb2@{LATER_END}"))
    );
    let warned = "could not generate the comparison of aaaaaaa1 with bbbbbbb2";
    assert!(
        second
            .warnings
            .iter()
            .any(|warning| warning.message.contains(warned)),
        "{:?}",
        second.warnings
    );
    Ok(())
}

#[test]
fn a_commit_dated_after_the_window_end_keeps_the_stored_head() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "skewed");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;

    // A commit whose clock ran ahead: dated after run two's window end.
    let ahead = commit("ddddddd4", "2026-10-28T00:00:00Z");
    branch_at(&fake, &subject, &ahead);
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "ddddddd4"),
        page(vec![ahead]),
    );
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    // The commit is held, and the next run compares from the head before it again.
    assert!(!pointers(&second).contains("github:example-org/skewed@ddddddd4"));
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=aaaaaaa1@{LATER_END}"))
    );
    Ok(())
}

#[test]
fn the_pre_pass_reads_a_repository_whose_head_moved_to_an_older_commit() -> Result<()> {
    let base = api_base();
    let steady = repo("example-org", "steady");
    let pushed = repo("example-org", "pushed");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![steady.clone(), pushed.clone()])]),
        ..FakeGithub::default()
    };
    let head = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    for subject in [&steady, &pushed] {
        quiet(&fake, subject);
        branch_at(&fake, subject, &head);
        fake.page(
            &commits_url(&base, subject, "aaaaaaa1", SINCE),
            page(vec![head.clone()]),
        );
    }
    let first_request = request(
        [&steady, &pushed]
            .into_iter()
            .map(|subject| (stream_id(subject), CURSOR.to_owned()))
            .collect(),
    )?;
    let first = run(&fake, &first_request, &config(vec![1], 600, 2000))?;

    // Every time GitHub reports predates the cursor, but one branch was pushed to a commit
    // made before it: only the head's id tells.
    for subject in [&steady, &pushed] {
        fake.changed(subject, "2026-10-20T00:00:00Z");
    }
    fake.head_is(&steady, "aaaaaaa1");
    fake.head_is(&pushed, "eeeeeee5");
    let older = commit("eeeeeee5", "2026-10-21T00:00:00Z");
    branch_at(&fake, &pushed, &older);
    fake.page(
        &compare_url(&base, &pushed, "aaaaaaa1", "eeeeeee5"),
        page(vec![older]),
    );
    fake.get_log.borrow_mut().clear();
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;

    let read = fake.get_log.borrow().clone();
    assert!(
        !read.iter().any(|url| url.contains("/example-org/steady/")),
        "{read:?}"
    );
    // The skipped stream's cursor still names the head it holds, so a later push of older
    // commits is still compared from it.
    assert_eq!(
        cursor_of(&second, &stream_id(&steady))?,
        Some(format!("feed={LATER_END},head=aaaaaaa1@{LATER_END}"))
    );
    assert!(
        pointers(&second).contains("github:example-org/pushed@eeeeeee5"),
        "{:?}",
        pointers(&second)
    );
    Ok(())
}

/// The record of `built`, or an error naming what it was instead.
fn built_record(built: Built) -> Result<Record> {
    match built {
        Built::Record(record) => Ok(*record),
        Built::Held => Err(anyhow!("the item was held")),
        Built::Skip => Err(anyhow!("the item was skipped")),
    }
}

/// Each record keeps what the eligibility rule judges by: who wrote it, as GitHub types the
/// account, and for an issue or pull request its state and assignees.
#[test]
fn issue_and_comment_records_carry_author_type_state_and_assignees() -> Result<()> {
    let subject = repo("example-org", "tasks");
    let end = at(WINDOW_END)?;
    let issue = built_record(issue_built(
        &json!({
            "number": 7,
            "updated_at": "2026-10-25T17:00:00Z",
            "state": "open",
            "user": {"login": "example-implementer[bot]", "type": "Bot"},
            "assignees": [{"login": "example-person"}],
            "pull_request": {},
        }),
        &subject,
        "github",
        end,
    ))?;
    assert_eq!(
        issue.raw,
        json!({"author_type": "Bot", "state": "open", "assignees": ["example-person"]})
    );
    let comment = built_record(comment_built(
        &json!({
            "id": 11,
            "updated_at": "2026-10-25T17:00:00Z",
            "body": "looks fine",
            "user": {"login": "ada", "type": "User"},
        }),
        &subject,
        "github",
        7,
        end,
    ))?;
    assert_eq!(comment.raw, json!({"author_type": "User"}));
    let review = built_record(review_built(
        &json!({
            "id": 12,
            "submitted_at": "2026-10-25T17:00:00Z",
            "state": "APPROVED",
            "user": {"login": "example-reviewer[bot]", "type": "Bot"},
        }),
        &subject,
        "github",
        7,
        end,
    ))?;
    assert_eq!(review.raw, json!({"author_type": "Bot"}));
    let untyped = built_record(review_comment_built(
        &json!({
            "id": 13,
            "updated_at": "2026-10-25T17:00:00Z",
            "user": {"login": "ada"},
        }),
        &subject,
        "github",
        7,
        end,
    ))?;
    assert_eq!(untyped.raw, json!({"author_type": null}));
    Ok(())
}

/// The rewound copy of `first_request`'s run after `first`: the cursor of `subject`'s stream is
/// the one a rewind from `from` hands it ([`crate::rewind`]).
fn rewound_request(
    first_request: &TestRequest,
    first: &SourceOutcome,
    subject: &Repo,
    from: &str,
) -> Result<TestRequest> {
    let mut next = next_request(first_request, first)?;
    let stream = stream_id(subject);
    let stored = next.cursors.get(&stream).cloned();
    next.cursors.insert(
        stream,
        crate::source::rewind_cursor("github", stored.as_deref(), at(from)?),
    );
    Ok(next)
}

/// Deep's probe: the stream holds head `aaaaaaa1`, and a branch whose commit `ccccccc3` is
/// dated before the rewind's time is then merged as `bbbbbbb2`. The rewound run reads the new
/// head's history since the rewind's time and then the comparison from the head the stream
/// held, so `ccccccc3` is stored; each commit both listings name is stored once. Control: the
/// listing by time alone, `commits?sha=bbbbbbb2&since=…`, does not name it.
#[test]
fn a_rewound_stream_compares_from_the_head_it_held() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "rewound");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;

    let early = commit("ccccccc3", "2026-10-20T08:00:00Z");
    let merge = commit("bbbbbbb2", "2026-10-27T00:05:00Z");
    branch_at(&fake, &subject, &merge);
    let from = "2026-10-24T00:00:00Z";
    fake.page(&issues_url(&base, &subject, from), page(Vec::new()));
    fake.page(
        &commits_url(&base, &subject, "bbbbbbb2", from),
        page(vec![merge.clone(), old]),
    );
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "bbbbbbb2"),
        page(vec![early, merge]),
    );
    let second = run(
        &fake,
        &rewound_request(&first_request, &first, &subject, from)?,
        &config(vec![1], 600, 2000),
    )?;

    let stored: Vec<&str> = second
        .records
        .iter()
        .map(|record| record.pointer.as_str())
        .collect();
    for pointer in [
        "github:example-org/rewound@ccccccc3",
        "github:example-org/rewound@bbbbbbb2",
        "github:example-org/rewound@aaaaaaa1",
    ] {
        assert_eq!(
            stored.iter().filter(|stored| **stored == pointer).count(),
            1,
            "{pointer} is stored once: {stored:?}"
        );
    }
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=bbbbbbb2@{LATER_END}"))
    );
    Ok(())
}

/// A rewound run the budget stops after the history listing and before the comparison keeps
/// the head the stream held as the comparison's base, so the next run compares from it and
/// stores `ccccccc3`. The rewound cursor names that head and that it is rewound; a cursor that
/// stream held no head for is handed the bare time.
#[test]
fn a_rewound_run_stopped_before_its_comparison_compares_from_the_held_head_next() -> Result<()> {
    let base = api_base();
    let subject = repo("example-org", "rewound-stopped");
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![subject.clone()])]),
        ..FakeGithub::default()
    };
    let old = commit("aaaaaaa1", "2026-10-25T09:00:00Z");
    let (first_request, first) = a_branch_read_once(&fake, &subject, &old, vec![old.clone()])?;
    let from = "2026-10-24T00:00:00Z";
    let rewound = rewound_request(&first_request, &first, &subject, from)?;
    assert_eq!(
        rewound
            .cursors
            .get(&stream_id(&subject))
            .map(String::as_str),
        Some("feed=2026-10-24T00:00:00Z,head=aaaaaaa1,rewound@2026-10-24T00:00:00Z")
    );
    assert_eq!(
        crate::source::rewind_cursor("github", Some(CURSOR), at(from)?),
        from
    );

    let early = commit("ccccccc3", "2026-10-20T08:00:00Z");
    let merge = commit("bbbbbbb2", "2026-10-27T00:05:00Z");
    branch_at(&fake, &subject, &merge);
    fake.page(&issues_url(&base, &subject, from), page(Vec::new()));
    fake.page(&issues_url(&base, &subject, LATER_END), page(Vec::new()));
    fake.page(
        &commits_url(&base, &subject, "bbbbbbb2", from),
        page(vec![merge.clone(), old]),
    );
    fake.page(
        &compare_url(&base, &subject, "aaaaaaa1", "bbbbbbb2"),
        page(vec![early, merge]),
    );
    // The feed, the head and the history: the comparison waits.
    let second = run(&fake, &rewound, &config(vec![1], 3, 2000))?;
    assert!(
        !pointers(&second).contains("github:example-org/rewound-stopped@ccccccc3"),
        "{:?}",
        pointers(&second)
    );
    assert_eq!(
        cursor_of(&second, &stream_id(&subject))?,
        Some(format!(
            "feed={LATER_END},head=aaaaaaa1,comparing=bbbbbbb2:0@{from}"
        ))
    );
    let third = run(
        &fake,
        &next_request(&rewound, &second)?,
        &config(vec![1], 600, 2000),
    )?;
    assert!(
        pointers(&third).contains("github:example-org/rewound-stopped@ccccccc3"),
        "{:?}",
        pointers(&third)
    );
    assert_eq!(
        cursor_of(&third, &stream_id(&subject))?,
        Some(format!("feed={LATER_END},head=bbbbbbb2@{LATER_END}"))
    );
    Ok(())
}
