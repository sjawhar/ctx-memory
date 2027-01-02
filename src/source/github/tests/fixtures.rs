//! Unit tests for the GitHub source.

pub(super) use std::cell::RefCell;
pub(super) use std::collections::{BTreeMap, BTreeSet};
pub(super) use std::path::PathBuf;
use std::rc::Rc;
pub(super) use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

pub(super) use anyhow::{anyhow, Context as _, Result};
pub(super) use chrono::{DateTime, Utc};
pub(super) use serde_json::{json, Value};

pub(super) use crate::api::github::{
    api_base, Listing, Page, PageKind, Repo, RepositoryRead, Unauthorized,
};
pub(super) use crate::pointer::Schemes;

pub(super) use super::super::super::{
    FetchRequest, Session, SourceOutcome, SourceRef, StreamStatus,
};
use super::super::bus::{Batch, Lane, Liveness, Window};
use super::super::collect::Governor;
pub(super) use super::super::cursor_state::{Position, Reading, OLD_ETAGS_FILE, STATE_FILE};
pub(super) use super::super::events::Event;
pub(super) use super::super::public::Named;
pub(super) use super::super::records::{
    commits_url, compare_url, head_url, issue_comments_since_url, issue_comments_url, issues_url,
    pull_review_comments_url, pull_reviews_url, stream_id,
};
pub(super) use super::super::{
    declared_list_ids, excluded_repositories, fetch_with_api, installations, parse_config,
    Excluded, GithubApi, GithubConfig, Out, Request, PROTOCOL_VERSION,
};

pub(super) const WINDOW_END: &str = "2026-10-27T00:00:00Z";
pub(super) const CURSOR: &str = "2026-10-01T00:00:00Z";
pub(super) const NO_HEAD: &str = "0000000000000000000000000000000000000000";
pub(super) const SINCE: &str = "2026-10-01T00:00:00Z";
pub(super) const LATER_END: &str = "2026-10-27T00:15:00Z";
/// What [`FakeGithub::slept`] holds when the governor waited for nothing.
pub(super) const NO_WAIT: [Duration; 0] = [];

pub(super) static NEXT_DIR: AtomicUsize = AtomicUsize::new(0);

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("removing {}: {error}", self.0.display());
            }
        }
    }
}

#[derive(Clone)]
pub(super) struct TestRequest {
    request: FetchRequest,
    _scratch: Rc<Scratch>,
}

impl std::ops::Deref for TestRequest {
    type Target = FetchRequest;

    fn deref(&self) -> &Self::Target {
        &self.request
    }
}

impl std::ops::DerefMut for TestRequest {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.request
    }
}

fn scratch() -> Result<Scratch> {
    scratch_in(&std::env::temp_dir(), &NEXT_DIR)
}

