//! Built-in GitHub source: the deployment's GitHub App reads every repository it is installed on.
//!
//! The source reads with a read-only installation token for each installation its configuration
//! or `CTX_GITHUB_INSTALLATIONS` names, and no other installation is touched, so the one
//! organization the spec does not read is never called. It mints each token from the app's key,
//! or reads it from the token secret `CTX_SECRET_GITHUB_TOKENS` names ([`GithubClient`]). One
//! repository is one stream (`github:<owner>/<repo>`) and its cursor is an `updated_at`
//! high-water mark.
//!
//! A public repository that no installation lists is read when `public_repositories` names it,
//! with the first installation's token, as GitHub lets any token read public data ([`public`]):
//! no other token, permission or installation is needed, and no organization is searched.
//!
//! The run guards the App's rate limit, which other clients of the App share, three ways. A
//! GraphQL pre-pass asks, for 50 repositories a query, when each last changed, so a repository
//! with nothing new since its stream's stored time costs no REST request. Request budgets
//! bound the REST reads for the run and for each repository. A floor under GitHub's reported
//! remaining rate limit bounds the reads for each installation. A stopped stream keeps where
//! its feed resumes and the time it is stored through (`<resume>@<stored>`). The next run
//! starts where the whole-run budget stopped, not where a repository used its own budget.

mod activity;
mod collect;
mod comments;
mod cursor_state;
mod events;
mod facts;
mod planning;
mod public;
mod pulls;
mod records;
mod states;
mod watch;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::api::github::{GithubClient, Listing, Page, Repo, RepositoryRead};
use crate::credentials;
use crate::eligibility::{People, PersonRule};
use crate::exclude::Exclusion;

use super::{
    FetchRequest, Message, Op, Request, ResolveRequest, Source, Warning, PROTOCOL_VERSION,
};
use activity::{unchanged_repositories, Asked};
pub(crate) use collect::RunLimit;
use collect::{
    collect_repo, held_after_limit, Collected, Governor, Hold, Reader, RepositoryReadMissing, Stop,
};
pub(crate) use cursor_state::rewind_cursor;
use cursor_state::{Position, State};
pub use events::{
    Event, RequestLine, RequestTo, RequestVerdict, RestCounts, Unread, UnreadReason, Why,
};
use facts::{follow_items, Facts, FactsBudget, FactsRun, Followed};
use planning::{declared_list_ids, hold_unreached, plan, Planned};
pub(crate) use public::open_requests_in_run;
pub use public::{open_requests, OpenRequests};
pub use pulls::Wait;
use records::stream_id;
pub(crate) use watch::record_item;
use watch::Watch;
pub use watch::{github_item, seed_watch};

/// The operations this source's hello declares, for a fetch and a resolve alike: it fetches,
/// and resolves nothing live.
pub(super) const OPS: &[Op] = &[Op::Fetch];

/// The installations to read, one id per comma, when the configuration names none.
const INSTALLATIONS_ENV: &str = "CTX_GITHUB_INSTALLATIONS";
/// GitHub's ids of repositories the source never reads, one per comma, added to the
/// configuration's `exclude_repository_ids`.
pub(super) const EXCLUDE_REPOSITORY_IDS_ENV: &str = "CTX_GITHUB_EXCLUDE_REPOSITORY_IDS";
/// How many paid requests one run may spend before it holds every unfinished cursor.
const DEFAULT_REQUEST_BUDGET: u32 = 600;
/// How many paid requests a fetch may spend on one repository's stream in a run.
const DEFAULT_REPOSITORY_REQUEST_BUDGET: u32 = 200;
/// A run stops reading an installation once GitHub reports its `core` rate limit under this.
const DEFAULT_RATE_FLOOR: u32 = 2000;
/// How many GraphQL fact queries one run may send under the eligibility rule.
const DEFAULT_FACTS_QUERIES: u32 = 60;

/// Built-in source for GitHub issues, pull requests, reviews, comments, and commits.
pub struct GithubSource;

impl GithubSource {
    /// Creates a GitHub source that acts as the deployment's GitHub App.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for GithubSource {
    fn default() -> Self {
        Self::new()
    }
}

