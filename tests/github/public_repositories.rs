//! `public_repositories`: a public repository that no installation lists is read with the first
//! installation's token, under the eligibility rule, the watch list and the fact reads of an
//! installed one; and `ctx fetch --seed-open-requests` puts its open review requests to the
//! person on the watch list.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::Path;
use std::process::Output;
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Value};

use super::fixtures::{
    ctx_fetch_in, ctx_fetch_until, ctx_fetch_with, fetched_window, scratch, FETCH_WINDOW_END,
};
use super::lag::manifest_text;
use crate::support;
use crate::support::fake_http::{Recorded, Response};

const PERSON: &str = "example-person";
/// The public repository no installation lists.
const PUBLIC: &str = "example-upstream/tasks";
const HEAD: &str = "1111111111111111111111111111111111111111";
const OLDER: &str = "2222222222222222222222222222222222222222";
/// When each item of the public repository last changed, and when each review was requested:
/// four hours before the window end, inside the first fetch's backfill.
const UPDATED: &str = "2026-10-26T20:00:00Z";
/// The first installation, which lists `example-org/private`, and the second, which lists
/// `example-org/second`.
const INSTALLATIONS: &str = "installations = [1000002, 1000003]\n";

/// The rule's settings, and `extra` after them.
fn ruled(extra: &str) -> String {
    format!("person_login = \"{PERSON}\"\nagent_logins = [\"*-agent\"]\n{INSTALLATIONS}{extra}")
}

/// A GitHub with two installations, each holding one private repository, and any number of
/// repositories that only a public read reaches. Installation 1000002 mints `ghs_1000002`, and
/// 1000003 mints `ghs_1000003`; each listing answers by the token that asks.
#[derive(Default)]
struct Github {
    /// The answer to each path, its status and body; any other path answers `404`.
    rest: BTreeMap<String, (u16, Value)>,
    /// Response headers beside the answer to a path, such as a rate limit's.
    headers: BTreeMap<String, Vec<(String, String)>>,
    /// Secondary limits returned in order for each path before its ordinary answer.
    limits: BTreeMap<String, Vec<Option<u64>>>,
    /// What the GraphQL API answers of each item (`owner/name#n`) to a fact query.
    items: BTreeMap<String, Value>,
    /// What it answers of each pull request's head (`owner/name#n`).
    heads: BTreeMap<String, Value>,
    /// Every request, oldest first.
    requests: Vec<Recorded>,
}

impl Github {
    fn new() -> Self {
        let mut github = Self::default();
        for installation in [1_000_002, 1_000_003] {
            github.rest(
                &format!("/app/installations/{installation}/access_tokens"),
                201,
                json!({"token": format!("ghs_{installation}"), "expires_at": "2099-01-01T00:00:00Z"}),
            );
        }
        let person_issue = json!({
            "number": 1, "title": "Task 1", "body": "a task", "state": "open",
            "user": {"login": "ada", "type": "User"}, "assignees": [], "updated_at": UPDATED,
            "html_url": "https://github.com/example-org/private/issues/1",
        });
        github.rest(
            "/repos/example-org/private/issues",
            200,
            json!([person_issue]),
        );
        github.rest(
            "/repos/example-org/private/issues/1/comments",
            200,
            json!([]),
        );
        github.rest("/repos/example-org/second/issues", 200, json!([]));
        github.items.insert(
            "example-org/private#1".to_owned(),
            fact_issue("example-org/private", 1),
        );
        github
    }

    fn rest(&mut self, path: &str, status: u16, body: Value) {
        self.rest.insert(path.to_owned(), (status, body));
    }

    fn serve(self) -> Result<(SocketAddr, Arc<Mutex<Self>>)> {
        let shared = Arc::new(Mutex::new(self));
        let serving = Arc::clone(&shared);
        let address =
            support::fake_http::serve("a GitHub of public repositories", move |request, _| {
                let mut github = serving
                    .lock()
                    .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?;
                github.requests.push(request.clone());
                Ok(github.answer(request))
            })?;
        Ok((address, shared))
    }

