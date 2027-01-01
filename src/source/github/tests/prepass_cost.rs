//! The GitHub requests one run sends, per installation, on five paths of a public repository
//! that `public_repositories` names: (a) one the run owes a pre-pass query, (b) one it owes
//! none, (c) one the query answers in part or leaves out, (d) one beside the person's item in an
//! outside repository, and (e) path (a) when GitHub does not answer the pre-pass query's sends:
//! lost answers, a refused token, rate limits. Installation 1 reads the public and outside
//! repositories, and installation 2 lists a repository of its own. Each row is printed, then
//! checked against the counts the source sent before the pre-pass resolved public repositories
//! ([`BEFORE`]), with the sends [`MORE`] names, and on (a) and (d) against the one `GET /repos`
//! the pre-pass saves.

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
    /// Pre-pass query sends, answered or not: GitHub charges 1 point for a query of at most 50
    /// repositories, each asked for the first node of two connections, that it runs.
    prepass: usize,
    /// Pre-pass query sends GitHub answered: each ran, and was charged. A refused send did not
    /// run; one whose answer was lost may have.
    answered: usize,
    /// Fact queries.
    facts: usize,
}

impl Sent {
    /// REST requests, each charged to the installation's `core` limit: no request here is
    /// conditional, so none is a free `304`.
    const fn rest(&self) -> usize {
        self.public_repos + self.outside_repos + self.rest_other
    }

    /// GraphQL sends, answered or not.
    const fn graphql(&self) -> usize {
        self.prepass + self.facts
    }

    /// GraphQL points of the queries GitHub answered: 1 a pre-pass query, and 1 a fact query.
    const fn points(&self) -> usize {
        self.answered + self.facts
    }

    /// Every request sent, REST and GraphQL.
    const fn total(&self) -> usize {
        self.rest() + self.graphql()
    }
}

/// What each path sent before the change, by installation: public `GET /repos`, outside
/// `GET /repos`, other REST (the installation's repository listing among them), pre-pass query
/// sends, of them those GitHub answered, fact queries. Measured with this file on main before
/// the change (0ba32c49; the rows of (a) to (d) are the same on 0a14277d), where the checks of
/// the paths that save a request or take more sends fail.
const BEFORE: &[(&str, u64, [usize; 6])] = &[
    ("a", 1, [1, 0, 1, 1, 1, 0]),
    ("a", 2, [0, 0, 3, 0, 0, 0]),
    ("b cold", 1, [1, 0, 2, 0, 0, 0]),
    ("b cold", 2, [0, 0, 3, 0, 0, 0]),
    ("b unsettled", 1, [1, 0, 3, 0, 0, 0]),
    ("b unsettled", 2, [0, 0, 3, 0, 0, 0]),
    ("c partial", 1, [1, 0, 1, 1, 1, 0]),
    ("c partial", 2, [0, 0, 3, 0, 0, 0]),
    ("c left out", 1, [1, 0, 3, 1, 1, 0]),
    ("c left out", 2, [0, 0, 3, 0, 0, 0]),
    ("d", 1, [1, 1, 7, 1, 1, 0]),
    ("d", 2, [0, 0, 2, 0, 0, 0]),
    ("e lost once", 1, [1, 0, 1, 2, 1, 0]),
    ("e lost once", 2, [0, 0, 3, 0, 0, 0]),
    ("e lost twice", 1, [1, 0, 1, 3, 1, 0]),
    ("e lost twice", 2, [0, 0, 3, 0, 0, 0]),
    ("e lost three times", 1, [1, 0, 3, 3, 0, 0]),
    ("e lost three times", 2, [0, 0, 3, 0, 0, 0]),
    ("e lost always", 1, [1, 0, 3, 3, 0, 0]),
    ("e lost always", 2, [0, 0, 3, 0, 0, 0]),
    ("e refused token", 1, [1, 0, 1, 2, 1, 0]),
    ("e refused token", 2, [0, 0, 3, 0, 0, 0]),
    ("e refused until read", 1, [1, 0, 1, 2, 1, 0]),
    ("e refused until read", 2, [0, 0, 3, 0, 0, 0]),
    ("e limit once", 1, [1, 0, 1, 2, 1, 0]),
    ("e limit once", 2, [0, 0, 3, 0, 0, 0]),
    ("e limit twice", 1, [1, 0, 1, 2, 0, 0]),
    ("e limit twice", 2, [0, 0, 1, 0, 0, 0]),
    ("e limit, lost always", 1, [1, 0, 3, 4, 0, 0]),
    ("e limit, lost always", 2, [0, 0, 3, 0, 0, 0]),
    ("e limit, refused token", 1, [1, 0, 1, 3, 1, 0]),
    ("e limit, refused token", 2, [0, 0, 3, 0, 0, 0]),
    ("e most", 1, [1, 0, 3, 5, 0, 0]),
    ("e most", 2, [0, 0, 3, 0, 0, 0]),
];