impl Source for GithubSource {
    fn run(&self, request: &Request, sink: &mut dyn FnMut(Message) -> Result<()>) -> Result<()> {
        run_with_limit(request, sink, &mut RunLimit::default())
    }
}

pub(crate) fn run_with_limit(
    request: &Request,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    limit: &mut RunLimit,
) -> Result<()> {
    match request {
        Request::Fetch(request) => {
            let config = parse_config(&request.config)?;
            let installations = installations(&config)?;
            let excluded = excluded(&config)?;
            let client = GithubClient::load(&credentials::Config::new())?;
            limit.govern(config.request_budget, config.rate_limit_floor, |governor| {
                fetch_with_api(
                    request,
                    &config,
                    &installations,
                    &excluded,
                    &client,
                    &mut Out {
                        sink,
                        log: &mut |event| eprintln!("{}", event.line()),
                    },
                    governor,
                )
            })
        }
        Request::Resolve(request) => emit_resolve_hello(request, sink),
    }
}

/// What the source needs from GitHub, so a test can supply its own.
trait GithubApi {
    /// Gets a read-only token for `installation`, minted or read from the token secret, and
    /// lists the repositories it covers, or `None` when GitHub refused that to protect a rate
    /// limit.
    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&crate::api::github::Throttled, bool) -> bool,
    ) -> Result<Option<Listing>>;
    /// `GET url` with `installation`'s token. With a token secret, a `401` is an error carrying
    /// [`crate::api::github::Unauthorized`].
    fn get(&self, installation: u64, url: &str) -> Result<Page>;
    /// Posts one GraphQL request with `installation`'s token and returns GitHub's answer.
    fn graphql(&self, installation: u64, request: &Value) -> Result<Value>;
    /// Reads the repository `owner/name` with `installation`'s token, as a repository
    /// `public_repositories` names is read.
    fn repository(&self, installation: u64, owner: &str, name: &str) -> Result<RepositoryRead>;
    /// Reads the token secret again, after GitHub refused one of its tokens; with an app key,
    /// does nothing.
    fn read_tokens_again(&self) -> Result<()>;
    fn readiness_limited(&self, _installation: u64) -> bool {
        false
    }
}

impl GithubApi for GithubClient {
    fn repositories(
        &self,
        installation: u64,
        on_limit: &mut dyn FnMut(&crate::api::github::Throttled, bool) -> bool,
    ) -> Result<Option<Listing>> {
        Self::repositories(self, installation, on_limit)
    }

    fn get(&self, installation: u64, url: &str) -> Result<Page> {
        self.get_page(installation, url)
    }

    fn graphql(&self, installation: u64, request: &Value) -> Result<Value> {
        Self::graphql(self, installation, request)
    }

    fn repository(&self, installation: u64, owner: &str, name: &str) -> Result<RepositoryRead> {
        Self::repository(self, installation, owner, name)
    }

    fn read_tokens_again(&self) -> Result<()> {
        Self::read_tokens_again(self)
    }

    fn readiness_limited(&self, installation: u64) -> bool {
        Self::readiness_limited(self, installation)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GithubConfig {
    /// Installation ids to read; when empty the environment names them.
    #[serde(default)]
    installations: Vec<u64>,
    /// Paid requests one run may spend.
    #[serde(default = "default_budget")]
    request_budget: u32,
    /// Paid requests each repository's stream may spend in a fetch.
    #[serde(
        default = "default_repository_budget",
        rename = "repository_request_budget"
    )]
    repo_budget: u32,
    /// A run stops reading an installation once GitHub reports its `core` rate limit under
    /// this.
    #[serde(default = "default_floor")]
    rate_limit_floor: u32,
    /// GitHub's ids of repositories never read, whatever GitHub calls them now.
    #[serde(default)]
    exclude_repository_ids: Vec<u64>,
    /// The person whose work the eligibility rule keeps ([`crate::eligibility`]); the rule is
    /// off while it is unset.
    #[serde(default)]
    person_login: Option<String>,
    /// Logins that are agents, `*` standing for any run of characters.
    #[serde(default)]
    agent_logins: Vec<String>,
    /// GraphQL fact queries one run may send under the eligibility rule.
    #[serde(default = "default_facts_queries")]
    facts_query_budget: u32,
    /// Public repositories no installation lists, each read with the first installation's
    /// token as an installed one is read.
    #[serde(default)]
    public_repositories: Vec<public::Named>,
    #[serde(default)]
    comment_reads: CommentReads,
    #[serde(default)]
    comment_repositories: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
enum CommentReads {
    #[default]
    Item,
    Repository,
}

/// What the source does under the eligibility rule: whose review requests and assignments it
/// reads, and how many fact queries one run may send for them.
pub(super) struct SourceRule {
    pub(super) people: People,
    pub(super) facts_query_budget: u32,
}

impl GithubConfig {
    fn reads_repository_comments(&self, repo: &Repo) -> bool {
        self.comment_reads == CommentReads::Repository
            && self.comment_repositories.iter().any(|entry| {
                entry.split_once('/').is_some_and(|(owner, name)| {
                    owner.eq_ignore_ascii_case(&repo.owner) && name.eq_ignore_ascii_case(&repo.name)
                })
            })
    }

