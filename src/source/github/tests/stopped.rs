//! Which streams end `stopped`: those a run left short of the window end, so the fetch's lag
//! keeps counting from the last window each read to its end.

use super::fixtures::*;
use super::requests::*;

use super::super::seed_watch;

/// The repository ids the run kept in its state, by stream.
fn kept_ids(request: &FetchRequest) -> Result<Value> {
    let state: Value = serde_json::from_str(&std::fs::read_to_string(
        request.state_dir.join(STATE_FILE),
    )?)?;
    Ok(state.get("ids").cloned().unwrap_or(Value::Null))
}

/// A stream the run's budget stopped ends `stopped`, so the fetch counts its lag on; the
/// streams the run read to the window end do not, and neither does the held stream once a run
/// reads it to its end.
#[test]
fn a_stream_the_budget_held_ends_stopped_and_one_read_to_its_end_does_not() -> Result<()> {
    let first_repo = repo("example-org", "first");
    let second_repo = repo("example-org", "second");
    let held_repo = repo("example-org", "held");
    let fake = FakeGithub {
        repos: BTreeMap::from([(
            1,
            vec![first_repo.clone(), second_repo.clone(), held_repo.clone()],
        )]),
        ..FakeGithub::default()
    };
    for subject in [&first_repo, &second_repo, &held_repo] {
        quiet(&fake, subject);
    }
    let cursors = [&first_repo, &second_repo, &held_repo]
        .into_iter()
        .map(|subject| (stream_id(subject), CURSOR.to_owned()))
        .collect();
    let first_request = request(cursors)?;
    let first = run(&fake, &first_request, &config(vec![1], 4, 2000))?;
    let second = run(
        &fake,
        &next_request(&first_request, &first)?,
        &config(vec![1], 4, 2000),
    )?;

    // The control: the budget held the third repository's cursor, and read the other two.
    assert_eq!(
        cursor_of(&first, &stream_id(&held_repo))?.as_deref(),
        Some(CURSOR)
    );
    assert!(stopped_of(&first, &stream_id(&held_repo))?);
    assert!(!stopped_of(&first, &stream_id(&first_repo))?);
    assert!(!stopped_of(&first, &stream_id(&second_repo))?);
    assert!(!stopped_of(&second, &stream_id(&held_repo))?);
    Ok(())
}

/// While GitHub refuses an installation's repository listing, the run cannot tell which of the
/// streams its cursors name are that installation's: each one no listing reached is declared,
/// ends `ok` with its cursor unchanged and `stopped`, so the fetch's lag keeps counting from the
/// last window it read to its end instead of dropping it and starting again at 0. Two
/// installations, the second refused in the second and third runs.
#[test]
fn a_repository_of_a_refused_installation_stays_behind_until_its_listing_returns() -> Result<()> {
    let first = repo("example-org", "first");
    let refused = repo("example-org", "refused");
    let repos = BTreeMap::from([(1, vec![first.clone()]), (2, vec![refused.clone()])]);
    let listed = FakeGithub {
        repos: repos.clone(),
        ..FakeGithub::default()
    };
    let throttled = FakeGithub {
        repos,
        throttled: BTreeSet::from([2]),
        ..FakeGithub::default()
    };
    for fake in [&listed, &throttled] {
        quiet(fake, &first);
        quiet(fake, &refused);
    }
    for since in [LATER_END, "2026-10-27T01:15:00Z"] {
        throttled.page(&issues_url(&api_base(), &first, since), page(Vec::new()));
    }
    let config = config(vec![1, 2], 600, 2000);
    let cursors = [&first, &refused]
        .into_iter()
        .map(|subject| (stream_id(subject), CURSOR.to_owned()))
        .collect();
    let mut lags = crate::lag::Lags::default();

    let read_request = request(cursors)?;
    let read = run(&listed, &read_request, &config)?;
    let held_cursor = cursor_of(&read, &stream_id(&refused))?;
    lags.note("github", &read.streams, read_request.window_end);
    let mut refused_request = next_request(&read_request, &read)?;
    let mut behind = Vec::new();
    for _ in 0..2 {
        let outcome = run(&throttled, &refused_request, &config)?;
        assert_eq!(cursor_of(&outcome, &stream_id(&refused))?, held_cursor);
        assert!(stopped_of(&outcome, &stream_id(&refused))?);
        assert!(!stopped_of(&outcome, &stream_id(&first))?);
        behind.push(lags.note("github", &outcome.streams, refused_request.window_end));
        refused_request = next_request(&refused_request, &outcome)?;
        refused_request.window_end = at("2026-10-27T01:15:00Z")?;
    }

    let lag = |seconds| {
        Some(crate::lag::Lag {
            stream: stream_id(&refused),
            seconds,
        })
    };
    assert_eq!(behind, [lag(900), lag(4_500)]);
    Ok(())
}

