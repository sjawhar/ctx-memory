//! A multi-repository GitHub for fetch integration tests.
#![allow(dead_code)]

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};
use serde_json::{json, Map, Value};

use super::fixtures::{
    feed_page, id_of, numbered, offset_page, param, query_of, triggers, updated, with_link,
};
use crate::support::fake_http::{self, Recorded, Response};

pub(super) type Change = Box<dyn FnOnce(&mut Stand) + Send>;
#[derive(Default)]
pub(super) struct Stand {
    pub(super) repos: Vec<StandRepo>,
    pub(super) facts: BTreeMap<(String, u64), Value>,
    pub(super) throttle: Vec<Throttle>,
    pub(super) since_drops: BTreeSet<u64>,
    pub(super) changes: Vec<(String, Change)>,
    pub(super) arrivals: Vec<Arrival>,
    pub(super) rendezvous: Option<(PathBuf, PathBuf, PathBuf)>,
    pub(super) hold_first_for_overlap: bool,
    pub(super) paged_repositories: bool,
    pub(super) comment_feed_evidence: Option<CommentFeedEvidence>,
    pub(super) comment_fault: Option<CommentPageFault>,
}

#[derive(Clone, Copy)]
pub(super) enum CommentPageFault {
    MalformedLink,
    ShortIntermediate,
    EmptyContinuation,
}

#[derive(Default, serde::Serialize)]
pub(super) struct CommentFeedEvidence {
    feed: BTreeMap<String, Value>,
    parents: BTreeMap<String, Value>,
    comments: BTreeMap<String, Value>,
}

impl CommentFeedEvidence {
    fn record(&mut self, path: &str, response: &Response) -> Result<()> {
        if response.status != 200 {
            return Ok(());
        }
        let parts: Vec<_> = path.trim_start_matches('/').split('/').collect();
        match parts.as_slice() {
            ["repos", owner, repo, collection @ ("issues" | "pulls"), "comments"] => {
                let (field, suffix) = if *collection == "issues" {
                    ("issue_url", "comment")
                } else {
                    ("pull_request_url", "review-comment")
                };
                for row in serde_json::from_slice::<Vec<Value>>(&response.body)? {
                    let parent = row
                        .get(field)
                        .and_then(Value::as_str)
                        .and_then(|url| url.rsplit('/').next())
                        .context("comment parent")?;
                    let id = row
                        .get("id")
                        .and_then(Value::as_u64)
                        .context("comment id")?;
                    self.comments
                        .insert(format!("github:{owner}/{repo}#{parent}/{suffix}/{id}"), row);
                }
            }
            ["repos", owner, repo, "issues"] => {
                for row in serde_json::from_slice::<Vec<Value>>(&response.body)? {
                    let number = row
                        .get("number")
                        .and_then(Value::as_u64)
                        .context("issue feed number")?;
                    self.feed
                        .insert(format!("github:{owner}/{repo}#{number}"), row);
                }
            }
            ["repos", owner, repo, "issues", number] => {
                self.parents.insert(
                    format!("github:{owner}/{repo}#{number}"),
                    serde_json::from_slice(&response.body)?,
                );
            }
            _ => {}
        }
        Ok(())
    }
}
#[derive(Default)]
pub(super) struct StandRepo {
    pub(super) owner: String,
    pub(super) name: String,
    pub(super) id: u64,
    pub(super) pushed_at: Option<String>,
    pub(super) issues: Vec<Value>,
    pub(super) comments: BTreeMap<u64, Vec<Value>>,
    pub(super) review_comments: BTreeMap<u64, Vec<Value>>,
    pub(super) reviews: BTreeMap<u64, Vec<Value>>,
}
pub(super) struct Throttle {
    pub(super) ordinal: usize,
    pub(super) status: u16,
    pub(super) retry_after: Option<u64>,
    pub(super) remaining: u32,
}
#[derive(Clone, Debug)]
pub(super) struct Arrival {
    pub(super) target: String,
    pub(super) at: Instant,
    pub(super) answered: Instant,
    pub(super) status: u16,
}
pub(super) struct Served {
    pub(super) address: SocketAddr,
    pub(super) stand: Arc<Mutex<Stand>>,
    pub(super) max_in_flight: Arc<AtomicUsize>,
}

fn hold_first_request(gate: &(Mutex<usize>, Condvar), index: usize, enabled: bool) -> Result<()> {
    if !enabled {
        return Ok(());
    }
    let (lock, signal) = gate;
    let mut count = lock
        .lock()
        .map_err(|_| anyhow!("overlap barrier poisoned"))?;
    *count += 1;
    signal.notify_all();
    if index == 0 {
        let _ = signal
            .wait_timeout_while(count, Duration::from_secs(2), |count| *count < 2)
            .map_err(|_| anyhow!("overlap barrier poisoned"))?;
    }
    Ok(())
}