    /// The eligibility rule this source runs under, when `person_login` names a person.
    fn rule(&self) -> Result<Option<SourceRule>> {
        self.person_login
            .as_ref()
            .map(|person_login| {
                let rule = PersonRule {
                    person_login: person_login.clone(),
                    agent_logins: self.agent_logins.clone(),
                };
                Ok(SourceRule {
                    people: rule.people()?,
                    facts_query_budget: self.facts_query_budget,
                })
            })
            .transpose()
    }
}

const fn default_budget() -> u32 {
    DEFAULT_REQUEST_BUDGET
}

const fn default_repository_budget() -> u32 {
    DEFAULT_REPOSITORY_REQUEST_BUDGET
}

const fn default_floor() -> u32 {
    DEFAULT_RATE_FLOOR
}

const fn default_facts_queries() -> u32 {
    DEFAULT_FACTS_QUERIES
}

pub(super) fn parse_config(value: &Value) -> Result<GithubConfig> {
    if value.is_null() {
        return Ok(GithubConfig {
            installations: Vec::new(),
            request_budget: DEFAULT_REQUEST_BUDGET,
            repo_budget: DEFAULT_REPOSITORY_REQUEST_BUDGET,
            rate_limit_floor: DEFAULT_RATE_FLOOR,
            exclude_repository_ids: Vec::new(),
            person_login: None,
            agent_logins: Vec::new(),
            facts_query_budget: DEFAULT_FACTS_QUERIES,
            public_repositories: Vec::new(),
            comment_reads: CommentReads::Item,
            comment_repositories: Vec::new(),
        });
    }
    let config = GithubConfig::deserialize(value).context("parsing GitHub source configuration")?;
    if config.repo_budget == 0 {
        bail!("repository_request_budget must be at least 1");
    }
    for entry in &config.comment_repositories {
        public::Named::parse(entry).context("parsing comment_repositories")?;
    }
    if config.comment_reads == CommentReads::Repository && config.comment_repositories.is_empty() {
        bail!("comment_reads = \"repository\" needs a nonempty comment_repositories allowlist");
    }
    Ok(config)
}

/// Checks that `stream` has the shape of a repository's stream, `github:<owner>/<name>`
/// ([`records::stream_id`]). Which repositories the source reads it learns as it fetches. A
/// rewind hands each stream a cursor whose issues feed resumes at the rewind's time and that
/// keeps the head the stream held, so its commits are read since that time and then compared
/// from that head ([`rewind_cursor`]).
pub(super) fn check_rewind_stream(stream: &str) -> Result<()> {
    let repository = stream
        .strip_prefix("github:")
        .and_then(|repository| repository.split_once('/'));
    let well_formed = repository.is_some_and(|(owner, name)| {
        !owner.is_empty()
            && !name.is_empty()
            && !name.contains('/')
            && !stream.contains(char::is_whitespace)
    });
    if well_formed {
        return Ok(());
    }
    bail!("a github source's streams are github:<owner>/<name>, not {stream}")
}

/// The installations to read: the configuration's list, or the environment's.
fn installations(config: &GithubConfig) -> Result<Vec<u64>> {
    if !config.installations.is_empty() {
        return Ok(config.installations.clone());
    }
    let raw = std::env::var(INSTALLATIONS_ENV).map_err(|_| {
        anyhow!("set {INSTALLATIONS_ENV} to the GitHub App installation ids to read")
    })?;
    let mut ids = Vec::new();
    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed
            .parse::<u64>()
            .with_context(|| format!("parsing installation id {trimmed}"))?;
        ids.push(id);
    }
    if ids.is_empty() {
        bail!("{INSTALLATIONS_ENV} names no installations");
    }
    Ok(ids)
}