/// A repository the deployment excludes by id is never declared, even while its installation's
/// listing is refused and an old cursor still names it: its name reaches no stream, warning or
/// record of the run, so neither the window's manifest nor the fetch's lag line holds it. Nor is
/// a stream whose id no earlier listing recorded. The repository `excluded` was read before the
/// deployment excluded it; `unknown` is a cursor no listing ever named.
#[test]
fn a_refused_installation_never_declares_a_repository_the_deployment_excludes() -> Result<()> {
    let first = Repo {
        id: 1,
        ..repo("example-org", "first")
    };
    let kept = Repo {
        id: 2,
        ..repo("example-org", "kept")
    };
    let excluded = Repo {
        id: 3,
        ..repo("example-org", "excluded-secret")
    };
    let repos = BTreeMap::from([
        (1, vec![first.clone()]),
        (2, vec![kept.clone(), excluded.clone()]),
    ]);
    let listed = FakeGithub {
        repos: repos.clone(),
        ..FakeGithub::default()
    };
    let throttled = FakeGithub {
        repos,
        throttled: BTreeSet::from([2]),
        ..FakeGithub::default()
    };
    for fake in [&listed, &throttled] {
        for subject in [&first, &kept, &excluded] {
            quiet(fake, subject);
        }
    }
    let cursors = [&first, &kept, &excluded]
        .into_iter()
        .map(|subject| (stream_id(subject), CURSOR.to_owned()))
        .collect();
    let read_request = request(cursors)?;
    let read = run(&listed, &read_request, &config(vec![1, 2], 600, 2000))?;
    let mut refused_request = next_request(&read_request, &read)?;
    refused_request
        .cursors
        .insert("github:example-org/unknown".to_owned(), CURSOR.to_owned());
    let mut excluding = config(vec![1, 2], 600, 2000);
    excluding.exclude_repository_ids = vec![3];
    let refused = run(&throttled, &refused_request, &excluding)?;

    assert_eq!(
        refused
            .streams
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>(),
        ["github:example-org/first", "github:example-org/kept"]
    );
    assert!(stopped_of(&refused, &stream_id(&kept))?);
    let written = serde_json::to_string(&refused)?;
    assert!(!written.contains("excluded-secret"), "{written}");
    let mut lags = crate::lag::Lags::default();
    lags.note("github", &read.streams, read_request.window_end);
    let behind = lags.note("github", &refused.streams, refused_request.window_end);
    assert_eq!(
        behind.map(|lag| lag.stream),
        Some(stream_id(&kept)),
        "the lag line names the held repository, not the excluded one"
    );
    let ids = kept_ids(&refused_request)?;
    assert_eq!(
        ids.pointer("/github:example-org~1kept"),
        Some(&json!(2)),
        "{ids}"
    );
    assert!(!ids.to_string().contains("excluded-secret"), "{ids}");
    Ok(())
}

