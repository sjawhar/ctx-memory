//! The GitHub requests one run sends, per installation, on four paths of a public repository
//! that `public_repositories` names: (a) one the run owes a pre-pass query, (b) one it owes
//! none, (c) one the query answers in part or leaves out, and (d) one beside the person's item
//! in an outside repository. Installation 1 reads the public and outside repositories, and
//! installation 2 lists a repository of its own. Each row is printed, then checked against the
//! counts the source sent before the pre-pass resolved public repositories ([`BEFORE`]), and on
//! (a) and (d) against the one `GET /repos` the pre-pass saves.

use super::super::outside::{events_url, search_url};
use super::fixtures::*;

const PUBLIC: &str = "example-upstream/shared";
const OUTSIDE: &str = "example-outside/tasks";
const OUTSIDE_ID: u64 = 7001;
const PERSON: &str = "example-person";
/// Where a first run's lists start: [`WINDOW_END`] less the request's 24 hours of backfill.
const START: &str = "2026-10-26T00:00:00Z";
/// Where the next run's lists start: the first run's mark, [`WINDOW_END`], less six hours.
const OVERLAPPED: &str = "2026-10-26T18:00:00Z";

/// What one installation's token sent in one run.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Sent {
    /// `GET /repos/{owner}/{repo}` of a repository `public_repositories` names.
    public_repos: usize,
    /// `GET /repos/{owner}/{repo}` of an outside repository.
    outside_repos: usize,
    /// Every other REST request.
    rest_other: usize,
    /// Pre-pass queries, each charged 1 point (a query of at most 50 repositories, each asked
    /// for the first node of two connections).
    prepass: usize,
    /// Fact queries.
    facts: usize,
}

impl Sent {
    /// REST requests, each charged to the installation's `core` limit: no request here is
    /// conditional, so none is a free `304`.
    const fn rest(&self) -> usize {
        self.public_repos + self.outside_repos + self.rest_other
    }

    /// GraphQL points: 1 a pre-pass query, and 1 a fact query.
    const fn points(&self) -> usize {
        self.prepass + self.facts
    }

    /// Every request, REST and GraphQL.
    const fn total(&self) -> usize {
        self.rest() + self.prepass + self.facts
    }
}

/// What each path sent before the change, by installation: public `GET /repos`, outside
/// `GET /repos`, other REST (the installation's repository listing among them), pre-pass
/// queries, fact queries. Measured with this file on the source before the change (0a14277d),
/// where only the check that (a) and (d) send no public `GET /repos` fails.
const BEFORE: &[(&str, u64, [usize; 5])] = &[
    ("a", 1, [1, 0, 1, 1, 0]),
    ("a", 2, [0, 0, 3, 0, 0]),
    ("b cold", 1, [1, 0, 2, 0, 0]),
    ("b cold", 2, [0, 0, 3, 0, 0]),
    ("b unsettled", 1, [1, 0, 3, 0, 0]),
    ("b unsettled", 2, [0, 0, 3, 0, 0]),
    ("c partial", 1, [1, 0, 1, 1, 0]),
    ("c partial", 2, [0, 0, 3, 0, 0]),
    ("c left out", 1, [1, 0, 3, 1, 0]),
    ("c left out", 2, [0, 0, 3, 0, 0]),
    ("d", 1, [1, 1, 7, 1, 0]),
    ("d", 2, [0, 0, 2, 0, 0]),
];

fn public() -> Repo {
    repo("example-upstream", "shared")
}

fn installed() -> Repo {
    Repo {
        id: 9001,
        ..repo("example-org", "installed")
    }
}

fn outside() -> Repo {
    Repo {
        id: OUTSIDE_ID,
        ..repo("example-outside", "tasks")
    }
}

/// Installation 1 lists nothing and installation 2 lists [`installed`]; GitHub answers
/// `GET /repos` of [`PUBLIC`] (id 5001) and of [`OUTSIDE`], and both are quiet.
fn github() -> FakeGithub {
    let mut fake = public_github(&[&public()]);
    fake.repos.insert(2, vec![installed()]);
    fake.public.insert(
        OUTSIDE.to_owned(),
        (
            200,
            json!({"id": OUTSIDE_ID, "full_name": OUTSIDE, "private": false}),
        ),
    );
    for subject in [public(), installed()] {
        quiet(&fake, &subject);
        fake.changed(&subject, "2026-09-01T00:00:00Z");
    }
    fake
}