/// The repositories the source never reads, by GitHub's id of each: the configuration's
/// `exclude_repository_ids` and those `environment`, the value of
/// [`EXCLUDE_REPOSITORY_IDS_ENV`], names. Both lists apply, so neither can take a repository
/// off the other.
fn excluded_repositories(
    config: &GithubConfig,
    environment: Option<&str>,
) -> Result<BTreeSet<u64>> {
    let mut ids = config
        .exclude_repository_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>();
    for part in environment.into_iter().flat_map(|value| value.split(',')) {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let id = trimmed.parse::<u64>().with_context(|| {
            format!(
                "{EXCLUDE_REPOSITORY_IDS_ENV} names {trimmed:?}, which is no GitHub repository id"
            )
        })?;
        ids.insert(id);
    }
    Ok(ids)
}

/// What a run that reads GitHub excludes: the repositories by id, which need the content net
/// turned on ([`super::content_net::require`]), and the List-IDs of the Gmail source.
fn excluded(config: &GithubConfig) -> Result<Excluded> {
    let ids = excluded_repositories(
        config,
        super::environment(EXCLUDE_REPOSITORY_IDS_ENV)?.as_deref(),
    )?;
    if !ids.is_empty() {
        super::content_net::require("exclude_repository_ids or CTX_GITHUB_EXCLUDE_REPOSITORY_IDS")?;
    }
    let list_ids =
        declared_list_ids(super::environment(super::gmail::EXCLUDE_LIST_IDS_ENV)?.as_deref());
    Ok(Excluded { ids, list_ids })
}

fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: OPS.to_vec(),
        verbatim: false,
        streams: Vec::new(),
        unlisted: false,
    })
}

/// The repositories the deployment excludes by id, and the List-IDs its Gmail source excludes,
/// lowercased, which a renamed repository's mail needs.
#[derive(Default)]
struct Excluded {
    ids: BTreeSet<u64>,
    list_ids: BTreeSet<String>,
}

/// Where a fetch's output goes: the protocol's messages (`sink`), and beside them, one JSON
/// object a line on standard error, the lines the source logs ([`Event`]).
struct Out<'a> {
    sink: &'a mut dyn FnMut(Message) -> Result<()>,
    log: &'a mut dyn FnMut(Event),
}

/// What the run's fact reads start from under the eligibility rule: the watch list the last
/// run left, which brings back each pull request still waiting on the person, and the run's
/// budget of fact queries. Without the rule nothing is read and `watch.json` is never written.
/// A watch list that cannot be read is kept as it is, with a warning, and the run holds the
/// cursor of each stream it reads ([`Facts::Held`]).
fn facts_run<'a>(
    rule: Option<&'a SourceRule>,
    request: &FetchRequest,
    out: &mut Out<'_>,
) -> Result<Facts<'a>> {
    let Some(rule) = rule else {
        return Ok(Facts::Off);
    };
    let watch = match Watch::load(&request.state_dir) {
        Ok(watch) => watch,
        Err(error) => {
            let gap = Unread::new(None, UnreadReason::UnreadWatchList, None);
            // The reader's words can quote the file, which names repositories, so only the job
            // log carries them.
            let unread = |cause: &str| {
                gap.warning(&format!(
                    concat!(
                        "; {} could not be read; its contents are preserved, no item facts are ",
                        "read this run, and each stream read holds its cursor for the next ",
                        "fetch{}"
                    ),
                    request.state_dir.join(watch::WATCH_FILE).display(),
                    cause
                ))
            };
            (out.sink)(
                Warning::new(unread(""))
                    .with_detail(unread(&format!(": {error:#}")))
                    .into_message(None),
            )?;
            (out.log)(Event::FactsUnread(gap));
            return Ok(Facts::Held);
        }
    };
    Ok(Facts::Read(FactsRun {
        rule,
        budget: FactsBudget(rule.facts_query_budget),
        watch,
        first_unread: None,
        rules: BTreeMap::new(),
    }))
}