/// The GraphQL sends more than [`BEFORE`] that a path of (e) takes with the first installation's
/// token, where the query before the hello got no answer and the run fell back to the path before
/// the change. Each is at most the query before the hello's own sends, since its tries are its
/// own. Every answer lost: its three tries more ("e lost always", and "e limit, lost always",
/// after the rate limit it waits out, the run's one wait as before the change). Three lost
/// answers, then the query after the hello answered: one send more, as the run before the change
/// sent three ("e lost three times", where the run reads no REST listing). A token GitHub refuses
/// until the token secret is read again: refused once more ("e refused until read"). Two lost
/// answers and a refused token (3 sends) before the most one query after the hello takes ("e
/// most"). Every other path and installation sends no more than before.
const MORE: &[(&str, usize)] = &[
    ("e lost three times", 1),
    ("e lost always", 3),
    ("e limit, lost always", 3),
    ("e refused until read", 1),
    ("e most", 3),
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
    fake.prepass_answered_by.borrow_mut().clear();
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
    for installation in fake.prepass_answered_by.borrow().iter() {
        by.entry(*installation).or_default().answered += 1;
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

/// Path (a), GitHub answering the measured run's pre-pass query sends as `script` says before
/// it answers them, and when `until_read`, refusing each with a 401 until the token secret is
/// read again.
fn path_e(script: &[Scripted], until_read: bool) -> Result<BTreeMap<u64, Sent>> {
    let fake = github();
    let configured = setting(false)?;
    let next = settled(&fake, &configured)?;
    identify(&fake, false);
    fake.prepass_script
        .borrow_mut()
        .extend(script.iter().copied());
    if until_read {
        *fake.prepass_refused_until_read.borrow_mut() = Some(fake.tokens_read_at.borrow().len());
    }
    measure(&fake, &next, &configured)
}

/// Prints what each installation sent on `path` as the table's rows, as soon as it is measured,
/// and returns it.
fn row(path: &'static str, by: BTreeMap<u64, Sent>) -> (&'static str, BTreeMap<u64, Sent>) {
    for (installation, counts) in &by {
        println!(
            "{path} | {installation} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {}",
            counts.public_repos,
            counts.outside_repos,
            counts.rest_other,
            counts.prepass,
            counts.answered,
            counts.facts,
            counts.rest(),
            counts.graphql(),
            counts.points(),
            counts.total()
        );
    }
    (path, by)
}

#[test]
fn requests_per_path_and_installation_stay_within_the_source_before() -> Result<()> {
    use Scripted::{Limited, Lost, Refused};
    let always = [Lost; 9];
    let mut limit_always = vec![Limited];
    limit_always.extend(always);
    let most = [
        Lost, Lost, Refused, Limited, Refused, Lost, Lost, Lost, Lost,
    ];
    println!("path | installation | GET /repos public | GET /repos outside | other REST | pre-pass sends | answered | fact queries | REST charged | GraphQL sends | GraphQL points answered | total sends");
    let rows = [
        row("a", path_a()?),
        row("b cold", path_b(false)?),
        row("b unsettled", path_b(true)?),
        row("c partial", path_c(false)?),
        row("c left out", path_c(true)?),
        row("d", path_d()?),
        row("e lost once", path_e(&[Lost], false)?),
        row("e lost twice", path_e(&[Lost, Lost], false)?),
        row("e lost three times", path_e(&[Lost, Lost, Lost], false)?),
        row("e lost always", path_e(&always, false)?),
        row("e refused token", path_e(&[Refused], false)?),
        row("e refused until read", path_e(&[], true)?),
        row("e limit once", path_e(&[Limited], false)?),
        row("e limit twice", path_e(&[Limited, Limited], false)?),
        row("e limit, lost always", path_e(&limit_always, false)?),
        row(
            "e limit, refused token",
            path_e(&[Limited, Refused], false)?,
        ),
        row("e most", path_e(&most, false)?),
    ];
    for (path, by) in &rows {
        for (installation, counts) in by {
            let [public_repos, outside_repos, rest_other, prepass, answered, facts] = BEFORE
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
                answered,
                facts,
            };
            let more = MORE
                .iter()
                .find(|(named, _)| named == path && *installation == 1)
                .map_or(0, |(_, more)| *more);
            assert!(
                counts.rest() <= before.rest(),
                "{path} {installation}: {counts:?} > {before:?}"
            );
            assert!(
                counts.points() <= before.points() + more,
                "{path} {installation}: {counts:?} > {before:?} + {more}"
            );
            assert!(
                counts.total() <= before.total() + more,
                "{path} {installation}: {counts:?} > {before:?} + {more}"
            );
            assert!(
                counts.graphql() <= before.graphql() + more,
                "{path} {installation}: {counts:?} > {before:?} + {more}"
            );
            if more > 0 {
                assert_eq!(
                    counts.graphql(),
                    before.graphql() + more,
                    "{path} {installation}: {counts:?}, {before:?}"
                );
            }
            assert_eq!(
                counts.outside_repos, before.outside_repos,
                "{path} {installation}"
            );
        }
    }
    for saving in ["a", "d", "e lost once", "e lost twice", "e limit once"] {
        let (_, by) = rows
            .iter()
            .find(|(path, _)| *path == saving)
            .context("a path that saves a request")?;
        let first = by.get(&1).context("installation 1's counts")?;
        assert_eq!(first.public_repos, 0, "{saving}: {first:?}");
    }
    Ok(())
}