/// Installations 1 and 2 reading [`PUBLIC`], and with `outside`, the person's items outside.
fn setting(outside: bool) -> Result<GithubConfig> {
    let mut configured = reading_public(config(vec![1, 2], 600, 2000), &[&public()])?;
    if outside {
        configured.person_login = Some(PERSON.to_owned());
        configured.outside_items = parse_config(&json!({"installations": [1],
            "person_login": PERSON, "outside_items": {}}))?
        .outside_items;
    }
    Ok(configured)
}

/// GitHub's pre-pass answers [`PUBLIC`] as `GET /repos` does, or without `isPrivate` when
/// `partial`.
fn identify(fake: &FakeGithub, partial: bool) {
    fake.identify(PUBLIC, PUBLIC, 5001, false);
    if partial {
        if let Some(fields) = fake
            .identities
            .borrow_mut()
            .get_mut(PUBLIC)
            .and_then(Value::as_object_mut)
        {
            fields.remove("isPrivate");
        }
    }
}

/// Search answers `items` for the person's issues (or pull requests, `pulls`) since `from`.
fn searched(fake: &FakeGithub, pulls: bool, from: &str, items: Vec<Value>) -> Result<()> {
    let url = search_url(&api_base(), PERSON, pulls, at(from)?, None, &[]);
    let total = u64::try_from(items.len()).ok();
    fake.page(
        &url,
        Page {
            items,
            total,
            ..Page::default()
        },
    );
    Ok(())
}

/// The person's pull request 12 in [`OUTSIDE`], as search answers it, changed at `updated`.
fn found(updated: &str) -> Value {
    json!({
        "id": 900_012,
        "number": 12,
        "title": "Item 12",
        "body": "the item body",
        "user": {"login": PERSON, "id": 9, "type": "User"},
        "state": "open",
        "assignees": [],
        "updated_at": updated,
        "html_url": format!("https://github.com/{OUTSIDE}/issues/12"),
        "repository_url": format!("{}/repos/{OUTSIDE}", api_base()),
        "pull_request": {"url": format!("{}/repos/{OUTSIDE}/pulls/12", api_base())},
    })
}

fn forget(fake: &FakeGithub) {
    fake.public_reads.borrow_mut().clear();
    fake.reads.borrow_mut().clear();
    fake.installations_called.borrow_mut().clear();
    fake.get_log.borrow_mut().clear();
    fake.graphql_log.borrow_mut().clear();
    fake.graphql_by.borrow_mut().clear();
}

/// What each installation's token sent since the fake last forgot.
fn sent(fake: &FakeGithub) -> BTreeMap<u64, Sent> {
    let mut by: BTreeMap<u64, Sent> = [1, 2].into_iter().map(|id| (id, Sent::default())).collect();
    for (installation, name) in fake.public_reads.borrow().iter() {
        let counts = by.entry(*installation).or_default();
        if name.eq_ignore_ascii_case(PUBLIC) {
            counts.public_repos += 1;
        } else {
            counts.outside_repos += 1;
        }
    }
    for (installation, _) in fake.reads.borrow().iter() {
        by.entry(*installation).or_default().rest_other += 1;
    }
    for installation in fake.installations_called.borrow().iter() {
        by.entry(*installation).or_default().rest_other += 1;
    }
    for (installation, request) in fake
        .graphql_by
        .borrow()
        .iter()
        .zip(fake.graphql_log.borrow().iter())
    {
        let counts = by.entry(*installation).or_default();
        if is_fact_query(request) {
            counts.facts += 1;
        } else {
            counts.prepass += 1;
        }
    }
    by
}

/// A first run whose cursors name [`PUBLIC`] and [`installed`], which settles both streams, and
/// the request of the run after it.
fn settled(fake: &FakeGithub, configured: &GithubConfig) -> Result<TestRequest> {
    let first_request = request(BTreeMap::from([
        (stream_id(&public()), CURSOR.to_owned()),
        (stream_id(&installed()), CURSOR.to_owned()),
    ]))?;
    let first = run(fake, &first_request, configured)?;
    assert!(first.error.is_none(), "{:?}", first.error);
    next_request(&first_request, &first)
}