/// A run whose every listing GitHub refused, with no repository id recorded, can name none of
/// its streams: its hello says they are unlisted, so the fetch keeps counting their lag, and the
/// run fails nothing. Controls: a run that lists one installation names that one's streams, and
/// a refused run that knows a repository's id names that repository.
#[test]
fn a_run_that_can_list_no_repository_says_its_streams_are_unlisted() -> Result<()> {
    let first = Repo {
        id: 1,
        ..repo("example-org", "first")
    };
    let second = Repo {
        id: 2,
        ..repo("example-org", "second")
    };
    let repos = BTreeMap::from([(1, vec![first.clone()]), (2, vec![second.clone()])]);
    let every = FakeGithub {
        repos: repos.clone(),
        throttled: BTreeSet::from([1, 2]),
        ..FakeGithub::default()
    };
    let one = FakeGithub {
        repos,
        throttled: BTreeSet::from([2]),
        ..FakeGithub::default()
    };
    for fake in [&every, &one] {
        quiet(fake, &first);
        quiet(fake, &second);
    }
    let request = request(
        [&first, &second]
            .into_iter()
            .map(|subject| (stream_id(subject), CURSOR.to_owned()))
            .collect(),
    )?;
    let config = config(vec![1, 2], 600, 2000);
    let refused = run(&every, &request, &config)?;
    let partly = run(&one, &request, &config)?;
    let known = run(&every, &next_request(&request, &partly)?, &config)?;

    assert!(refused.unlisted);
    assert!(refused.streams.is_empty());
    assert!(!refused.has_errors(), "{:?}", refused.error);
    assert!(!partly.unlisted);
    assert_eq!(
        partly.streams.keys().collect::<Vec<_>>(),
        [&stream_id(&first)]
    );
    assert!(!known.unlisted);
    assert_eq!(
        known.streams.keys().collect::<Vec<_>>(),
        [&stream_id(&first)]
    );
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

/// A stream the pre-pass found unchanged, read while the watch list cannot be read, reads none
/// of its watched items: it ends `stopped`, as the same stream read through REST does.
#[test]
fn an_unchanged_stream_while_the_watch_list_is_unreadable_ends_stopped() -> Result<()> {
    let fake = fake();
    feed(&fake, Vec::new());
    fake.page(&head_url(&api_base(), &tasks()), page(Vec::new()));
    fake.changed(&tasks(), UPDATED);
    let first_request = first_request()?;
    let first = run(&fake, &first_request, &ruled(60))?;
    assert!(!stopped_of(&first, &stream_id(&tasks()))?);
    std::fs::write(first_request.state_dir.join("watch.json"), b"{unreadable")?;
    fake.get_log.borrow_mut().clear();
    let second = run(&fake, &next_request(&first_request, &first)?, &ruled(60))?;

    assert!(
        !fake
            .get_log
            .borrow()
            .iter()
            .any(|url| url.contains("/issues?")),
        "the stream was read as changed: {:?}",
        fake.get_log.borrow()
    );
    assert!(
        second
            .warnings
            .iter()
            .any(|warning| warning.message.contains("reason=unread-watch-list")),
        "{:?}",
        second.warnings
    );
    assert!(stopped_of(&second, &stream_id(&tasks()))?);
    Ok(())
}

/// The state keeps the id of only the repositories the latest listing named: one the app has
/// left is forgotten once every listing answers, so a later refused listing does not declare it.
#[test]
fn the_state_forgets_the_id_of_a_repository_the_app_left() -> Result<()> {
    let stays = Repo {
        id: 1,
        ..repo("example-org", "stays")
    };
    let gone = Repo {
        id: 2,
        ..repo("example-org", "gone")
    };
    let both = FakeGithub {
        repos: BTreeMap::from([(1, vec![stays.clone(), gone.clone()])]),
        ..FakeGithub::default()
    };
    let one = FakeGithub {
        repos: BTreeMap::from([(1, vec![stays.clone()])]),
        ..FakeGithub::default()
    };
    for fake in [&both, &one] {
        quiet(fake, &stays);
        quiet(fake, &gone);
    }
    let first_request = request(
        [&stays, &gone]
            .into_iter()
            .map(|subject| (stream_id(subject), CURSOR.to_owned()))
            .collect(),
    )?;
    let first = run(&both, &first_request, &config(vec![1], 600, 2000))?;
    let before = kept_ids(&first_request)?;
    run(
        &one,
        &next_request(&first_request, &first)?,
        &config(vec![1], 600, 2000),
    )?;
    let after = kept_ids(&first_request)?;

    assert_eq!(
        before,
        json!({"github:example-org/gone": 2, "github:example-org/stays": 1})
    );
    assert_eq!(after, json!({"github:example-org/stays": 1}));
    Ok(())
}
