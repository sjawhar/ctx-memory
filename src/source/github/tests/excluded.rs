//! Repositories the deployment excludes by GitHub's id of each.

use super::fixtures::*;

/// GitHub's id of the repository the deployment excludes.
const EXCLUDED_ID: u64 = 9_000_000_001;
/// GitHub's id of the repository it reads.
const KEPT_ID: u64 = 9_000_000_002;

/// One installation holding two repositories, each with one issue: the one whose id is
/// `EXCLUDED_ID`, `owner/name` now, and `kept`. The pre-pass knows both as unchanged since long
/// before the window, so a settled stream of either is asked about and not read through REST.
fn installation(owner: &str, name: &str) -> (FakeGithub, Repo, Repo) {
    let base = api_base();
    let excluded = Repo {
        id: EXCLUDED_ID,
        ..repo(owner, name)
    };
    let kept = Repo {
        id: KEPT_ID,
        ..repo("example-org", "kept")
    };
    let fake = FakeGithub {
        repos: BTreeMap::from([(1, vec![excluded.clone(), kept.clone()])]),
        ..FakeGithub::default()
    };
    for subject in [&excluded, &kept] {
        quiet(&fake, subject);
        fake.page(
            &issues_url(&base, subject, SINCE),
            page(vec![issue(1, "2026-10-25T10:00:00Z")]),
        );
        fake.page(&issue_comments_url(&base, subject, 1), page(Vec::new()));
        fake.changed(subject, "2026-09-01T00:00:00Z");
    }
    (fake, excluded, kept)
}

/// A repository GitHub names in mixed case, `Example-Org/Busy`, whose every pointer a pattern in
/// lower case names, `github:example-org/busy*`, is neither planned nor read: GitHub's names are
/// the same in any case. Control: with no pattern, it is planned and read.
#[test]
fn a_repository_github_names_in_mixed_case_is_excluded_by_a_lower_case_pattern() -> Result<()> {
    let subject = repo("Example-Org", "Busy");
    for patterned in [false, true] {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        quiet(&fake, &subject);
        let mut request = request(BTreeMap::new())?;
        if patterned {
            request.exclude = vec!["github:example-org/busy*".to_owned()];
        }
        let outcome = run(&fake, &request, &config(vec![1], 600, 2000))?;
        let read = fake
            .get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/Busy/"));
        assert_eq!(
            outcome.streams.contains_key("github:Example-Org/Busy"),
            !patterned,
            "patterned {patterned}: {:?}",
            outcome.streams.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            read,
            !patterned,
            "patterned {patterned}: {:?}",
            fake.get_log.borrow()
        );
    }
    Ok(())
}

/// A pattern in lower case names an item of a repository GitHub names in mixed case,
/// `Example-Org/Busy`: the cursor of a stream the budget stops right after issue 2 names no
/// issue, since a cursor may not name one a pattern names. So the patterns the run reads its
/// cursors by fold case as the listing's do ([`super::super::rule_exclusion`]). The fetch, not
/// the source, drops the records such a pattern names ([`crate::fetch`]). Control: with no
/// pattern, the cursor names issue 2.
#[test]
fn a_lower_case_pattern_names_an_item_of_a_repository_github_names_in_mixed_case() -> Result<()> {
    let base = api_base();
    let subject = repo("Example-Org", "Busy");
    let stream = stream_id(&subject);
    let second = "2026-10-25T10:00:00Z";
    for patterned in [false, true] {
        let fake = FakeGithub {
            repos: BTreeMap::from([(1, vec![subject.clone()])]),
            ..FakeGithub::default()
        };
        let feed = page(vec![issue(1, second), issue(2, second), issue(3, second)]);
        for since in [SINCE, second] {
            fake.page(&issues_url(&base, &subject, since), feed.clone());
        }
        for number in 1..=3 {
            fake.page(
                &issue_comments_url(&base, &subject, number),
                page(Vec::new()),
            );
        }
        let mut request = request(BTreeMap::from([(stream.clone(), CURSOR.to_owned())]))?;
        if patterned {
            request.exclude = vec!["github:example-org/busy#2".to_owned()];
        }
        // A budget of 3, one feed page and two issues' comments, stops the stream after issue 2.
        let outcome = run(&fake, &request, &config(vec![1], 3, 2000))?;

        let said = outcome
            .warnings
            .iter()
            .map(|warning| warning.message.clone())
            .collect::<Vec<_>>();
        assert!(
            said.iter()
                .any(|warning| warning.contains("request budget")),
            "patterned {patterned}: the budget did not stop the stream: {said:?}"
        );
        let cursor = cursor_of(&outcome, &stream)?.unwrap_or_default();
        assert_eq!(
            cursor.contains("issue=2"),
            !patterned,
            "patterned {patterned}: {cursor}"
        );
    }
    Ok(())
}