impl Stand {
    pub(super) fn serve(self) -> Result<Served> {
        let stand = Arc::new(Mutex::new(self));
        let serving = Arc::clone(&stand);
        let active = Arc::new(AtomicUsize::new(0));
        let max = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::clone(&max);
        let overlap_gate = Arc::new((Mutex::new(0_usize), Condvar::new()));
        let address = fake_http::serve("a multi-repository GitHub", move |request, _| {
            let at = Instant::now();
            let n = active.fetch_add(1, Ordering::SeqCst) + 1;
            maximum.fetch_max(n, Ordering::SeqCst);
            let (response, index, rendezvous, hold_first) = {
                let mut stand = serving
                    .lock()
                    .map_err(|_| anyhow!("GitHub stand-in poisoned"))?;
                let ordinal = stand.arrivals.len() + 1;
                let response = if let Some(t) = stand.throttle.iter().find(|t| t.ordinal == ordinal)
                {
                    let mut answer = Response::json(
                        t.status,
                        json!({"message":"You have exceeded a secondary rate limit."}).to_string(),
                    )
                    .header("x-ratelimit-remaining", &t.remaining.to_string());
                    if let Some(wait) = t.retry_after {
                        answer = answer.header("retry-after", &wait.to_string());
                    }
                    answer
                } else {
                    stand.answer_and_record(request)?
                };
                let index = stand.arrivals.len();
                stand.arrivals.push(Arrival {
                    target: request.target.clone(),
                    at,
                    answered: at,
                    status: response.status,
                });
                let mut i = 0;
                while i < stand.changes.len() {
                    if stand
                        .changes
                        .get(i)
                        .is_some_and(|(key, _)| triggers(key, request))
                    {
                        let (_, change) = stand.changes.remove(i);
                        change(&mut stand);
                    } else {
                        i += 1;
                    }
                }
                (
                    response,
                    index,
                    stand.rendezvous.clone(),
                    stand.hold_first_for_overlap,
                )
            };
            hold_first_request(&overlap_gate, index, hold_first)?;
            if let Some((echo_started, github_started, timed_out)) = rendezvous {
                if std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&github_started)
                    .is_ok()
                {
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !echo_started.exists() {
                        if Instant::now() >= deadline {
                            std::fs::write(
                                &timed_out,
                                "GitHub timed out waiting for the echo source",
                            )?;
                            break;
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
            let hash = request
                .target
                .bytes()
                .fold(0xcbf2_9ce4_8422_2325_u64, |h, byte| {
                    (h ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
                });
            std::thread::sleep(Duration::from_millis(5 + hash % 36));
            if let Some(arrival) = serving
                .lock()
                .map_err(|_| anyhow!("GitHub stand-in poisoned"))?
                .arrivals
                .get_mut(index)
            {
                arrival.answered = Instant::now();
            }
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(response)
        })?;
        Ok(Served {
            address,
            stand,
            max_in_flight: max,
        })
    }

    fn answer_and_record(&mut self, request: &Recorded) -> Result<Response> {
        let response = self.answer(request)?;
        if let Some(evidence) = &mut self.comment_feed_evidence {
            evidence.record(&request.path, &response)?;
        }
        Ok(response)
    }

    fn discussion_page(
        &self,
        repo: &StandRepo,
        url: &str,
        query: &[(String, String)],
    ) -> Result<Response> {
        let mut response = repo_comments(&repo.comments, url, query, "issue_url", "issues");
        match self.comment_fault {
            Some(CommentPageFault::MalformedLink) => {
                response = response.header("link", r#"<not-an-offset>; rel="next""#);
            }
            Some(CommentPageFault::EmptyContinuation) if param(query, "page") == Some("2") => {
                response = Response::json(200, "[]");
            }
            Some(CommentPageFault::ShortIntermediate) if param(query, "page") == Some("2") => {
                let mut rows: Vec<Value> = serde_json::from_slice(&response.body)?;
                rows.truncate(1);
                let row = rows
                    .first_mut()
                    .and_then(Value::as_object_mut)
                    .context("expected a row in the second comment page")?;
                row.insert("updated_at".to_owned(), json!("2026-10-27T00:01:00Z"));
                response.body = serde_json::to_vec(&rows)?;
            }
            _ => {}
        }
        Ok(response)
    }

    fn answer(&self, request: &Recorded) -> Result<Response> {
        if request.path == "/app/installations/1000002/access_tokens" {
            return Ok(Response::json(
                201,
                json!({"token":"ghs_test", "expires_at":"2099-01-01T00:00:00Z"}).to_string(),
            ));
        }
        if request.path == "/installation/repositories" {
            if self.paged_repositories && param(&query_of(&request.target), "page") == Some("2") {
                return Ok(Response::json(
                    200,
                    r#"{"total_count":0,"repositories":[]}"#,
                ));
            }
            let repos: Vec<_> = self.repos.iter().map(|r| json!({"id":r.id,"full_name":format!("{}/{}",r.owner,r.name),"default_branch":"main"})).collect();
            let response = Response::json(
                200,
                json!({"total_count":repos.len(),"repositories":repos}).to_string(),
            );
            if self.paged_repositories {
                let host = request.headers.get("host").cloned().unwrap_or_default();
                return Ok(response.header("Link", &format!("<http://{host}/installation/repositories?per_page=100&page=2>; rel=\"next\"")));
            }
            return Ok(response);
        }
        if request.path == "/graphql" {
            return Ok(Response::json(
                200,
                self.graphql(&request.body)?.to_string(),
            ));
        }
        let path: Vec<_> = request.path.trim_start_matches('/').split('/').collect();
        let ["repos", owner, name, rest @ ..] = path.as_slice() else {
            return Ok(Response::json(404, "{}"));
        };
        let Some(repo) = self
            .repos
            .iter()
            .find(|r| r.owner == *owner && r.name == *name)
        else {
            return Ok(Response::json(404, "{}"));
        };
        let host = request.headers.get("host").cloned().unwrap_or_default();
        let url = format!("http://{host}{}", request.path);
        let query = query_of(&request.target);
        let empty = Vec::new();
        let comments = |map: &BTreeMap<u64, Vec<Value>>, number: &str, sort| {
            let values = map
                .get(&number.parse().unwrap_or_default())
                .unwrap_or(&empty);
            let filtered: Vec<_> = values
                .iter()
                .filter(|v| {
                    param(&query, "since").is_none() || !self.since_drops.contains(&id_of(v))
                })
                .cloned()
                .collect();
            offset_page(&filtered, &url, &query, sort)
        };
        Ok(match rest {
            ["issues"] => feed_page(&repo.issues, &url, &query),
            ["issues", "comments"] => self.discussion_page(repo, &url, &query)?,
            ["pulls", "comments"] => repo_comments(
                &repo.review_comments,
                &url,
                &query,
                "pull_request_url",
                "pulls",
            ),
            ["issues", number] => {
                let parent = repo
                    .issues
                    .iter()
                    .find(|item| item.get("number").and_then(Value::as_u64) == number.parse().ok());
                parent.map_or_else(
                    || Response::json(404, "{}"),
                    |item| Response::json(200, item.to_string()),
                )
            }
            ["issues", n, "comments"] => comments(&repo.comments, n, false),
            ["pulls", n, "comments"] => comments(&repo.review_comments, n, true),
            ["pulls", n, "reviews"] => {
                let values = repo
                    .reviews
                    .get(&n.parse().unwrap_or_default())
                    .unwrap_or(&empty);
                let (page, link) = numbered(values, &url, &query);
                with_link(Response::json(200, Value::Array(page).to_string()), link)
            }
            _ => Response::json(404, "{}"),
        })
    }

    fn graphql(&self, body: &str) -> Result<Value> {
        let request: Value = serde_json::from_str(body)?;
        let variables = request
            .get("variables")
            .ok_or_else(|| anyhow!("missing variables"))?;
        let query = request
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut nodes = Map::new();
        if query.contains("issueOrPullRequest") {
            let repo = format!(
                "{}/{}",
                variables
                    .get("o")
                    .and_then(Value::as_str)
                    .unwrap_or_default(),
                variables
                    .get("n")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
            );
            for i in 0.. {
                let Some(number) = variables.get(format!("i{i}")).and_then(Value::as_u64) else {
                    break;
                };
                nodes.insert(
                    format!("i{i}"),
                    self.facts
                        .get(&(repo.clone(), number))
                        .cloned()
                        .unwrap_or(Value::Null),
                );
            }
            return Ok(json!({"data":{"repository":nodes}}));
        }
        for i in 0.. {
            let Some(owner) = variables.get(format!("o{i}")).and_then(Value::as_str) else {
                break;
            };
            let name = variables
                .get(format!("n{i}"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let Some(repo) = self
                .repos
                .iter()
                .find(|r| r.owner == owner && r.name == name)
            else {
                nodes.insert(format!("r{i}"), Value::Null);
                continue;
            };
            let newest = |pull: bool| {
                repo.issues
                    .iter()
                    .filter(|v| v.get("pull_request").is_some() == pull)
                    .max_by_key(|v| updated(v))
                    .map(|v| json!({"updatedAt":updated(v)}))
            };
            let mut node = json!({"issues":{"nodes":newest(false).into_iter().collect::<Vec<_>>()},"pullRequests":{"nodes":newest(true).into_iter().collect::<Vec<_>>()}});
            if let (true, Some(object)) = (query.contains("pushedAt"), node.as_object_mut()) {
                object.insert("pushedAt".into(), json!(repo.pushed_at));
                object.insert("defaultBranchRef".into(), Value::Null);
            }
            nodes.insert(format!("r{i}"), node);
        }
        Ok(json!({"data":nodes}))
    }
}

fn repo_comments(
    groups: &BTreeMap<u64, Vec<Value>>,
    url: &str,
    query: &[(String, String)],
    parent_field: &str,
    collection: &str,
) -> Response {
    let root = url.rsplitn(3, '/').nth(2).unwrap_or_default();
    let rows: Vec<_> = groups
        .iter()
        .flat_map(|(number, rows)| {
            rows.iter().cloned().map(move |mut row| {
                if let Some(object) = row.as_object_mut() {
                    object.insert(
                        parent_field.to_owned(),
                        json!(format!("{root}/{collection}/{number}")),
                    );
                }
                row
            })
        })
        .collect();
    offset_page(&rows, url, query, true)
}
