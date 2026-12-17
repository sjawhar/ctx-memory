//! `ctx fetch --seed-open-requests`: the open review requests to the person that it puts on
//! the watch list, the repositories it refuses, and what a spent limit leaves for the next run.

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use super::super::fixtures::{
    ctx_fetch_in, ctx_fetch_until, ctx_fetch_with, fetched_window, scratch, FETCH_WINDOW_END,
};
use super::{
    actor, asked, asked_of, fact_pull, printed, public_repository, requested, ruled, stderr,
    to_person, watched, Github, PERSON, PUBLIC,
};

/// An open request with no recent activity, in no stored window, is seeded from the pull
/// requests listing, read through the first installation's token, and becomes an item; a
/// request to another person and one to a team are not seeded.
#[test]
fn seed_open_requests_watches_the_persons_open_requests() -> Result<()> {
    let mut github = Github::new();
    github.rest(
        &format!("/repos/{PUBLIC}"),
        200,
        public_repository(PUBLIC, 2002),
    );
    github.rest(&format!("/repos/{PUBLIC}/issues"), 200, json!([]));
    let open = |number: u64, people: &[&str], teams: &[&str]| {
        json!({"number": number, "state": "open", "updated_at": "2026-09-01T00:00:00Z",
            "requested_reviewers": people.iter().map(|login| json!({"login": login, "type": "User"})).collect::<Vec<_>>(),
            "requested_teams": teams.iter().map(|slug| json!({"slug": slug})).collect::<Vec<_>>()})
    };
    github.rest(
        &format!("/repos/{PUBLIC}/pulls"),
        200,
        json!([
            open(40, &[PERSON], &[]),
            open(41, &["someone-else"], &[]),
            open(42, &[], &["research"])
        ]),
    );
    github.items.insert(
        format!("{PUBLIC}#40"),
        fact_pull(
            40,
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
    );
    let (api, served) = github.serve()?;
    let root = scratch("seed-open-requests")?;
    let output = ctx_fetch_with(
        api,
        &root,
        &ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n")),
        &["--seed-open-requests", PUBLIC],
    )?;
    let log = stderr(&output);
    let outcome = (|| {
        let (pointers, _) = fetched_window(&root)?;
        Ok::<_, anyhow::Error>((pointers, watched(&root)?))
    })();
    assert!(output.status.success(), "{}", printed(&output));
    let (pointers, watched) = outcome?;

    assert!(
        log.contains(&format!(
            "ctx fetch: watch: seeded 1 open review request(s) of {PUBLIC}"
        )),
        "{log}"
    );
    assert_eq!(watched.get(&format!("github:{PUBLIC}")), Some(&vec![40]));
    assert!(
        pointers.contains(&format!(
            "github:{PUBLIC}#40/review-request/{}",
            requested()?
        )),
        "{pointers:?}"
    );
    let listings = asked_of(&served, &format!("/repos/{PUBLIC}/pulls"))?;
    assert_eq!(listings.len(), 1, "{listings:?}");
    assert!(
        listings
            .iter()
            .all(|(target, token)| target.contains("state=open") && token == "ghs_1000002"),
        "{listings:?}"
    );
    let asked = served
        .lock()
        .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
        .requests
        .iter()
        .filter(|request| request.path == "/graphql")
        .map(|request| serde_json::from_str::<Value>(&request.body))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|request| request.pointer("/variables/o") == Some(&json!("example-upstream")))
        .collect::<Vec<_>>();
    assert!(!asked.is_empty(), "the seeded item's facts are read");
    for request in &asked {
        assert_eq!(
            request.pointer("/variables/i0"),
            Some(&json!(40)),
            "{request}"
        );
        assert_eq!(request.pointer("/variables/i1"), None, "{request}");
    }
    Ok(())
}
/// requests to the person are seeded.
#[test]
fn a_seed_never_watches_an_item_the_deployment_excludes() -> Result<()> {
    for (label, pattern, expected) in [
        ("none", None, vec![40, 43]),
        (
            "item-and-facts",
            Some("github:example-upstream/tasks#43*"),
            vec![40],
        ),
        (
            "item-alone",
            Some("github:example-upstream/tasks#43"),
            vec![40, 43],
        ),
    ] {
        let mut github = Github::new();
        github.rest(
            &format!("/repos/{PUBLIC}"),
            200,
            public_repository(PUBLIC, 2002),
        );
        github.rest(&format!("/repos/{PUBLIC}/issues"), 200, json!([]));
        let open = |number: u64| {
            json!({"number": number, "state": "open", "updated_at": "2026-09-01T00:00:00Z",
                "requested_reviewers": [{"login": PERSON, "type": "User"}], "requested_teams": []})
        };
        github.rest(
            &format!("/repos/{PUBLIC}/pulls"),
            200,
            json!([open(40), open(43)]),
        );
        for number in [40, 43] {
            github.items.insert(
                format!("{PUBLIC}#{number}"),
                fact_pull(
                    number,
                    vec![to_person(false)],
                    vec![asked(&actor("User", "ada"))],
                ),
            );
        }
        let (api, _) = github.serve()?;
        let root = scratch(&format!("seed-excluded-{label}"))?;
        let items = root.join("items.txt");
        std::fs::write(&items, format!("github:{PUBLIC}#43\n"))?;
        let items = items.to_string_lossy().into_owned();
        let environment = pattern.map(|pattern| [("CTX_EXCLUDE", pattern)]);
        let output = ctx_fetch_in(
            api,
            &root,
            &ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n")),
            FETCH_WINDOW_END,
            &["--seed-open-requests", PUBLIC, "--watch-items", &items],
            environment
                .as_ref()
                .map_or(&[][..], |environment| &environment[..]),
        )?;
        assert!(output.status.success(), "{}", printed(&output));
        let watched = watched(&root)?;
        assert_eq!(
            watched.get(&format!("github:{PUBLIC}")),
            Some(&expected),
            "{label}: {}",
            stderr(&output)
        );
    }
    Ok(())
}