/// Reads every repository the installations list, a stream each. Under the eligibility rule,
/// each set of facts the run leaves unread is logged (`out.log`) beside its warning.
fn fetch_with_api<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    out: &mut Out<'_>,
    governor: &mut Governor,
) -> Result<()> {
    let Planned {
        repos,
        public_ids,
        withheld,
        any_throttled,
        listing_unread,
        streams,
        unreached,
        mut state,
    } = plan(
        request,
        config,
        installations,
        excluded,
        api,
        out.sink,
        governor,
    )?;
    let rule = config.rule()?;
    let asked = rule.as_ref().map_or(Asked::All, |_| Asked::ItemsOnly);
    let unchanged =
        unchanged_repositories(&repos, request, &state, api, out.sink, asked, governor)?;
    if rule.is_some() {
        for gap in listing_unread {
            (out.log)(Event::FactsUnread(gap));
        }
    }
    let exclusion = rule_exclusion(request, rule.is_some())?;
    let hold = Hold {
        request,
        exclusion: &exclusion,
        ruled: rule.is_some(),
    };
    let mut facts = facts_run(rule.as_ref(), request, out)?;
    // The run starts at the repository the last run's budget stopped at and goes round, so the
    // budget reaches every repository in turn rather than the same ones first on every run. A
    // repository its installation's rate floor or GitHub's throttle held does not move that
    // start: its installation's next answer decides when it is read, and a start pinned to it
    // would read the other installations from their first repository on every run. A point in
    // an installation that did not answer this run is kept for the run that reads it.
    let previous = state.first.take();
    let start = starting_repository(&repos, facts.run().map(|run| &*run), previous.as_deref());
    // A start at a repository the deployment excludes is no start: that repository is not read.
    let unplanned = previous.filter(|first| !streams.contains(first) && !withheld.contains(first));
    let first_stopped = read_repositories(
        &RepositoryPass {
            repos: &repos,
            public_ids: &public_ids,
            unchanged: &unchanged,
            start,
            repo_budget: config.repo_budget,
            config,
        },
        &hold,
        api,
        governor,
        &mut state,
        &mut facts,
        out,
    )?;
    for stream in &unreached {
        log_request_counts(
            out,
            stream,
            RestCounts::default(),
            0,
            Some("repository-unreached"),
        );
    }
    hold_unreached(request, &exclusion, unreached, &mut state, out.sink)?;
    state.first = first_stopped.or(unplanned);
    finish_source_run(
        state,
        &withheld,
        &streams,
        any_throttled,
        facts,
        &request.state_dir,
    )
}

struct RepositoryPass<'a> {
    repos: &'a [(u64, Repo)],
    public_ids: &'a BTreeSet<u64>,
    unchanged: &'a BTreeMap<String, Option<String>>,
    start: usize,
    repo_budget: u32,
    config: &'a GithubConfig,
}