/// Whether a GraphQL request the source sent asks about a repository called `owner/name`.
fn asked_about(fake: &FakeGithub, owner: &str, name: &str) -> bool {
    fake.graphql_log.borrow().iter().any(|request| {
        request
            .get("variables")
            .and_then(Value::as_object)
            .is_some_and(|variables| {
                (0..variables.len() / 2).any(|index| {
                    variables.get(&format!("o{index}")) == Some(&json!(owner))
                        && variables.get(&format!("n{index}")) == Some(&json!(name))
                })
            })
    })
}

/// A repository the deployment excludes by its id is never read, and stays excluded under the
/// name GitHub gives it after a rename or a transfer to another owner. A first run, with no id
/// excluded, reads both repositories and settles their streams. The second, with the id excluded,
/// lists no stream for the repository, asks the GraphQL pre-pass nothing of it, sends no REST
/// request about it and keeps no settled state for it, though a second installation's refused
/// listing keeps the run from forgetting the streams it did not plan, so none of its issues
/// becomes a record. Control: a second run with no id excluded asks the pre-pass about it and
/// lists its stream.
#[test]
fn a_repository_excluded_by_id_is_never_read_under_any_name() -> Result<()> {
    for (owner, name) in [
        ("example-org", "private"),
        ("example-org", "private-renamed"),
        ("other-org", "private"),
    ] {
        for exclude in [vec![EXCLUDED_ID], Vec::new()] {
            let (mut fake, excluded, kept) = installation(owner, name);
            fake.throttled = BTreeSet::from([2]);
            let cursors = BTreeMap::from([
                (stream_id(&excluded), CURSOR.to_owned()),
                (stream_id(&kept), CURSOR.to_owned()),
            ]);
            let first_request = request(cursors)?;
            let first = run(&fake, &first_request, &config(vec![1, 2], 600, 2000))?;
            assert!(first.error.is_none(), "{:?}", first.error);
            assert!(
                pointers(&first).contains(&format!("{}#1", stream_id(&excluded))),
                "the first run, with no id excluded, reads {owner}/{name}"
            );
            let rest_before = fake.get_log.borrow().len();

            let second_config = GithubConfig {
                exclude_repository_ids: exclude.clone(),
                ..config(vec![1, 2], 600, 2000)
            };
            let second = run(
                &fake,
                &next_request(&first_request, &first)?,
                &second_config,
            )?;
            assert!(second.error.is_none(), "{:?}", second.error);
            let streams: BTreeSet<String> = second.streams.keys().cloned().collect();
            let read_by_rest = fake
                .get_log
                .borrow()
                .iter()
                .skip(rest_before)
                .any(|url| url.contains(&format!("/repos/{owner}/{name}/")));
            let settled = std::fs::read_to_string(first_request.state_dir.join(STATE_FILE))?;
            let case = format!("{owner}/{name}, excluded {}", !exclude.is_empty());
            if exclude.is_empty() {
                assert!(
                    asked_about(&fake, owner, name),
                    "{case}: the pre-pass is reached"
                );
                assert!(
                    streams.contains(&stream_id(&excluded)),
                    "{case}: {streams:?}"
                );
            } else {
                assert_eq!(streams, BTreeSet::from([stream_id(&kept)]), "{case}");
                assert!(
                    !asked_about(&fake, owner, name),
                    "{case}: {:?}",
                    fake.graphql_log
                );
                assert!(!read_by_rest, "{case}: {:?}", fake.get_log.borrow());
                assert!(
                    pointers(&second).is_empty(),
                    "{case}: {:?}",
                    pointers(&second)
                );
                assert!(
                    !settled.contains(&stream_id(&excluded)),
                    "{case}: the state names it: {settled}"
                );
            }
        }
    }
    Ok(())
}