/// An installed repository's open requests are listed with the token of the installation that
/// lists it, as the fetch reads it.
#[test]
fn seed_open_requests_of_an_installed_repository_reads_with_its_installation() -> Result<()> {
    let mut github = Github::new();
    github.rest(
        "/repos/example-org/second/pulls",
        200,
        json!([{"number": 5, "state": "open", "requested_reviewers": [{"login": PERSON, "type": "User"}],
            "requested_teams": []}]),
    );
    github.items.insert(
        "example-org/second#5".to_owned(),
        fact_pull(
            5,
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
    );
    let (api, served) = github.serve()?;
    let root = scratch("seed-installed")?;
    let output = ctx_fetch_with(
        api,
        &root,
        &ruled(""),
        &["--seed-open-requests", "example-org/second"],
    )?;
    let log = stderr(&output);
    let watched = watched(&root);
    assert!(output.status.success(), "{}", printed(&output));

    assert_eq!(
        watched?.get("github:example-org/second"),
        Some(&vec![5]),
        "{log}"
    );
    let listings = asked_of(&served, "/repos/example-org/second/pulls")?;
    assert_eq!(listings.len(), 1, "{listings:?}");
    assert!(
        listings.iter().all(|(_, token)| token == "ghs_1000003"),
        "{listings:?}"
    );
    Ok(())
}

/// A listed repository that GitHub answers is private, or refuses with `404` or `403`, is not
/// read: the seed warns, seeds nothing and logs its items as unread.
#[test]
fn seed_open_requests_of_an_unreadable_repository_seeds_nothing() -> Result<()> {
    let hidden = "example-upstream/hidden";
    for (label, status, body) in [
        (
            "private",
            200,
            json!({"id": 3003, "name": "hidden", "full_name": hidden, "private": true,
                "default_branch": "main", "owner": {"login": "example-upstream"}}),
        ),
        ("missing", 404, json!({"message": "Not Found"})),
        (
            "refused",
            403,
            json!({"message": "Resource not accessible by integration"}),
        ),
    ] {
        let mut github = Github::new();
        github.rest(&format!("/repos/{hidden}"), status, body);
        let (api, served) = github.serve()?;
        let root = scratch(&format!("seed-unreadable-{label}"))?;
        let output = ctx_fetch_with(
            api,
            &root,
            &ruled(&format!("public_repositories = [\"{hidden}\"]\n")),
            &["--seed-open-requests", hidden],
        )?;
        let log = stderr(&output);
        let watched = watched(&root);

        assert!(output.status.success(), "{label}: {}", printed(&output));
        assert!(
            log.contains(&format!(
                r#"{{"event":"facts-unread","stream":"github:{hidden}","reason":"unreadable-repository","count":null,"retryable":false}}"#
            )),
            "{label}: {log}"
        );
        assert!(
            log.contains("ctx fetch: watch: seeded 0 open review request(s)"),
            "{label}: {log}"
        );
        assert_eq!(watched?.get(&format!("github:{hidden}")), None, "{label}");
        assert_eq!(
            asked_of(&served, &format!("/repos/{hidden}/"))?,
            Vec::new(),
            "{label}"
        );
    }
    Ok(())
}

/// A repository `public_repositories` names and GitHub answers is private is warned of by
/// name, unless the deployment excludes its id: then it is withheld as a listed one is, and
/// neither the window's manifest nor the fetch's answer names it, while the job log does.
/// A repository the source does not read, by an installation or by the key, is refused: its
/// requests would leave the watch list at the end of the same fetch.
#[test]
fn seed_open_requests_refuses_a_repository_the_source_does_not_read() -> Result<()> {
    let (api, served) = Github::new().serve()?;
    let root = scratch("seed-unlisted")?;
    let output = ctx_fetch_with(api, &root, &ruled(""), &["--seed-open-requests", PUBLIC])?;

    assert!(!output.status.success(), "{}", printed(&output));
    assert!(printed(&output).contains(PUBLIC), "{}", printed(&output));
    assert_eq!(asked_of(&served, &format!("/repos/{PUBLIC}"))?, Vec::new());
    Ok(())
}
fn github_for_seed_limits() -> Github {
    let mut github = Github::new();
    github.rest(
        &format!("/repos/{PUBLIC}"),
        200,
        public_repository(PUBLIC, 2002),
    );
    github.rest(&format!("/repos/{PUBLIC}/issues"), 200, json!([]));
    github.rest(
        &format!("/repos/{PUBLIC}/pulls"),
        200,
        json!([{
            "number": 40, "state": "open",
            "requested_reviewers": [{"login": PERSON, "type": "User"}],
            "requested_teams": []
        }]),
    );
    github.items.insert(
        format!("{PUBLIC}#40"),
        fact_pull(
            40,
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
    );
    github
}

#[test]
fn a_stopped_seed_is_retried_next_run_without_moving_cursors() -> Result<()> {
    let (api, served) = github_for_seed_limits().serve()?;
    let root = scratch("stopped-open-seed")?;
    let settings = ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n"));
    let initial = ctx_fetch_until(api, &root, &settings, "2026-10-27T00:00:00Z", &[])?;
    assert!(initial.status.success(), "{}", printed(&initial));
    let cursors_before = std::fs::read(root.join("data/cursors.json"))?;
    {
        let mut github = served.lock().map_err(|_| anyhow!("stand-in poisoned"))?;
        github.requests.clear();
        github
            .limits
            .insert(format!("/repos/{PUBLIC}/pulls"), vec![Some(0), Some(0)]);
    }
    let stopped = ctx_fetch_until(
        api,
        &root,
        &settings,
        "2026-10-27T00:15:00Z",
        &["--seed-open-requests", PUBLIC],
    )?;
    let log = stderr(&stopped);
    assert!(log.contains("stopped by the rate limit"), "{log}");
    assert!(
        !log.contains(&format!("seeded 0 open review request(s) of {PUBLIC}")),
        "{log}"
    );
    // Every stream keeps its cursor. The run could not list the repositories, so it ends each
    // stream its cursors name held, its cursor unchanged, and the fetch notes that window
    // beside it; only the cursors themselves must stay as they were.
    let cursor_values = |bytes: &[u8]| -> Result<Vec<(String, Value)>> {
        let cursors: Value = serde_json::from_slice(bytes)?;
        let streams = cursors
            .pointer("/sources/github")
            .and_then(Value::as_object)
            .context("the GitHub source has cursors")?;
        Ok(streams
            .iter()
            .map(|(stream, entry)| (stream.clone(), entry["cursor"].clone()))
            .collect())
    };
    let cursors_after = std::fs::read(root.join("data/cursors.json"))?;
    assert_eq!(
        cursor_values(&cursors_after)?,
        cursor_values(&cursors_before)?
    );
    assert_eq!(watched(&root)?.get(&format!("github:{PUBLIC}")), None);
    let requests = served
        .lock()
        .map_err(|_| anyhow!("stand-in poisoned"))?
        .requests
        .clone();
    let last_limit = requests
        .iter()
        .rposition(|request| request.path == format!("/repos/{PUBLIC}/pulls"))
        .context("missing seed request")?;
    assert_eq!(
        last_limit + 1,
        requests.len(),
        "requests followed the stopped seed"
    );
    let next = ctx_fetch_until(
        api,
        &root,
        &settings,
        "2026-10-27T00:30:00Z",
        &["--seed-open-requests", PUBLIC],
    )?;
    assert!(next.status.success(), "{}", printed(&next));
    assert!(stderr(&next).contains(&format!("seeded 1 open review request(s) of {PUBLIC}")));
    assert_eq!(
        watched(&root)?.get(&format!("github:{PUBLIC}")),
        Some(&vec![40])
    );
    Ok(())
}

#[test]
fn a_seed_limit_makes_a_later_source_limit_stop_without_another_wait() -> Result<()> {
    for retry_after in [Some(3), None] {
        let mut github = github_for_seed_limits();
        github
            .limits
            .insert(format!("/repos/{PUBLIC}/pulls"), vec![Some(0)]);
        github.limits.insert(
            "/repos/example-org/private/issues".to_owned(),
            vec![retry_after],
        );
        let (api, served) = github.serve()?;
        let root = scratch("seed-then-source-limit")?;
        let output = ctx_fetch_with(
            api,
            &root,
            &ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n")),
            &["--seed-open-requests", PUBLIC],
        )?;
        let log = stderr(&output);
        // The source announces each rate-limit wait before it sleeps it: the seed's 0 s wait
        // is the only one.
        assert_eq!(
            log.matches("the source waits until").count(),
            1,
            "the source waited after the seed limit: {}",
            printed(&output)
        );
        assert!(
            log.contains("(403, retry-after 0 s); the source waits until"),
            "{log}"
        );
        assert!(
            log.contains("GitHub limited the request rate again"),
            "{log}"
        );
        assert_eq!(
            asked_of(&served, "/repos/example-org/private/issues")?.len(),
            1
        );
    }
    Ok(())
}

#[test]
fn a_stopped_seed_sends_nothing_for_later_sources_or_seeds() -> Result<()> {
    let mut github = github_for_seed_limits();
    github
        .limits
        .insert(format!("/repos/{PUBLIC}/pulls"), vec![Some(0), Some(0)]);
    let (api, served) = github.serve()?;
    let root = scratch("stopped-multiple-seeds")?;
    let settings = format!(
        "{}\n[[sources]]\nid = \"github-two\"\nkind = \"github\"\nscheme = \"github2\"\n{}",
        ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n")),
        ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n"))
    );
    let output = ctx_fetch_with(api, &root, &settings, &["--seed-open-requests", PUBLIC])?;
    let log = stderr(&output);
    assert!(log.contains("source github-two:"), "{log}");
    let requests = served
        .lock()
        .map_err(|_| anyhow!("stand-in poisoned"))?
        .requests
        .clone();
    let last_limit = requests
        .iter()
        .rposition(|request| request.path == format!("/repos/{PUBLIC}/pulls"))
        .context("missing seed request")?;
    assert_eq!(
        last_limit + 1,
        requests.len(),
        "a later source or seed sent GitHub requests"
    );
    Ok(())
}