    fn answer(&mut self, request: &Recorded) -> Response {
        if let Some(limits) = self.limits.get_mut(&request.path) {
            if !limits.is_empty() {
                let retry_after = limits.remove(0);
                let response = Response::json(403, r#"{"message":"secondary rate limit"}"#)
                    .header("x-ratelimit-remaining", "4000");
                return match retry_after {
                    Some(wait) => response.header("retry-after", &wait.to_string()),
                    None => response,
                };
            }
        }
        if request.path == "/installation/repositories" {
            let listed = match token_of(request).as_str() {
                "ghs_1000002" => ("example-org/private", 1001),
                "ghs_1000003" => ("example-org/second", 1002),
                _ => return Response::json(401, json!({"message": "Bad credentials"}).to_string()),
            };
            return Response::json(
                200,
                json!({"total_count": 1, "repositories": [
                    {"id": listed.1, "full_name": listed.0, "default_branch": "main"}]})
                .to_string(),
            );
        }
        if request.path == "/graphql" {
            return Response::json(200, self.facts(&request.body).to_string());
        }
        let answer = self.rest.get(&request.path).map_or_else(
            || Response::json(404, json!({"message": "Not Found"}).to_string()),
            |(status, body)| Response::json(*status, body.to_string()),
        );
        self.headers
            .get(&request.path)
            .into_iter()
            .flatten()
            .fold(answer, |answer, (name, value)| answer.header(name, value))
    }

    /// The answer to a fact query: each asked item this GitHub knows, under its alias.
    fn facts(&self, body: &str) -> Value {
        let request: Value = serde_json::from_str(body).unwrap_or_default();
        let variable = |name: &str| request.pointer(&format!("/variables/{name}")).cloned();
        let text = |name: &str| {
            variable(name)
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default()
        };
        let repository = format!("{}/{}", text("o"), text("n"));
        let heads = request
            .get("query")
            .and_then(Value::as_str)
            .is_some_and(|query| query.contains("latestOpinionatedReviews"));
        let known = if heads { &self.heads } else { &self.items };
        let mut nodes = serde_json::Map::new();
        for index in 0.. {
            let Some(number) = variable(&format!("i{index}")).and_then(|n| n.as_u64()) else {
                break;
            };
            if let Some(node) = known.get(&format!("{repository}#{number}")) {
                nodes.insert(format!("i{index}"), node.clone());
            }
        }
        json!({"data": {"repository": nodes}})
    }
}

/// The installation token a request carries.
fn token_of(request: &Recorded) -> String {
    request
        .headers
        .get("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned()
}

/// GitHub's answer to `GET /repos/<full_name>` for a public repository.
fn public_repository(full_name: &str, id: u64) -> Value {
    let (owner, name) = full_name.split_once('/').unwrap_or((full_name, ""));
    json!({"id": id, "name": name, "full_name": full_name, "private": false,
        "default_branch": "main", "owner": {"login": owner}})
}

fn page_info() -> Value {
    json!({"hasNextPage": false, "hasPreviousPage": false})
}

fn actor(kind: &str, login: &str) -> Value {
    json!({"__typename": kind, "login": login})
}

fn to_person(code_owner: bool) -> Value {
    json!({"asCodeOwner": code_owner, "requestedReviewer": {"__typename": "User", "login": PERSON}})
}

fn to_team(slug: &str) -> Value {
    json!({"asCodeOwner": true, "requestedReviewer": {"__typename": "Team", "slug": slug}})
}

fn asked(by: &Value) -> Value {
    json!({"__typename": "ReviewRequestedEvent", "createdAt": UPDATED, "actor": by,
        "requestedReviewer": {"__typename": "User", "login": PERSON}})
}

/// An issue's facts in `repository`, assigned to no one.
fn fact_issue(repository: &str, number: u64) -> Value {
    json!({"__typename": "Issue", "number": number, "state": "OPEN", "title": format!("Task {number}"),
        "url": format!("https://github.com/{repository}/issues/{number}"),
        "assignees": {"pageInfo": page_info(), "nodes": []},
        "timelineItems": {"pageInfo": page_info(), "nodes": []}})
}

/// A pull request's facts in the public repository, on a base branch that requires code-owner
/// review and the check `test`.
fn fact_pull(number: u64, requests: Vec<Value>, events: Vec<Value>) -> Value {
    json!({
        "__typename": "PullRequest", "number": number, "state": "OPEN", "isDraft": false,
        "title": format!("Change {number}"), "url": format!("https://github.com/{PUBLIC}/pull/{number}"),
        "headRefOid": HEAD, "baseRefName": "main",
        "baseRef": {"branchProtectionRule": {"requiresCodeOwnerReviews": true, "requiredStatusCheckContexts": ["test"]}},
        "reviewDecision": "REVIEW_REQUIRED", "author": actor("Bot", "example-implementer"),
        "assignees": {"pageInfo": page_info(), "nodes": []},
        "reviewRequests": {"pageInfo": page_info(), "nodes": Value::Array(requests)},
        "timelineItems": {"pageInfo": page_info(), "nodes": Value::Array(events)},
    })
}

/// A head an agent approved at `approved_on`, whose one required check passed.
fn fact_head(approved_on: &str) -> Value {
    json!({
        "headRefOid": HEAD,
        "latestOpinionatedReviews": {"pageInfo": page_info(), "nodes": [{
            "state": "APPROVED", "submittedAt": "2026-10-26T20:30:00Z",
            "author": actor("Bot", "example-reviewer"), "commit": {"oid": approved_on}}]},
        "commits": {"nodes": [{"commit": {"oid": HEAD, "statusCheckRollup": {"contexts": {
            "pageInfo": {"hasNextPage": false, "hasPreviousPage": false, "endCursor": null},
            "nodes": [{"__typename": "CheckRun", "name": "test", "status": "COMPLETED",
                "conclusion": "SUCCESS", "completedAt": "2026-10-26T21:00:00Z", "isRequired": true}]}}}}]},
    })
}

/// A pull request of the public repository as the REST issues feed lists it, opened by an agent.
fn rest_pull(number: u64) -> Value {
    json!({
        "number": number, "title": format!("Change {number}"), "body": "a change", "state": "open",
        "user": {"login": "example-implementer[bot]", "type": "Bot"}, "assignees": [],
        "updated_at": UPDATED, "html_url": format!("https://github.com/{PUBLIC}/pull/{number}"),
        "pull_request": {"url": format!("https://api.github.com/repos/{PUBLIC}/pulls/{number}")},
    })
}

fn comment(id: u64, login: &str, kind: &str, body: &str) -> Value {
    json!({"id": id, "body": body, "user": {"login": login, "type": kind}, "created_at": UPDATED,
        "updated_at": UPDATED, "html_url": format!("https://github.com/{PUBLIC}/issues/7#issuecomment-{id}")})
}

/// The public repository's discussion: an issue an agent opened, with a person's comment, an
/// agent's, a bot's and a bot's that names the person; a ready code-owner change (#58), a
/// person's request by name (#61), a team's request (#62) and a code-owner request on a head no
/// one approved (#63); and a commit on its default branch.
fn discussion() -> Github {
    let mut github = Github::new();
    github.rest(
        &format!("/repos/{PUBLIC}"),
        200,
        public_repository(PUBLIC, 2002),
    );
    let issue = json!({
        "number": 7, "title": "Task 7", "body": "a task", "state": "open",
        "user": {"login": "example-implementer[bot]", "type": "Bot"}, "assignees": [],
        "updated_at": UPDATED, "html_url": format!("https://github.com/{PUBLIC}/issues/7"),
    });
    let mut feed = vec![issue];
    feed.extend([58, 61, 62, 63].map(rest_pull));
    github.rest(&format!("/repos/{PUBLIC}/issues"), 200, Value::Array(feed));
    github.rest(
        &format!("/repos/{PUBLIC}/issues/7/comments"),
        200,
        json!([
            comment(11, "ada", "User", "looks fine"),
            comment(12, "review-agent", "User", "done"),
            comment(13, "example-reviewer[bot]", "Bot", "lint passed"),
            comment(
                14,
                "example-reviewer[bot]",
                "Bot",
                "@example-person please take a look"
            ),
        ]),
    );
    for number in [58, 61, 62, 63] {
        github.rest(
            &format!("/repos/{PUBLIC}/issues/{number}/comments"),
            200,
            json!([]),
        );
        github.rest(
            &format!("/repos/{PUBLIC}/pulls/{number}/reviews"),
            200,
            json!([]),
        );
        github.rest(
            &format!("/repos/{PUBLIC}/pulls/{number}/comments"),
            200,
            json!([]),
        );
    }
    github.rest(
        &format!("/repos/{PUBLIC}/commits"),
        200,
        json!([{"sha": HEAD, "commit": {"message": "a commit", "author": {"name": "Ada", "date": UPDATED},
            "committer": {"date": UPDATED}}, "author": {"login": "ada", "id": 1}}]),
    );
    let implementer = actor("Bot", "example-implementer");
    github
        .items
        .insert(format!("{PUBLIC}#7"), fact_issue(PUBLIC, 7));
    github.items.insert(
        format!("{PUBLIC}#58"),
        fact_pull(58, vec![to_person(true)], vec![asked(&implementer)]),
    );
    github.heads.insert(format!("{PUBLIC}#58"), fact_head(HEAD));
    github.items.insert(
        format!("{PUBLIC}#61"),
        fact_pull(
            61,
            vec![to_person(false)],
            vec![asked(&actor("User", "ada"))],
        ),
    );
    github.items.insert(
        format!("{PUBLIC}#62"),
        fact_pull(62, vec![to_team("research")], Vec::new()),
    );
    github.items.insert(
        format!("{PUBLIC}#63"),
        fact_pull(63, vec![to_person(true)], vec![asked(&implementer)]),
    );
    github
        .heads
        .insert(format!("{PUBLIC}#63"), fact_head(OLDER));
    github
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// What a run printed: standard output, where `--json` puts an error, then standard error.
fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        stderr(output)
    )
}

/// The seconds of [`UPDATED`], which every review-request pointer here ends with.
fn requested() -> Result<i64> {
    Ok(chrono::DateTime::parse_from_rfc3339(UPDATED)?.timestamp())
}

/// The targets of the requests `github` received whose path starts with `prefix`, each with the
/// token it carried.
fn asked_of(github: &Mutex<Github>, prefix: &str) -> Result<Vec<(String, String)>> {
    Ok(github
        .lock()
        .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?
        .requests
        .iter()
        .filter(|request| request.path.starts_with(prefix))
        .map(|request| (request.target.clone(), token_of(request)))
        .collect())
}

/// The watch list a fetch under `root` left: its items by stream.
fn watched(root: &Path) -> Result<BTreeMap<String, Vec<u64>>> {
    let path = root.join("data/sources/github/watch.json");
    if !path.exists() {
        return Ok(BTreeMap::new());
    }
    let file: Value = serde_json::from_str(&std::fs::read_to_string(&path)?)?;
    Ok(serde_json::from_value(
        file.get("items")
            .cloned()
            .context("the watch list names its items")?,
    )?)
}

/// A listed public repository is read with the first installation's token and kept by the
/// rule as an installed one is: people's discussion, a bot's message that names the person, a
/// person's request by name and a ready code-owner change; not an agent's or a bot's other
/// messages, not its commits, and not a team's request or one on a head no one approved.
/// Control: without the key, none of its pointers is stored and nothing of it is asked.
#[test]
fn a_listed_public_repository_is_read_under_the_rule() -> Result<()> {
    let seconds = requested()?;
    let public_pointers = |pointers: &[String]| -> Vec<String> {
        pointers
            .iter()
            .filter(|pointer| pointer.starts_with(&format!("github:{PUBLIC}")))
            .cloned()
            .collect()
    };
    for listed in [true, false] {
        let (api, github) = discussion().serve()?;
        let root = scratch(if listed {
            "public-listed"
        } else {
            "public-unlisted"
        })?;
        let key = if listed {
            format!("public_repositories = [\"{PUBLIC}\"]\n")
        } else {
            String::new()
        };
        let output = ctx_fetch_with(api, &root, &ruled(&key), &[])?;
        assert!(output.status.success(), "{}", printed(&output));
        let (pointers, _) = fetched_window(&root)?;
        let log = stderr(&output);
        let public_requests = asked_of(&github, &format!("/repos/{PUBLIC}"))?;

        assert!(
            pointers.contains(&"github:example-org/private#1".to_owned()),
            "the installation's repository is read either way: {pointers:?}"
        );
        if !listed {
            assert_eq!(public_pointers(&pointers), Vec::<String>::new());
            assert_eq!(public_requests, Vec::new());
            continue;
        }
        let mut expected = vec![
            format!("github:{PUBLIC}#58/review-request/{seconds}"),
            format!("github:{PUBLIC}#61/review-request/{seconds}"),
            format!("github:{PUBLIC}#7/comment/11"),
            format!("github:{PUBLIC}#7/comment/14"),
        ];
        expected.sort();
        assert_eq!(public_pointers(&pointers), expected, "{log}");
        assert!(
            log.contains(&format!(
                r#"{{"event":"review-request","item":"github:{PUBLIC}#62","to":"team","verdict":"not-eligible","why":"team"}}"#
            )),
            "{log}"
        );
        assert!(
            log.contains(&format!(
                r#"{{"event":"review-request","item":"github:{PUBLIC}#63","to":"person","verdict":"waiting","why":"unreviewed-head"}}"#
            )),
            "{log}"
        );
        assert!(
            !public_requests
                .iter()
                .any(|(target, _)| target.contains("/commits")),
            "{public_requests:?}"
        );
        assert!(
            public_requests
                .iter()
                .all(|(_, token)| token == "ghs_1000002"),
            "every read of the public repository carries the first installation's token: {public_requests:?}"
        );
        assert_eq!(
            public_requests
                .iter()
                .filter(|(target, _)| target == &format!("/repos/{PUBLIC}"))
                .count(),
            1
        );
    }
    Ok(())
}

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

/// A seed puts on the watch list no item the fetch would store nothing of, as the deployment's
/// pointer patterns fall: neither an open review request `--seed-open-requests` finds nor an
/// item `--watch-items` names, when a pattern names the item and every pointer under it, its
/// review-request and assigned facts among them. A pattern that names the item's own pointer
/// alone leaves its facts stored, so the item stays watched. Control: with no pattern, both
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
/// Control: with its id not excluded, the window's warning names it. A name GitHub answers
/// `404` or `403` for comes with no id to check against the excluded ones, so the window never
/// names it, and the job log does.
#[test]
fn a_public_repository_the_deployment_may_exclude_is_named_in_the_job_log_only() -> Result<()> {
    let hidden = "example-upstream/hidden";
    let private = json!({"id": 3003, "name": "hidden", "full_name": hidden, "private": true,
        "default_branch": "main", "owner": {"login": "example-upstream"}});
    for (label, status, body, excluded) in [
        ("private", 200, private.clone(), false),
        ("private-excluded", 200, private, true),
        ("missing", 404, json!({"message": "Not Found"}), false),
        (
            "refused",
            403,
            json!({"message": "Resource not accessible by integration"}),
            false,
        ),
    ] {
        let mut github = Github::new();
        github.rest(&format!("/repos/{hidden}"), status, body);
        let (api, _) = github.serve()?;
        let root = scratch(&format!("public-excluded-{label}"))?;
        let (arguments, environment): (&[&str], &[(&str, &str)]) = if excluded {
            (
                &["--content-net"],
                &[("CTX_GITHUB_EXCLUDE_REPOSITORY_IDS", "3003")],
            )
        } else {
            (&[], &[])
        };
        let output = ctx_fetch_in(
            api,
            &root,
            &ruled(&format!("public_repositories = [\"{hidden}\"]\n")),
            FETCH_WINDOW_END,
            arguments,
            environment,
        )?;
        assert!(output.status.success(), "{label}: {}", printed(&output));
        let manifest = manifest_text(&root, &output)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let named = [
            ("manifest.json", manifest.as_str()),
            ("stdout", stdout.as_ref()),
        ]
        .into_iter()
        .filter(|(_, text)| text.contains(hidden))
        .map(|(name, _)| name)
        .collect::<Vec<_>>();
        if label == "private" {
            assert!(
                manifest.contains(&format!("github:{hidden}: GitHub facts unread")),
                "{label}: {manifest}"
            );
        } else {
            assert_eq!(named, Vec::<&str>::new(), "{label}: {manifest}");
        }
        assert!(
            stderr(&output).lines().any(|line| line.contains(hidden)),
            "{label}: {}",
            stderr(&output)
        );
    }
    Ok(())
}

/// A repository `public_repositories` names, whose every pointer a pattern of the deployment
/// names, is neither read nor named, whatever case the key, the pattern or GitHub writes its
/// name in, and under the name GitHub answers with when the key names an old one: GitHub's
/// names are the same in any case, and a renamed repository answers at its old name. A name the
/// pattern covers as the key writes it is not even asked of GitHub. Control: with no pattern,
/// each is read, or warned of by the name the key gives.
#[test]
fn a_public_repository_a_pattern_excludes_wholly_is_neither_read_nor_named() -> Result<()> {
    let private = |full_name: &str| {
        let (owner, name) = full_name.split_once('/').unwrap_or((full_name, ""));
        json!({"id": 3003, "name": name, "full_name": full_name, "private": true,
            "default_branch": "main", "owner": {"login": owner}})
    };
    let hidden = "example-upstream/hidden";
    let cases = [
        // (label, key, GitHub's answer at the key's name, pattern)
        (
            "configured",
            hidden,
            public_repository(hidden, 3003),
            "github:example-upstream/hidden*",
        ),
        (
            "key-case",
            "example-upstream/Hidden",
            private(hidden),
            "github:example-upstream/hidden*",
        ),
        (
            "pattern-case",
            hidden,
            public_repository(hidden, 3003),
            "github:Example-Upstream/Hidden*",
        ),
        (
            "renamed-private",
            "example-upstream/old",
            private(hidden),
            "github:example-upstream/hidden*",
        ),
        (
            "renamed-public",
            "example-upstream/old",
            public_repository(hidden, 3003),
            "github:example-upstream/hidden*",
        ),
    ];
    for (label, key, answer, pattern) in cases {
        for patterned in [false, true] {
            let mut github = Github::new();
            github.rest(&format!("/repos/{key}"), 200, answer.clone());
            github.rest(&format!("/repos/{hidden}/issues"), 200, json!([]));
            let (api, served) = github.serve()?;
            let root = scratch(&format!("public-patterned-{label}-{patterned}"))?;
            let environment = [("CTX_EXCLUDE", pattern)];
            let output = ctx_fetch_in(
                api,
                &root,
                &ruled(&format!("public_repositories = [\"{key}\"]\n")),
                FETCH_WINDOW_END,
                &[],
                if patterned { &environment } else { &[] },
            )?;
            let manifest = manifest_text(&root, &output)?;
            let stdout = String::from_utf8_lossy(&output.stdout);
            let names =
                |text: &str| text.to_ascii_lowercase().contains(hidden) || text.contains(key);
            if patterned {
                assert!(output.status.success(), "{label}: {}", printed(&output));
                assert!(
                    !names(&manifest) && !names(&stdout),
                    "{label}: {manifest}\n{stdout}"
                );
                if label == "configured" {
                    assert_eq!(
                        asked_of(&served, &format!("/repos/{hidden}"))?,
                        Vec::new(),
                        "{label}"
                    );
                }
            } else {
                assert!(names(&manifest), "control {label}: {manifest}");
            }
        }
    }
    Ok(())
}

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

/// GitHub refusing `GET /repos/<name>` to protect its rate limit (`403` with no request left)
/// says nothing about the repository: its items are unread this run (`unread-repository-listing`),
/// and the state and watch list of its stream wait for the next fetch. A `403` read as a refusal
/// of the repository would forget both.
#[test]
fn a_rate_limited_public_read_keeps_the_repositorys_state_and_watch_list() -> Result<()> {
    let mut github = Github::new();
    github.rest(
        &format!("/repos/{PUBLIC}"),
        200,
        public_repository(PUBLIC, 2002),
    );
    github.rest(&format!("/repos/{PUBLIC}/issues"), 200, json!([]));
    let (api, served) = github.serve()?;
    let root = scratch("public-rate-limited")?;
    let settings = ruled(&format!("public_repositories = [\"{PUBLIC}\"]\n"));
    let outcome = (|| {
        let first = ctx_fetch_with(api, &root, &settings, &[])?;
        assert!(first.status.success(), "{}", printed(&first));
        let state = root.join("data/sources/github/state.json");
        let stream = format!("\"github:{PUBLIC}\"");
        let before = std::fs::read_to_string(&state)?;
        assert!(before.contains(&stream), "{before}");

        {
            let mut github = served
                .lock()
                .map_err(|_| anyhow!("the emulated GitHub was poisoned"))?;
            github.rest(
                &format!("/repos/{PUBLIC}"),
                403,
                json!({"message": "API rate limit exceeded for installation."}),
            );
            github.headers.insert(
                format!("/repos/{PUBLIC}"),
                vec![
                    ("x-ratelimit-remaining".to_owned(), "0".to_owned()),
                    ("x-ratelimit-resource".to_owned(), "core".to_owned()),
                ],
            );
        }
        let items = root.join("items.txt");
        std::fs::write(&items, format!("github:{PUBLIC}#5\n"))?;
        let items = items.display().to_string();
        let second = ctx_fetch_until(
            api,
            &root,
            &settings,
            "2026-10-27T00:15:00Z",
            &["--watch-items", &items],
        )?;
        let after = std::fs::read_to_string(&state)?;
        Ok::<_, anyhow::Error>((second, stream, after, watched(&root)?))
    })();
    let (second, stream, after, watched) = outcome?;

    assert!(second.status.success(), "{}", printed(&second));
    assert!(
        stderr(&second).contains(&format!(
            r#"{{"event":"facts-unread","stream":"github:{PUBLIC}","reason":"unread-repository-listing","count":null,"retryable":false}}"#
        )),
        "{}",
        printed(&second)
    );
    assert!(
        !stderr(&second).contains("unreadable-repository"),
        "{}",
        printed(&second)
    );
    assert!(
        after.contains(&stream),
        "the stream's state is kept: {after}"
    );
    assert_eq!(watched.get(&format!("github:{PUBLIC}")), Some(&vec![5]));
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