/// A repository excluded by id is logged by its stream at each run. When its current List-ID,
/// which follows its name, is not one `CTX_GMAIL_EXCLUDE_LIST_IDS` names, so that after a rename
/// its notification mail would be stored, the run's warning gives only its id, and its detail,
/// which only the job log carries, names it, its current name and that List-ID: a warning's own
/// words reach the window's manifest, which the ingest reads, and the List-ID holds the name.
/// Control: with its current List-ID named, in any case, neither warns; the drop is still logged.
#[test]
fn a_repository_excluded_by_id_under_a_new_name_is_warned_of() -> Result<()> {
    for (declared, warned) in [
        ("private.example-org.github.com", true),
        (
            "Private-Renamed.Example-Org.github.com,other.example-org.github.com",
            false,
        ),
    ] {
        let (fake, excluded, kept) = installation("example-org", "private-renamed");
        let cursors = BTreeMap::from([
            (stream_id(&excluded), CURSOR.to_owned()),
            (stream_id(&kept), CURSOR.to_owned()),
        ]);
        let config = GithubConfig {
            exclude_repository_ids: vec![EXCLUDED_ID],
            ..config(vec![1], 600, 2000)
        };
        crate::source::content_net::tests::take_logged();
        let outcome = run_declaring(&fake, &request(cursors)?, &config, Some(declared))?;
        assert!(outcome.error.is_none(), "{:?}", outcome.error);
        let warnings = outcome
            .warnings
            .iter()
            .map(|warning| warning.message.as_str())
            .collect::<Vec<_>>();
        assert!(
            warnings
                .iter()
                .all(|warning| !warning.contains("private-renamed")),
            "{declared}: a warning names the repository: {warnings:?}"
        );
        let by_id = warnings
            .iter()
            .filter(|warning| warning.contains(&format!("repository {EXCLUDED_ID}")))
            .count();
        assert_eq!(by_id, usize::from(warned), "{declared}: {warnings:?}");
        let logged = crate::source::content_net::tests::take_logged();
        assert_eq!(
            logged,
            [format!(
                r#"{{"event":"withheld","reason":"private-repository-id","pointer":"{}"}}"#,
                stream_id(&excluded)
            )]
        );
        let named = outcome
            .warnings
            .iter()
            .filter_map(|warning| warning.detail.as_deref())
            .filter(|detail| {
                detail.contains(&format!("repository {EXCLUDED_ID}"))
                    && detail.contains("example-org/private-renamed")
                    && detail.contains("private-renamed.example-org.github.com")
            })
            .count();
        assert_eq!(
            named,
            usize::from(warned),
            "{declared}: {:?}",
            outcome.warnings
        );
    }
    Ok(())
}

/// `CTX_GITHUB_EXCLUDE_REPOSITORY_IDS` adds ids to the configuration's, so neither list takes a
/// repository off the other, and an entry that is no id is an error, so a run never reads what
/// a mistyped setting meant to exclude.
#[test]
fn the_environment_adds_repository_ids_to_the_configurations() -> Result<()> {
    let configured = GithubConfig {
        exclude_repository_ids: vec![EXCLUDED_ID],
        ..config(vec![1], 600, 2000)
    };
    assert_eq!(
        excluded_repositories(&configured, Some(" 9000000003 ,, 9000000001"))?,
        BTreeSet::from([EXCLUDED_ID, 9_000_000_003])
    );
    assert_eq!(
        excluded_repositories(&configured, None)?,
        BTreeSet::from([EXCLUDED_ID])
    );
    assert_eq!(
        excluded_repositories(&config(vec![1], 600, 2000), Some(""))?,
        BTreeSet::new()
    );
    let error = excluded_repositories(&configured, Some("9000000003,example-org/private"))
        .err()
        .context("a name in place of an id was taken")?;
    assert!(
        format!("{error:#}").contains("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS"),
        "{error:#}"
    );
    Ok(())
}