fn scratch_in(parent: &std::path::Path, next: &AtomicUsize) -> Result<Scratch> {
    loop {
        let suffix = next.fetch_add(1, Ordering::Relaxed);
        let dir = parent.join(format!("ctx-github-{}-{suffix}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(Scratch(dir)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error).with_context(|| format!("creating {}", dir.display())),
        }
    }
}

#[derive(Default)]
pub(super) struct FakeGithub {
    pub(super) transient_retries: crate::api::client::RetryRun,
    pub(super) expired_before_send: BTreeSet<String>,
    pub(super) repos: BTreeMap<u64, Vec<Repo>>,
    pub(super) pages: RefCell<BTreeMap<String, Page>>,
    pub(super) installations_called: RefCell<Vec<u64>>,
    /// Installations whose repository listing GitHub refuses to protect a rate limit.
    pub(super) throttled: BTreeSet<u64>,
    pub(super) get_log: RefCell<Vec<String>>,
    /// What the GraphQL API knows of each repository (`owner/name`), as one alias's answer.
    /// A repository with no entry is left out of the answer.
    pub(super) activity: RefCell<BTreeMap<String, Value>>,
    /// What the GraphQL API says of each repository (`owner/name`, as a query asks it) besides
    /// when it changed: its id, whether it is private, its name now and its default branch,
    /// merged into that alias's answer ([`FakeGithub::identify`]).
    pub(super) identities: RefCell<BTreeMap<String, Value>>,
    /// Errors the GraphQL API answers beside its data, when set.
    pub(super) graphql_errors: RefCell<Option<Value>>,
    /// Repositories (`owner/name`) the GraphQL API cannot resolve: a query that asks about one
    /// answers no data for its alias and a `NOT_FOUND` error whose path names that alias.
    pub(super) unresolved: RefCell<BTreeSet<String>>,
    /// Every GraphQL request the source sent.
    pub(super) graphql_log: RefCell<Vec<Value>>,
    /// The installation whose token sent each GraphQL request, in order.
    pub(super) graphql_by: RefCell<Vec<u64>>,
    /// Fact queries refused as secondary limits, in order.
    pub(super) fact_throttles: RefCell<Vec<crate::api::github::Throttled>>,
    pub(super) fact_throttle_ordinals: RefCell<BTreeMap<usize, crate::api::github::Throttled>>,
    /// Pre-pass queries refused as secondary limits, in order.
    pub(super) prepass_throttles: RefCell<Vec<crate::api::github::Throttled>>,
    /// Fact queries refused with a token-secret 401 before the fake answers.
    pub(super) fact_unauthorized: RefCell<u32>,
    /// Pre-pass queries refused with a token-secret 401 before the fake answers.
    pub(super) prepass_unauthorized: RefCell<u32>,
    /// How GitHub answers the next pre-pass query sends, in order, after the rate limits of
    /// `prepass_throttles` and before the other knobs: each send takes the first entry left.
    pub(super) prepass_script: RefCell<std::collections::VecDeque<Scripted>>,
    /// When set to `n`, GitHub refuses each pre-pass query with a token-secret 401 until the
    /// source has read the token secret more than `n` times, as it refuses a token the minter
    /// has since replaced.
    pub(super) prepass_refused_until_read: RefCell<Option<usize>>,
    /// The installation whose token sent each pre-pass query GitHub answered, in order.
    pub(super) prepass_answered_by: RefCell<Vec<u64>>,
    /// How many more requests for each URL get no answer before GitHub answers it.
    pub(super) no_answer: RefCell<BTreeMap<String, u32>>,
    /// How many more requests for each URL GitHub refuses with `401`, as it refuses a token from
    /// the token secret that the minter has since replaced.
    pub(super) unauthorized: RefCell<BTreeMap<String, u32>>,
    /// What GitHub answers to each URL it refuses with an HTTP status, as the client reports
    /// that refusal: `GitHub answered <status> <body>, to GET <url>`.
    pub(super) failures: RefCell<BTreeMap<String, String>>,
    /// GETs GitHub refuses with a status, each failing with the error the client gives for it
    /// ([`crate::api::github::refusal`]).
    pub(super) statuses: RefCell<BTreeMap<String, u16>>,
    /// For each time the source read the token secret again, how many reads it had sent then.
    pub(super) tokens_read_at: RefCell<Vec<usize>>,
    /// Refresh calls, one-based, that fail before another request can be sent.
    pub(super) token_read_failures: BTreeSet<usize>,
    /// What the GraphQL API answers of each item (`owner/name#n`) to a fact query.
    pub(super) items: RefCell<BTreeMap<String, Value>>,
    /// What the GraphQL API answers of each pull request's head (`owner/name#n`).
    pub(super) heads: RefCell<BTreeMap<String, Value>>,
    /// What it answers of a pull request's head from the second read on, when GitHub answers
    /// a later read differently: a merge state it had not worked out the first time.
    pub(super) heads_again: RefCell<BTreeMap<String, Value>>,
    /// What the GraphQL API answers to a query for a later page of a head's check contexts, by
    /// pull request (`owner/name#n`) and the page's cursor: `owner/name#n@<cursor>`. A page
    /// with no entry is answered as an item query, without the contexts.
    pub(super) context_pages: RefCell<BTreeMap<String, Value>>,
    /// Errors the GraphQL API answers to every fact query, with no data, when set.
    pub(super) fact_errors: RefCell<Option<Value>>,
    /// Whether the token lacks the check and status permissions.
    pub(super) readiness_limited: bool,
    /// Every line the source logged, oldest first.
    pub(super) logged: RefCell<Vec<Event>>,
    /// What GitHub answers to `GET /repos/<owner>/<name>` for each repository no installation
    /// lists (`owner/name`): a status and a body. A repository with no entry answers `404`.
    pub(super) public: BTreeMap<String, (u16, Value)>,
    /// Rate refusals of public-repository metadata reads.
    pub(super) public_throttles: RefCell<BTreeMap<String, crate::api::github::Throttled>>,
    /// How many more reads of each repository by its name (`owner/name`) lose their answer in
    /// transit, as a gateway error the client tries again.
    pub(super) public_lost: RefCell<BTreeMap<String, u32>>,
    /// Each read of a repository by its name, with the installation whose token read it.
    pub(super) public_reads: RefCell<Vec<(u64, String)>>,
    /// Each page read, with the installation whose token read it.
    pub(super) reads: RefCell<Vec<(u64, String)>>,
    /// Answers GitHub gives one URL in turn, as a listing that changes between two reads: each
    /// read takes the next, and the last one repeats. A URL here is not looked up in `pages`.
    pub(super) queued: RefCell<BTreeMap<String, Vec<Page>>>,
    /// Each rate-limit wait and merge-state pause a governor from [`FakeGithub::governor`] took,
    /// in order, which it records instead of sleeping.
    pub(super) slept: Rc<RefCell<Vec<Duration>>>,
    /// A file the first fact query sent makes a directory, as a disk that stops taking writes
    /// part way through a run: a later write of the file fails, though the run read it at its
    /// start.
    pub(super) unwritable_at_fact_query: RefCell<Option<PathBuf>>,
}

impl FakeGithub {
    /// A governor with `budget` and `floor` that records each wait in `slept` and sleeps none.
    pub(super) fn governor(&self, budget: u32, floor: u32) -> Governor {
        let slept = Rc::clone(&self.slept);
        Governor::with_sleep(budget, floor, move |wait| slept.borrow_mut().push(wait))
    }

    pub(super) fn page(&self, url: &str, page: Page) {
        self.pages.borrow_mut().insert(url.to_owned(), page);
    }

    /// The GraphQL API says the newest change in `repo` is at `newest`, and its default
    /// branch head is commit `NO_HEAD` unless `head_is` says otherwise.
    pub(super) fn changed(&self, repo: &Repo, newest: &str) {
        self.activity.borrow_mut().insert(
            format!("{}/{}", repo.owner, repo.name),
            json!({
                "pushedAt": newest,
                "defaultBranchRef": {"target": {"oid": NO_HEAD, "committedDate": newest}},
                "issues": {"nodes": [{"updatedAt": newest}]},
                "pullRequests": {"nodes": []},
            }),
        );
    }

    /// The GraphQL API says `repo`'s default branch head is `oid`.
    pub(super) fn head_is(&self, repo: &Repo, oid: &str) {
        if let Some(target) = self
            .activity
            .borrow_mut()
            .get_mut(&format!("{}/{}", repo.owner, repo.name))
            .and_then(|node| node.pointer_mut("/defaultBranchRef/target"))
            .and_then(Value::as_object_mut)
        {
            target.insert("oid".to_owned(), Value::String(oid.to_owned()));
        }
    }

    /// The GraphQL API answers a query that asks `asked` (`owner/name`) as GitHub answers
    /// `GET /repos/<asked>` of a repository it names `answered` now, with `id`, private when
    /// `private`, whose default branch is `main`.
    pub(super) fn identify(&self, asked: &str, answered: &str, id: u64, private: bool) {
        self.identities.borrow_mut().insert(
            asked.to_owned(),
            json!({"databaseId": id, "isPrivate": private, "nameWithOwner": answered,
                "defaultBranchRef": {"name": "main"}}),
        );
    }

    /// How many pre-pass queries the source sent, fact queries left out.
    pub(super) fn prepass_queries(&self) -> usize {
        self.graphql_log
            .borrow()
            .iter()
            .filter(|request| !is_fact_query(request))
            .count()
    }

    /// How many repositories each GraphQL request asked about.
    pub(super) fn asked(&self) -> Vec<usize> {
        self.graphql_log
            .borrow()
            .iter()
            .map(|request| {
                request
                    .get("variables")
                    .and_then(Value::as_object)
                    .map_or(0, |variables| variables.len() / 2)
            })
            .collect()
    }

    /// How many fact queries the source sent.
    pub(super) fn fact_queries(&self) -> usize {
        self.graphql_log
            .borrow()
            .iter()
            .filter(|request| is_fact_query(request))
            .count()
    }

    /// The answer to a fact query: each asked item this fake knows, under its alias.
    fn facts(&self, request: &Value) -> Value {
        if let Some(errors) = self.fact_errors.borrow().clone() {
            return json!({"data": null, "errors": errors});
        }
        let query = request
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let heads = query.contains("latestOpinionatedReviews");
        let known = |key: &str| {
            if heads {
                self.heads.borrow().get(key).cloned()
            } else {
                self.items.borrow().get(key).cloned()
            }
        };
        let variable = |name: &str| request.pointer(&format!("/variables/{name}")).cloned();
        let repository = format!(
            "{}/{}",
            variable("o")
                .and_then(|o| o.as_str().map(str::to_owned))
                .unwrap_or_default(),
            variable("n")
                .and_then(|n| n.as_str().map(str::to_owned))
                .unwrap_or_default(),
        );
        // A later page of a head's check contexts, which a query asks for after `after`.
        if let (Some(after), Some(number)) = (
            variable("after").and_then(|after| after.as_str().map(str::to_owned)),
            variable("i0").and_then(|number| number.as_u64()),
        ) {
            let key = format!("{repository}#{number}@{after}");
            if let Some(page) = self.context_pages.borrow().get(&key) {
                return json!({"data": {"repository": {"i0": page}}});
            }
        }
        let mut nodes = serde_json::Map::new();
        for index in 0.. {
            let Some(number) = variable(&format!("i{index}")).and_then(|n| n.as_u64()) else {
                break;
            };
            let key = format!("{repository}#{number}");
            if let Some(node) = known(&key) {
                nodes.insert(format!("i{index}"), node);
            }
            // What a later read of this head answers, once GitHub has worked the merge out.
            if let Some(later) = heads
                .then(|| self.heads_again.borrow_mut().remove(&key))
                .flatten()
            {
                self.heads.borrow_mut().insert(key, later);
            }
        }
        json!({"data": {"repository": nodes}})
    }
}

/// Whether `request` asks for item or head facts rather than when repositories changed.
pub(super) fn is_fact_query(request: &Value) -> bool {
    request.pointer("/variables/o").is_some()
}

impl GithubApi for FakeGithub {
    fn transient_retries(&self) -> &crate::api::client::RetryRun {
        &self.transient_retries
    }

    fn repositories(
        &self,
        installation: u64,
        _on_limit: &mut dyn FnMut(&crate::api::github::Throttled, bool) -> bool,
    ) -> Result<Option<Listing>> {
        self.installations_called.borrow_mut().push(installation);
        if self.throttled.contains(&installation) {
            return Ok(None);
        }
        Ok(Some(Listing {
            repos: self.repos.get(&installation).cloned().unwrap_or_default(),
            without_id: 0,
            complete: true,
        }))
    }

    fn get(&self, installation: u64, url: &str, _: Instant) -> Result<Page> {
        if self.expired_before_send.contains(url) {
            let _reply = crate::api::client::get_read_json_answer(
                "http://127.0.0.1:1/expired",
                "",
                &[],
                &[],
                Instant::now(),
            )?;
            return Err(anyhow!("the fake expired read reached the server"));
        }
        self.get_log.borrow_mut().push(url.to_owned());
        self.reads.borrow_mut().push((installation, url.to_owned()));
        if let Some(left) = self
            .no_answer
            .borrow_mut()
            .get_mut(url)
            .filter(|left| **left > 0)
        {
            *left -= 1;
            return Err(anyhow::Error::new(crate::api::client::NoAnswer(format!(
                "connection closed before message completed, on GET {url}"
            ))));
        }
        if let Some(left) = self
            .unauthorized
            .borrow_mut()
            .get_mut(url)
            .filter(|left| **left > 0)
        {
            *left -= 1;
            return Err(
                anyhow!("GitHub answered 401 Unauthorized Bad credentials, to GET {url}")
                    .context(Unauthorized),
            );
        }
        if let Some(failure) = self.failures.borrow().get(url) {
            return Err(anyhow!("{failure}"));
        }
        if let Some(&status) = self.statuses.borrow().get(url) {
            let status = reqwest::StatusCode::from_u16(status)?;
            return Err(crate::api::github::refusal(
                status,
                &json!({"message": "an example refusal"}),
                url,
            ));
        }
        if let Some(answers) = self.queued.borrow_mut().get_mut(url) {
            if answers.len() > 1 {
                return Ok(answers.remove(0));
            }
            if let Some(last) = answers.first() {
                return Ok(last.clone());
            }
        }
        if let Some(page) = self.pages.borrow().get(url) {
            return Ok(page.clone());
        }
        if let Some((whole, since)) = url.split_once("&since=") {
            if let Some(mut page) = self.pages.borrow().get(whole).cloned() {
                let since = at(&since.replace("%3A", ":"))?;
                page.items.retain(|item| {
                    super::super::records::comment_time(item).is_some_and(|at| at >= since)
                });
                return Ok(page);
            }
        }
        // A ruleset read the test does not answer finds no rules endpoint (`404`), so the
        // branch's classic protection rule decides.
        if url.contains("/rules/branches/") {
            return Ok(Page {
                kind: PageKind::Missing,
                ..Page::default()
            });
        }
        Err(anyhow!("no fake page for {url}"))
    }

    fn repository(
        &self,
        installation: u64,
        owner: &str,
        name: &str,
        _: Instant,
    ) -> Result<RepositoryRead> {
        let full_name = format!("{owner}/{name}");
        self.public_reads
            .borrow_mut()
            .push((installation, full_name.clone()));
        if let Some(refusal) = self.public_throttles.borrow_mut().remove(&full_name) {
            return Err(anyhow::Error::new(refusal));
        }
        if let Some(left) = self
            .public_lost
            .borrow_mut()
            .get_mut(&full_name)
            .filter(|left| **left > 0)
        {
            *left -= 1;
            return Err(lost_in_transit());
        }
        let Some((status, body)) = self.public.get(&full_name) else {
            return Ok(RepositoryRead::Refused(reqwest::StatusCode::NOT_FOUND));
        };
        let code = reqwest::StatusCode::from_u16(*status)?;
        Ok(match status {
            200 => {
                let answered = body
                    .get("full_name")
                    .and_then(Value::as_str)
                    .and_then(|full| full.split_once('/'))
                    .context("the fake answer names the repository")?;
                RepositoryRead::Found {
                    repo: Repo {
                        id: body.get("id").and_then(Value::as_u64).context("an id")?,
                        owner: answered.0.to_owned(),
                        name: answered.1.to_owned(),
                        default_branch: "main".to_owned(),
                    },
                    private: body.get("private").and_then(Value::as_bool) == Some(true),
                }
            }
            _ if crate::api::github::refuses(code) => RepositoryRead::Refused(code),
            _ => RepositoryRead::Unanswered(format!("GitHub answered {status}")),
        })
    }

    fn graphql(&self, installation: u64, request: &Value, _: Instant) -> Result<Value> {
        self.graphql_log.borrow_mut().push(request.clone());
        self.graphql_by.borrow_mut().push(installation);
        if is_fact_query(request) {
            if let Some(path) = self.unwritable_at_fact_query.borrow_mut().take() {
                if path.is_file() {
                    std::fs::remove_file(&path)?;
                }
                std::fs::create_dir(&path)
                    .with_context(|| format!("making {} a directory", path.display()))?;
            }
            let ordinal = self.fact_queries();
            if let Some(refusal) = self.fact_throttle_ordinals.borrow_mut().remove(&ordinal) {
                return Err(anyhow::Error::new(refusal));
            }
            let mut remaining = self.fact_unauthorized.borrow_mut();
            if *remaining > 0 {
                *remaining -= 1;
                return Err(anyhow!("GitHub answered 401 Unauthorized").context(Unauthorized));
            }
            let mut limits = self.fact_throttles.borrow_mut();
            if !limits.is_empty() {
                return Err(anyhow::Error::new(limits.remove(0)));
            }
            return Ok(self.facts(request));
        }
        let mut limits = self.prepass_throttles.borrow_mut();
        if !limits.is_empty() {
            return Err(anyhow::Error::new(limits.remove(0)));
        }
        let scripted = self.prepass_script.borrow_mut().pop_front();
        if let Some(error) = scripted.and_then(Scripted::error) {
            return Err(error);
        }
        if let Some(body) = scripted.and_then(Scripted::body) {
            return Ok(body);
        }
        let mut remaining = self.prepass_unauthorized.borrow_mut();
        if *remaining > 0 {
            *remaining -= 1;
            return Err(anyhow!("GitHub answered 401 Unauthorized").context(Unauthorized));
        }
        drop(remaining);
        if self
            .prepass_refused_until_read
            .borrow()
            .is_some_and(|read| self.tokens_read_at.borrow().len() <= read)
        {
            return Err(refused_token());
        }
        self.prepass_answered_by.borrow_mut().push(installation);
        let variables = request
            .get("variables")
            .and_then(Value::as_object)
            .context("the request names variables")?;
        let query = request
            .get("query")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let mut data = serde_json::Map::new();
        let mut errors = Vec::new();
        for index in 0..variables.len() / 2 {
            let name = |prefix: &str| {
                variables
                    .get(&format!("{prefix}{index}"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let full = format!("{}/{}", name("o"), name("n"));
            if self.unresolved.borrow().contains(&full) {
                errors.push(json!({"type": "NOT_FOUND", "path": [format!("r{index}")],
                    "message": format!("Could not resolve to a Repository with the name '{full}'.")}));
                continue;
            }
            let node = self.activity.borrow().get(&full).cloned();
            // GitHub answers only the fields a query asks for.
            let identity = self
                .identities
                .borrow()
                .get(&full)
                .filter(|_| query.contains("databaseId"))
                .cloned();
            if let Some(node) = merged(node, identity) {
                data.insert(format!("r{index}"), node);
            }
        }
        let mut answer = json!({ "data": data });
        let errors = match self.graphql_errors.borrow().clone() {
            Some(set) => Some(set),
            None if errors.is_empty() => None,
            None => Some(Value::Array(errors)),
        };
        if let (Some(errors), Some(fields)) = (errors, answer.as_object_mut()) {
            fields.insert("errors".to_owned(), errors);
        }
        Ok(answer)
    }

    fn read_tokens_again(&self) -> Result<()> {
        let sent = self.get_log.borrow().len();
        self.tokens_read_at.borrow_mut().push(sent);
        if self
            .token_read_failures
            .contains(&self.tokens_read_at.borrow().len())
        {
            return Err(anyhow!("token secret unavailable"));
        }
        Ok(())
    }

    fn readiness_limited(&self, _installation: u64) -> bool {
        self.readiness_limited
    }
}

/// How GitHub answers one pre-pass query send.
#[derive(Clone, Copy, Debug)]
pub(super) enum Scripted {
    /// The answer is lost in transit, as a gateway error.
    Lost,
    /// GitHub refuses the token with a 401.
    Refused,
    /// GitHub refuses the send with a rate limit a run waits out.
    Limited,
    /// GitHub refuses the send because the installation's GraphQL rate limit is spent
    /// (remaining 0).
    Spent,
    /// GitHub answers the send with a `200` whose error says the installation's GraphQL rate
    /// limit is spent, as it answers a query past that limit.
    RateLimited,
    /// GitHub answers the send as it answers a send the script does not name.
    Answered,
}

impl Scripted {
    /// The error GitHub answers the send with, or `None` when it answers the send.
    fn error(self) -> Option<anyhow::Error> {
        match self {
            Self::Lost => Some(lost_in_transit()),
            Self::Refused => Some(refused_token()),
            Self::Limited => Some(anyhow::Error::new(crate::api::github::Throttled {
                status: 403,
                retry_after: Some(Duration::ZERO),
                remaining: Some(4000),
                resource: None,
            })),
            Self::Spent => Some(anyhow::Error::new(crate::api::github::Throttled {
                status: 403,
                retry_after: None,
                remaining: Some(0),
                resource: None,
            })),
            Self::RateLimited | Self::Answered => None,
        }
    }

    /// The body GitHub answers the send with when the script names it, or `None`.
    fn body(self) -> Option<Value> {
        match self {
            Self::RateLimited => Some(serde_json::json!({
                "data": null,
                "errors": [{
                    "type": "RATE_LIMITED",
                    "message": "API rate limit exceeded for installation ID 1."
                }]
            })),
            _ => None,
        }
    }
}

/// An answer lost in transit, as a gateway error.
fn lost_in_transit() -> anyhow::Error {
    crate::api::client::gateway_error(
        &reqwest::header::HeaderMap::new(),
        anyhow!("GitHub answered 502 Bad Gateway"),
    )
}

/// GitHub's refusal of the token, with a 401.
fn refused_token() -> anyhow::Error {
    anyhow!("GitHub answered 401 Unauthorized").context(Unauthorized)
}

/// One alias's answer: what the GraphQL API says of when a repository changed (`activity`) with
/// what it says of the repository itself (`identity`) merged in, the default branch's fields
/// together; `None` when it says neither.
fn merged(activity: Option<Value>, identity: Option<Value>) -> Option<Value> {
    let Some(Value::Object(identity)) = identity else {
        return activity;
    };
    let mut node = activity.unwrap_or_else(|| json!({}));
    let fields = node.as_object_mut()?;
    for (key, value) in identity {
        match (fields.get_mut(&key), value) {
            (Some(Value::Object(held)), Value::Object(added)) => held.extend(added),
            (_, value) => {
                fields.insert(key, value);
            }
        }
    }
    Some(node)
}

/// A repository with no id: a test that excludes repositories by id gives each its own.
pub(super) fn repo(owner: &str, name: &str) -> Repo {
    Repo {
        id: 0,
        owner: owner.to_owned(),
        name: name.to_owned(),
        default_branch: "main".to_owned(),
    }
}

pub(super) fn page(items: Vec<Value>) -> Page {
    Page {
        items,
        ..Page::default()
    }
}

pub(super) fn at(time: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
}

pub(super) fn request(cursors: BTreeMap<String, String>) -> Result<TestRequest> {
    let window_end = at(WINDOW_END)?;
    let scratch = Rc::new(scratch()?);
    Ok(TestRequest {
        request: FetchRequest {
            protocol: PROTOCOL_VERSION,
            source: SourceRef {
                id: "github".to_owned(),
                kind: "github".to_owned(),
                scheme: "github".to_owned(),
            },
            config: Value::Null,
            window_end,
            backfill_hours: 24,
            cursors,
            discovered: Vec::new(),
            state_dir: scratch.0.clone(),
            exclude: Vec::new(),
        },
        _scratch: scratch,
    })
}

/// The request of the run after `outcome`'s, fifteen minutes later, with the cursors it
/// proposed and the same state directory.
pub(super) fn next_request(earlier: &TestRequest, outcome: &SourceOutcome) -> Result<TestRequest> {
    let mut next = earlier.clone();
    next.window_end = at(LATER_END)?;
    for (stream, result) in &outcome.streams {
        if let Some(cursor) = &result.cursor {
            next.cursors.insert(stream.clone(), cursor.clone());
        }
    }
    Ok(next)
}

/// A live lane whose first row is later than every time these tests use, as a lane is that
/// began after their cursors: each installed repository with a cursor is read by its REST
/// backfill, on every run, and no delivery comes from the lane.
pub(super) struct LaneAfterTheTests;

impl Lane for LaneAfterTheTests {
    fn bounds(&self, _now: DateTime<Utc>) -> Result<Liveness> {
        Ok(Liveness::Live(Window {
            oldest: DateTime::<Utc>::MAX_UTC,
            to: DateTime::<Utc>::MAX_UTC,
        }))
    }

    fn window(
        &self,
        _window: Window,
        _from: DateTime<Utc>,
        _owners: BTreeSet<String>,
    ) -> Result<Batch> {
        Ok(Batch::default())
    }

    fn name(&self) -> &'static str {
        "a lane after the tests"
    }
}

pub(super) fn run(
    api: &FakeGithub,
    request: &TestRequest,
    config: &GithubConfig,
) -> Result<SourceOutcome> {
    run_declaring(api, request, config, None)
}

/// [`run`], with `list_ids` as the value of `CTX_GMAIL_EXCLUDE_LIST_IDS`.
pub(super) fn run_declaring(
    api: &FakeGithub,
    request: &TestRequest,
    config: &GithubConfig,
    list_ids: Option<&str>,
) -> Result<SourceOutcome> {
    run_with(api, request, config, list_ids, &LaneAfterTheTests)
}

/// [`run`], reading `lane`.
pub(super) fn run_reading(
    api: &FakeGithub,
    request: &TestRequest,
    config: &GithubConfig,
    lane: &dyn Lane,
) -> Result<SourceOutcome> {
    run_with(api, request, config, None, lane)
}

fn run_with(
    api: &FakeGithub,
    request: &TestRequest,
    config: &GithubConfig,
    list_ids: Option<&str>,
    lane: &dyn Lane,
) -> Result<SourceOutcome> {
    let installations = installations(config)?;
    let excluded = Excluded {
        ids: excluded_repositories(config, None)?,
        list_ids: declared_list_ids(list_ids),
    };
    let schemes = Schemes::new([]).with_github_grammar([request.source.scheme.clone()]);
    let request_enum = Request::Fetch(request.request.clone());
    let mut session = Session::new(&request_enum, &schemes);
    let mut governor = api.governor(config.request_budget, config.rate_limit_floor);
    let offsets = (
        api.get_log.borrow().len(),
        api.graphql_log.borrow().len(),
        api.logged.borrow().len(),
        api.public_reads.borrow().len(),
    );
    let run = fetch_with_api(
        request,
        config,
        &installations,
        &excluded,
        api,
        lane,
        &mut Out {
            sink: &mut |message| session.accept(message).map(|_| ()),
            log: &mut |event| api.logged.borrow_mut().push(event),
        },
        &mut governor,
    );
    let completed = run.is_ok();
    let outcome = session.finish(run);
    if completed {
        assert_request_counts(api, offsets, config, &outcome)?;
    }
    Ok(outcome)
}

/// Checks the run's `request-counts` lines against what it sent: one line for each stream, a
/// stop named exactly when the stream stopped, the `rest` counts summed over the lines as the
/// pages sent charge them, and `repository` as the reads of a repository `config`'s
/// `public_repositories` does not name, which the outside reader pays for.
fn assert_request_counts(
    api: &FakeGithub,
    (rest_offset, graphql_offset, event_offset, public_offset): (usize, usize, usize, usize),
    config: &GithubConfig,
    outcome: &SourceOutcome,
) -> Result<()> {
    let mut streams = Vec::new();
    let mut rest = BTreeMap::<String, u32>::new();
    let mut items = 0_u64;
    for event in api.logged.borrow().iter().skip(event_offset) {
        if let Event::RequestCounts {
            stream,
            rest: counts,
            graphql_items,
            stopped,
        } = event
        {
            streams.push(stream.clone());
            let outcome = outcome
                .streams
                .get(stream)
                .context("count event names a fetch stream")?;
            assert_eq!(
                stopped.is_none(),
                outcome.status == StreamStatus::Ok && !outcome.stopped,
                "{stream}"
            );
            assert_eq!(
                *stopped == Some("repository-error"),
                outcome.status == StreamStatus::Error,
                "{stream}"
            );
            let counts: BTreeMap<String, u32> =
                serde_json::from_value(serde_json::to_value(counts)?)?;
            for (endpoint, count) in counts {
                *rest.entry(endpoint).or_default() += count;
            }
            items += u64::from(*graphql_items);
        }
    }
    streams.sort();
    assert_eq!(streams, outcome.streams.keys().cloned().collect::<Vec<_>>());
    let repository = rest.remove("repository").unwrap_or(0);
    let listed: BTreeSet<String> = config
        .public_repositories
        .iter()
        .map(|named| format!("{}/{}", named.owner, named.name).to_ascii_lowercase())
        .collect();
    let paid = api
        .public_reads
        .borrow()
        .iter()
        .skip(public_offset)
        .filter(|(_, full_name)| !listed.contains(&full_name.to_ascii_lowercase()))
        .count();
    assert_eq!(repository, u32::try_from(paid)?);
    let mut sent = super::super::RestCounts::default();
    for url in api.get_log.borrow().iter().skip(rest_offset) {
        sent.charge(url);
    }
    assert_eq!(serde_json::to_value(rest)?, serde_json::to_value(sent)?);
    let item_queries = api
        .graphql_log
        .borrow()
        .iter()
        .skip(graphql_offset)
        .filter(|value| {
            value["query"]
                .as_str()
                .is_some_and(|query| query.contains("issueOrPullRequest"))
        })
        .count();
    assert_eq!(items, u64::try_from(item_queries)?);
    Ok(())
}

pub(super) fn stop_label(fake: &FakeGithub, expected: &str) -> Result<Option<&'static str>> {
    let lines = fake.logged.borrow();
    lines
        .iter()
        .find_map(|event| match event {
            Event::RequestCounts {
                stream, stopped, ..
            } if stream == expected => Some(*stopped),
            _ => None,
        })
        .context("missing request-counts line")
}

pub(super) fn config(installations: Vec<u64>, budget: u32, floor: u32) -> GithubConfig {
    GithubConfig {
        installations,
        request_budget: budget,
        repo_budget: super::super::DEFAULT_REPOSITORY_REQUEST_BUDGET,
        rate_limit_floor: floor,
        exclude_repository_ids: Vec::new(),
        person_login: None,
        agent_logins: Vec::new(),
        agent_signatures: Vec::new(),
        facts_query_budget: 60,
        public_repositories: Vec::new(),
        public_repositories_from_events: Vec::new(),
        repository_comment_reads: Vec::new(),
        outside_items: None,
    }
}

/// A GitHub whose installation 1 lists no repository and which shows each of `subjects` as a
/// public repository, as a test of the GraphQL pre-pass needs: the pre-pass asks only about
/// public repositories, since the lane says what changed in an installed one.
pub(super) fn public_github(subjects: &[&Repo]) -> FakeGithub {
    FakeGithub {
        repos: BTreeMap::from([(1, Vec::new())]),
        public: subjects
            .iter()
            .zip(5001_u64..)
            .map(|(subject, id)| {
                let full_name = format!("{}/{}", subject.owner, subject.name);
                let answer = json!({"id": id, "full_name": full_name, "private": false});
                (full_name, (200, answer))
            })
            .collect(),
        ..FakeGithub::default()
    }
}

/// `config`, reading each of `subjects` as a public repository ([`public_github`]).
pub(super) fn reading_public(mut config: GithubConfig, subjects: &[&Repo]) -> Result<GithubConfig> {
    for subject in subjects {
        let full_name = format!("{}/{}", subject.owner, subject.name);
        config.public_repositories.push(Named::parse(&full_name)?);
    }
    Ok(config)
}

pub(super) fn pointers(outcome: &SourceOutcome) -> BTreeSet<String> {
    outcome
        .records
        .iter()
        .map(|record| record.pointer.clone())
        .collect()
}

pub(super) fn issue(number: u64, updated: &str) -> Value {
    json!({
        "number": number,
        "title": format!("Issue {number}"),
        "body": "the issue body",
        "user": {"login": "ada", "id": 1},
        "created_at": updated,
        "updated_at": updated
    })
}

pub(super) fn comment(id: u64, updated: &str) -> Value {
    json!({
        "id": id,
        "body": "a comment",
        "user": {"login": "bob", "id": 2},
        "updated_at": updated
    })
}

pub(super) fn cursor_of(outcome: &SourceOutcome, stream: &str) -> Result<Option<String>> {
    let result = outcome
        .streams
        .get(stream)
        .context("the repository has a stream result")?;
    assert_eq!(result.status, StreamStatus::Ok, "{:?}", result.error);
    Ok(result.cursor.clone())
}

/// Whether `stream`'s successful end says it stopped before it read to the window end.
pub(super) fn stopped_of(outcome: &SourceOutcome, stream: &str) -> Result<bool> {
    let result = outcome
        .streams
        .get(stream)
        .context("the repository has a stream result")?;
    assert_eq!(result.status, StreamStatus::Ok, "{:?}", result.error);
    Ok(result.stopped)
}

/// A repository whose issues listing is empty under both window starts the tests use, and
/// whose default branch has no commit.
pub(super) fn quiet(fake: &FakeGithub, subject: &Repo) {
    let base = api_base();
    for since in [SINCE, WINDOW_END] {
        fake.page(&issues_url(&base, subject, since), page(Vec::new()));
    }
    fake.page(&head_url(&base, subject), page(Vec::new()));
}

pub(super) fn commit(sha: &str, date: &str) -> Value {
    json!({
        "sha": sha,
        "commit": {
            "message": format!("commit {sha}"),
            "author": {"name": "Ada", "date": date},
            "committer": {"date": date}
        },
        "author": {"login": "ada", "id": 1}
    })
}

/// `subject`'s default branch head is `head`.
pub(super) fn branch_at(fake: &FakeGithub, subject: &Repo, head: &Value) {
    fake.page(&head_url(&api_base(), subject), page(vec![head.clone()]));
}

#[test]
fn request_scratch_lives_until_the_last_request_is_dropped() -> Result<()> {
    let first = request(BTreeMap::new())?;
    let path = first.state_dir.clone();
    std::fs::write(path.join("state"), b"state")?;
    let second = next_request(
        &first,
        &SourceOutcome {
            records: Vec::new(),
            streams: BTreeMap::new(),
            warnings: Vec::new(),
            verbatim: None,
            error: None,
            unlisted: false,
            hello: true,
            history: BTreeSet::new(),
        },
    )?;
    drop(first);
    assert!(path.join("state").is_file());
    drop(second);
    assert!(!path.exists());
    Ok(())
}

#[test]
fn request_scratch_is_removed_on_error_and_unwind() -> Result<()> {
    let first = request(BTreeMap::new())?;
    let path = first.state_dir.clone();
    assert!(path.is_dir());
    let result: Result<()> = {
        let _request = first;
        Err(anyhow!("early return"))
    };
    assert!(result.is_err());
    assert!(!path.exists());

    let second = request(BTreeMap::new())?;
    let path = second.state_dir.clone();
    assert!(path.is_dir());
    let result = std::panic::catch_unwind(move || {
        let _request = second;
        std::panic::resume_unwind(Box::new("unwind"));
    });
    assert!(result.is_err());
    assert!(!path.exists());
    Ok(())
}

#[test]
fn request_scratch_skips_an_existing_name() -> Result<()> {
    let parent = scratch()?;
    let next = AtomicUsize::new(0);
    let stale = parent
        .0
        .join(format!("ctx-github-{}-0", std::process::id()));
    std::fs::create_dir(&stale)?;
    std::fs::write(stale.join("keep"), "previous run")?;

    let fresh = scratch_in(&parent.0, &next)?;
    assert_ne!(fresh.0, stale);
    assert_eq!(std::fs::read_to_string(stale.join("keep"))?, "previous run");
    Ok(())
}