fn read_repositories<C: GithubApi + ?Sized>(
    pass: &RepositoryPass<'_>,
    hold: &Hold<'_>,
    api: &C,
    governor: &mut Governor,
    state: &mut State,
    facts: &mut Facts<'_>,
    out: &mut Out<'_>,
) -> Result<Option<String>> {
    let mut first_stopped = None;
    // Every installation is listed before any repository is read. A token from the listing
    // may be old by now, so each installation's reads start from the secret's newest version.
    let mut reading = None;
    let mut missing = MissingReads::new();
    let request = hold.request;
    for (installation, repo) in pass
        .repos
        .iter()
        .cycle()
        .skip(pass.start)
        .take(pass.repos.len())
    {
        let stream = stream_id(repo);
        let kept = state.skip(&stream, request.cursors.get(&stream).map(String::as_str));
        let mut reader = Reader::for_repository(api, *installation, governor, pass.repo_budget);
        reader.repository_comments = pass.config.reads_repository_comments(repo);
        let blocked = reader.stop_reason();
        let head = pass
            .unchanged
            .get(&stream)
            .filter(|_| !reader.repository_comments);
        let watched = if blocked.is_none() {
            watched_items(facts, &stream)
        } else {
            Vec::new()
        };
        let result = if let Some(reason) = blocked {
            held_after_limit(hold, repo, kept, reason, None)
        } else if let Some(head) = head {
            Ok(unchanged_stream(
                head.clone(),
                request,
                facts.run(),
                repo,
                &mut reader,
            ))
        } else {
            let fresh = if reading == Some(*installation) {
                Ok(())
            } else {
                api.read_tokens_again()
                    .inspect(|()| reading = Some(*installation))
            };
            fresh.and_then(|()| {
                collect_repo(repo, request, hold.exclusion, kept, facts, &mut reader)
            })
        };
        let counts = (reader.rest_counts, reader.graphql_items);
        let collected = match result {
            Err(error) if !pass.public_ids.contains(&repo.id) => {
                match error.downcast::<RepositoryReadMissing>() {
                    Ok(error) => {
                        state.unsettle(&stream);
                        missing.entry(*installation).or_default().push(MissingRead {
                            id: repo.id,
                            stream,
                            error,
                            counts,
                        });
                        continue;
                    }
                    Err(error) => Err(error),
                }
            }
            result => result,
        };
        let limited = reader.stop_reason();
        let collected = match (blocked, limited) {
            (None, Some(reason)) => {
                restore_watched(facts, &stream, &watched);
                held_after_limit(hold, repo, kept, reason, collected.ok())
            }
            _ => collected,
        };
        let facts_held = blocked.is_none() && matches!(facts, Facts::Held);
        note_comment_hold(state, &stream, reader.comment_fallback, &collected, out);
        let stopped = request_stop(&collected, limited, facts_held);
        log_request_counts(out, &stream, counts.0, counts.1, stopped);
        if head.is_some() && blocked.is_none() {
            let collected = collected?;
            emit_unchanged(out, state, &stream, collected, facts_held)?;
            continue;
        }
        mark_stream_state(state, &stream, &collected, facts_held, &mut first_stopped);
        emit_repository(&stream, collected, facts_held, out)?;
    }
    finish_missing_reads(missing, api, governor, state, facts, out)?;
    Ok(first_stopped)
}

fn note_comment_hold(
    state: &mut State,
    stream: &str,
    fallback: Option<(chrono::DateTime<chrono::Utc>, usize)>,
    result: &Result<Collected>,
    out: &mut Out<'_>,
) {
    if let Some((second, count_at_least)) = fallback {
        let held = state
            .comment_holds
            .entry(stream.to_owned())
            .or_insert((second, 0));
        if held.0 != second {
            *held = (second, 0);
        }
        held.1 = held.1.saturating_add(1);
        if held.1 > 3 {
            eprintln!(
                "github: repository-comment-second-held: {stream} at {second}, held for {} fetches",
                held.1
            );
        }
        (out.log)(Event::RepositoryCommentFallback {
            stream: stream.to_owned(),
            second: cursor_state::rfc3339(second),
            count_at_least,
            runs_held: held.1,
        });
    } else if result
        .as_ref()
        .is_ok_and(|collected| collected.stop.is_none() && !collected.facts_left)
    {
        state.comment_holds.remove(stream);
    }
}

fn emit_unchanged(
    out: &mut Out<'_>,
    state: &mut State,
    stream: &str,
    collected: Collected,
    facts_held: bool,
) -> Result<()> {
    if collected.stop.is_some() {
        state.unsettle(stream);
    } else {
        state.settle(stream, &collected.cursor);
    }
    state.note_skip(stream, &collected.cursor, collected.skip);
    emit_repository(stream, Ok(collected), facts_held, out)
}

fn request_stop(
    result: &Result<Collected>,
    blocked: Option<UnreadReason>,
    facts_held: bool,
) -> Option<&'static str> {
    let Ok(read) = result else {
        return Some("repository-error");
    };
    blocked.map(UnreadReason::name).or_else(|| {
        read.stop
            .map(Stop::count_reason)
            .or_else(|| (read.facts_left || facts_held).then_some("facts-unread"))
    })
}

