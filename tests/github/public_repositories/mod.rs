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

use super::fixtures::{ctx_fetch_until, ctx_fetch_with, fetched_window, scratch};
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
        "mergeStateStatus": "BLOCKED",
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
/// person's request by name (#61), a team's request (#62), a code-owner request on a head no
/// one approved (#63), a conflicting change (#64), and a commit on its default branch.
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
    feed.extend([58, 61, 62, 63, 64].map(rest_pull));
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
    for number in [58, 61, 62, 63, 64] {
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
    github.items.insert(
        format!("{PUBLIC}#64"),
        fact_pull(64, vec![to_person(true)], vec![asked(&implementer)]),
    );
    let mut conflicting = fact_head(HEAD);
    if let Some(head) = conflicting.as_object_mut() {
        head.insert("mergeStateStatus".to_owned(), json!("DIRTY"));
    }
    github.heads.insert(format!("{PUBLIC}#64"), conflicting);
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
            log.contains(&format!(
                r#"{{"event":"review-request","item":"github:{PUBLIC}#64","to":"person","verdict":"waiting","why":"merge-conflict"}}"#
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

mod exclusion;
mod seed;