/// Runs `request` and returns what each installation sent.
fn measure(
    fake: &FakeGithub,
    request: &TestRequest,
    configured: &GithubConfig,
) -> Result<BTreeMap<u64, Sent>> {
    forget(fake);
    let outcome = run(fake, request, configured)?;
    assert!(outcome.error.is_none(), "{:?}", outcome.error);
    Ok(sent(fake))
}

fn path_a() -> Result<BTreeMap<u64, Sent>> {
    let fake = github();
    let configured = setting(false)?;
    let next = settled(&fake, &configured)?;
    identify(&fake, false);
    measure(&fake, &next, &configured)
}

fn path_b(cursor: bool) -> Result<BTreeMap<u64, Sent>> {
    let fake = github();
    identify(&fake, false);
    let mut cursors = BTreeMap::from([(stream_id(&installed()), CURSOR.to_owned())]);
    if cursor {
        cursors.insert(stream_id(&public()), CURSOR.to_owned());
    }
    measure(&fake, &request(cursors)?, &setting(false)?)
}

fn path_c(left_out: bool) -> Result<BTreeMap<u64, Sent>> {
    let fake = github();
    let configured = setting(false)?;
    let next = settled(&fake, &configured)?;
    if left_out {
        fake.activity.borrow_mut().remove(PUBLIC);
    } else {
        identify(&fake, true);
    }
    measure(&fake, &next, &configured)
}

fn path_d() -> Result<BTreeMap<u64, Sent>> {
    let fake = github();
    let configured = setting(true)?;
    searched(&fake, false, START, Vec::new())?;
    searched(&fake, true, START, Vec::new())?;
    fake.page(&events_url(&api_base(), PERSON), page(Vec::new()));
    let next = settled(&fake, &configured)?;
    searched(&fake, false, OVERLAPPED, Vec::new())?;
    searched(&fake, true, OVERLAPPED, vec![found("2026-10-27T00:05:00Z")])?;
    let base = api_base();
    fake.page(&issue_comments_url(&base, &outside(), 12), page(Vec::new()));
    fake.page(&pull_reviews_url(&base, &outside(), 12), page(Vec::new()));
    fake.page(
        &pull_review_comments_url(&base, &outside(), 12),
        page(Vec::new()),
    );
    identify(&fake, false);
    measure(&fake, &next, &configured)
}

#[test]
fn requests_per_path_and_installation_stay_within_the_source_before() -> Result<()> {
    let rows = [
        ("a", path_a()?),
        ("b cold", path_b(false)?),
        ("b unsettled", path_b(true)?),
        ("c partial", path_c(false)?),
        ("c left out", path_c(true)?),
        ("d", path_d()?),
    ];
    println!("path | installation | GET /repos public | GET /repos outside | other REST | pre-pass queries | fact queries | REST charged | GraphQL points | total");
    for (path, by) in &rows {
        for (installation, counts) in by {
            println!(
                "{path} | {installation} | {} | {} | {} | {} | {} | {} | {} | {}",
                counts.public_repos,
                counts.outside_repos,
                counts.rest_other,
                counts.prepass,
                counts.facts,
                counts.rest(),
                counts.points(),
                counts.total()
            );
        }
    }
    for (path, by) in &rows {
        for (installation, counts) in by {
            let [public_repos, outside_repos, rest_other, prepass, facts] = BEFORE
                .iter()
                .find(|(named, id, _)| named == path && id == installation)
                .map(|(_, _, before)| *before)
                .with_context(|| {
                    format!("no count before for {path}, installation {installation}")
                })?;
            let before = Sent {
                public_repos,
                outside_repos,
                rest_other,
                prepass,
                facts,
            };
            assert!(
                counts.rest() <= before.rest(),
                "{path} {installation}: {counts:?} > {before:?}"
            );
            assert!(
                counts.points() <= before.points(),
                "{path} {installation}: {counts:?} > {before:?}"
            );
            assert!(
                counts.total() <= before.total(),
                "{path} {installation}: {counts:?} > {before:?}"
            );
            assert_eq!(
                counts.outside_repos, before.outside_repos,
                "{path} {installation}"
            );
        }
    }
    for saving in ["a", "d"] {
        let (_, by) = rows
            .iter()
            .find(|(path, _)| *path == saving)
            .context("a path that saves a request")?;
        let first = by.get(&1).context("installation 1's counts")?;
        assert_eq!(first.public_repos, 0, "{saving}: {first:?}");
    }
    Ok(())
}