fn log_request_counts(
    out: &mut Out<'_>,
    stream: &str,
    rest: RestCounts,
    graphql_items: u32,
    stopped: Option<&'static str>,
) {
    (out.log)(Event::RequestCounts {
        stream: stream.to_owned(),
        rest,
        graphql_items,
        stopped,
    });
}

type MissingReads = BTreeMap<u64, Vec<MissingRead>>;

struct MissingRead {
    id: u64,
    stream: String,
    error: RepositoryReadMissing,
    counts: (RestCounts, u32),
}

/// Recheck an installation once, after its other reads. A 404 alone does not prove absence.
fn finish_missing_reads<C: GithubApi + ?Sized>(
    missing: MissingReads,
    api: &C,
    governor: &mut Governor,
    state: &mut State,
    facts: &mut Facts<'_>,
    out: &mut Out<'_>,
) -> Result<()> {
    for (installation, failures) in missing {
        let absent = match Reader::new(api, installation, governor).repositories() {
            Ok(Some(listing)) => listing.absence_check(),
            Ok(None) => Err(anyhow!(
                "could not read the repository list again within GitHub's rate limit"
            )),
            Err(error) => Err(error.context("reading the repository list again failed")),
        };
        for MissingRead {
            id,
            stream,
            error,
            counts: (rest, graphql_items),
        } in failures
        {
            let retired = absent.as_ref().is_ok_and(|absent| absent(id));
            let stopped = if retired {
                "repository-retired"
            } else {
                "repository-error"
            };
            log_request_counts(out, &stream, rest, graphql_items, Some(stopped));
            if retired {
                state.forget(&stream);
                if let Some(facts) = facts.run() {
                    facts.watch.forget_stream(&stream);
                    if facts
                        .first_unread
                        .as_ref()
                        .is_some_and(|(pending, _)| pending == &stream)
                    {
                        facts.first_unread = None;
                    }
                }
                (out.log)(Event::RepositoryRetired {
                    stream: stream.clone(),
                });
                (out.sink)(Message::StreamRetired { stream })?;
            } else {
                let why = match &absent {
                    Ok(_) => format!("the second listing still lists repository ID {id}"),
                    Err(error) => format!("{error:#}"),
                };
                let error = anyhow!(
                    "{error}; could not confirm GitHub stream retirement for installation {installation}: {why}"
                );
                emit_repository(&stream, Err(error), matches!(facts, Facts::Held), out)?;
            }
        }
    }
    Ok(())
}

/// `cursor`, the one a GitHub source whose pointers are under `scheme` was given for `stream`,
/// as a window may hold it: without the issue it resumes after when a pattern of `exclusion`
/// names that issue, as the source holds it. The fetch writes this as the stream's
/// `cursor_used`, and writes none for a cursor this build cannot read, which could name an
/// issue a pattern names.
pub(crate) fn cursor_in_window(
    stream: &str,
    cursor: &str,
    scheme: &str,
    exclusion: &Exclusion,
) -> Option<String> {
    let repository = stream.strip_prefix("github:").unwrap_or(stream);
    collect::cursor_in_window(cursor, |number| {
        collect::excludes_issue(exclusion, scheme, repository, number)
    })
}

/// The deployment's exclusions and, under the eligibility rule, every commit under the source's
/// scheme, which the rule leaves unread. The source's scheme is a GitHub source's, so its
/// pointers are named in any case ([`Exclusion::with_github_schemes`]).
fn rule_exclusion(request: &FetchRequest, ruled: bool) -> Result<Exclusion> {
    let commits = ruled.then(|| format!("{}:*@*", request.source.scheme));
    Ok(Exclusion::from_parts(&request.exclude, commits.as_deref())?
        .with_github_schemes([request.source.scheme.clone()]))
}

fn watched_items(facts: &mut Facts<'_>, stream: &str) -> Vec<u64> {
    facts
        .run()
        .map(|facts| facts.watch.items(stream).collect())
        .unwrap_or_default()
}

/// A held stream drops its records, so items watched before the read must be revisited.
fn restore_watched(facts: &mut Facts<'_>, stream: &str, watched: &[u64]) {
    if let Some(facts) = facts.run() {
        for &number in watched {
            facts.watch.keep(stream, number);
        }
    }
}

fn finish_source_run(
    mut state: State,
    withheld: &BTreeSet<String>,
    streams: &[String],
    any_throttled: bool,
    facts: Facts<'_>,
    state_dir: &std::path::Path,
) -> Result<()> {
    for stream in withheld {
        state.unsettle(stream);
    }
    if !any_throttled {
        state.retain(streams);
    }
    if let Facts::Read(facts) = facts {
        facts.finish((!any_throttled).then_some(streams), state_dir)?;
    }
    state.save(state_dir)
}

fn mark_stream_state(
    state: &mut State,
    stream: &str,
    collected: &Result<Collected>,
    facts_held: bool,
    first_stopped: &mut Option<String>,
) {
    match collected {
        Ok(collected) if collected.stop.is_none() && collected.held == 0 && !facts_held => {
            state.settle(stream, &collected.cursor);
            state.note_skip(stream, &collected.cursor, collected.skip);
        }
        Ok(collected) => {
            if collected.stop.is_some_and(Stop::spent_the_budget) && first_stopped.is_none() {
                *first_stopped = Some(stream.to_owned());
            }
            state.unsettle(stream);
            state.note_skip(stream, &collected.cursor, collected.skip);
        }
        // A stream that failed holds its cursor, and the issue kept beside it.
        Err(_) => state.unsettle(stream),
    }
}

/// Emits a repository's stream. It stopped before it read to the window end when its reads
/// stopped ([`Collected::stop`]), when a spent budget or unanswered query left a watched item's
/// facts for a later run ([`Collected::facts_left`]), or when it holds its cursor because its
/// item facts cannot be read (`facts_held`). An item held past the window end is no stop: the
/// stream read to the window's end.
fn emit_repository(
    stream: &str,
    collected: Result<Collected>,
    facts_held: bool,
    out: &mut Out<'_>,
) -> Result<()> {
    let stopped = facts_held
        || collected
            .as_ref()
            .is_ok_and(|read| read.stop.is_some() || read.facts_left);
    super::emit_stream_with_stop(
        stream,
        collected.map(|collected| reported(collected, out.log)),
        stopped,
        out.sink,
    )
}

/// What a stream's reads return to the source, each pending review request they found and
/// each set of facts they left unread logged.
fn reported(
    collected: Collected,
    log: &mut dyn FnMut(Event),
) -> (Vec<Warning>, Vec<crate::record::Record>, String) {
    for line in collected.requests {
        log(Event::ReviewRequest(line));
    }
    for gap in collected.unread {
        log(Event::FactsUnread(gap));
    }
    (collected.warnings, collected.records, collected.cursor)
}

fn starting_repository(
    repos: &[(u64, Repo)],
    facts: Option<&FactsRun<'_>>,
    previous: Option<&str>,
) -> usize {
    facts
        .and_then(|facts| facts.watch.resume().map(|(stream, _)| stream))
        .or(previous)
        .and_then(|first| repos.iter().position(|(_, repo)| stream_id(repo) == first))
        .unwrap_or(0)
}

/// The stream of a repository in which, by the pre-pass, nothing the REST listings name changed
/// since the stream's stored time: the window carries everything up to its end without a
/// REST feed request, and the cursor keeps the head the stream holds, which is the branch's head
/// still. Under the eligibility rule its watched items are read all the same, since a check
/// result moves no pull request's `updatedAt`.
fn unchanged_stream<C: GithubApi + ?Sized>(
    head: Option<String>,
    request: &FetchRequest,
    facts: Option<&mut FactsRun<'_>>,
    repo: &Repo,
    reader: &mut Reader<'_, C>,
) -> Collected {
    let cursor = Position {
        resume: request.window_end,
        after: None,
        past: 0,
        stored: request.window_end,
        head,
        reading: None,
        rewound: false,
    }
    .cursor();
    let followed = facts.map_or_else(Followed::default, |facts| {
        follow_items(
            repo,
            &request.source.scheme,
            &[],
            facts,
            request.window_end,
            reader,
        )
    });
    Collected {
        records: followed.records,
        warnings: followed.warnings,
        unread: followed.unread,
        requests: followed.requests,
        facts_left: followed.held,
        ..Collected::new(cursor)
    }
}

#[cfg(test)]
mod tests;
