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
//! with nothing new since its stream's stored time costs no REST request. A per-run request
//! budget and a floor under GitHub's reported remaining rate limit bound the REST reads: when
//! either runs low, the run stops the stream with a warning. It reads each issue's follow-ups
//! before the next issue's,
//! so a stopped stream has finished a prefix of its feed, and its cursor names where the feed
//! resumes and the time it is stored through (`<resume>@<stored>`); a repository too large for
//! one run's budget therefore advances across runs, and the next run starts at the repository
//! the last one stopped at.

mod collect;
mod cursor_state;
mod events;
mod facts;
mod public;
mod pulls;
mod records;
mod states;
mod watch;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::github::{GithubClient, Listing, Page, Repo, RepositoryRead};
use crate::credentials;
use crate::eligibility::{People, PersonRule};
use crate::exclude::Exclusion;

use super::{FetchRequest, Message, Op, Request, ResolveRequest, Source, PROTOCOL_VERSION};
pub(crate) use collect::RunLimit;
use collect::{collect_repo, held_after_limit, Collected, Governor, Reader, Stop};
use cursor_state::{Position, State};
pub use events::{Event, RequestLine, RequestTo, RequestVerdict, Unread, UnreadReason, Why};
use facts::{follow_items, Facts, FactsBudget, FactsRun, Followed};
pub(crate) use public::open_requests_in_run;
pub use public::{open_requests, OpenRequests};
pub use pulls::Wait;
use records::stream_id;
use watch::Watch;
pub use watch::{github_item, seed_watch};

/// The installations to read, one id per comma, when the configuration names none.
const INSTALLATIONS_ENV: &str = "CTX_GITHUB_INSTALLATIONS";
/// GitHub's ids of repositories the source never reads, one per comma, added to the
/// configuration's `exclude_repository_ids`.
pub(super) const EXCLUDE_REPOSITORY_IDS_ENV: &str = "CTX_GITHUB_EXCLUDE_REPOSITORY_IDS";
/// How many paid requests one run may spend before it holds every unfinished cursor.
const DEFAULT_REQUEST_BUDGET: u32 = 600;
/// A run stops reading an installation once GitHub reports its `core` rate limit under this.
const DEFAULT_RATE_FLOOR: u32 = 2000;
/// How many GraphQL fact queries one run may send under the eligibility rule.
const DEFAULT_FACTS_QUERIES: u32 = 60;
/// How many repositories one pre-pass query asks about.
const ACTIVITY_BATCH: usize = 50;
/// What the pre-pass asks about each repository: the newest change to an issue, to a pull
/// request, to any branch, and the default branch's head.
const ACTIVITY_FIELDS: &str = "pushedAt \
     defaultBranchRef { target { oid ... on Commit { committedDate } } } \
     issues(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } } \
     pullRequests(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } }";

/// Which changes the pre-pass must discover.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Asked {
    /// Under the eligibility rule, only issues and pull requests can be stored.
    ItemsOnly,
    /// Without the rule, pushes and the default branch head are also read.
    All,
}
impl Asked {
    const fn fields(self) -> &'static str {
        match self {
            Self::ItemsOnly => "issues(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } } \
                 pullRequests(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } }",
            Self::All => ACTIVITY_FIELDS,
        }
    }
}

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
struct GithubConfig {
    /// Installation ids to read; when empty the environment names them.
    #[serde(default)]
    installations: Vec<u64>,
    /// Paid requests one run may spend.
    #[serde(default = "default_budget")]
    request_budget: u32,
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
}

/// What the source does under the eligibility rule: whose review requests and assignments it
/// reads, and how many fact queries one run may send for them.
pub(super) struct SourceRule {
    pub(super) people: People,
    pub(super) facts_query_budget: u32,
}

impl GithubConfig {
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

const fn default_floor() -> u32 {
    DEFAULT_RATE_FLOOR
}

const fn default_facts_queries() -> u32 {
    DEFAULT_FACTS_QUERIES
}

fn parse_config(value: &Value) -> Result<GithubConfig> {
    if value.is_null() {
        return Ok(GithubConfig {
            installations: Vec::new(),
            request_budget: DEFAULT_REQUEST_BUDGET,
            rate_limit_floor: DEFAULT_RATE_FLOOR,
            exclude_repository_ids: Vec::new(),
            person_login: None,
            agent_logins: Vec::new(),
            facts_query_budget: DEFAULT_FACTS_QUERIES,
            public_repositories: Vec::new(),
        });
    }
    serde_json::from_value(value.clone()).context("parsing GitHub source configuration")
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

fn emit_fetch_hello(
    request: &FetchRequest,
    streams: &[String],
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch],
        verbatim: true,
        streams: streams.to_vec(),
    })
}

fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch],
        verbatim: false,
        streams: Vec::new(),
    })
}

/// What every installation's listing names, and the reads of the repositories
/// `public_repositories` names, as one run reads them.
struct Listed {
    /// The repositories to read, each with the installation whose token reads it, in listing
    /// order, the public repositories last.
    repos: Vec<(u64, Repo)>,
    /// The streams of the repositories the deployment excludes by id, as GitHub names them now.
    withheld: BTreeSet<String>,
    /// Whether GitHub refused to list an installation, to protect a rate limit, or gave no
    /// answer on a repository `public_repositories` names.
    any_throttled: bool,
    /// What the run says of the listings and the public reads: each refused one, each one
    /// GitHub did not answer, and each listing that gave entries no id.
    warnings: Vec<String>,
    /// The facts those listings leave unread, each one a warning too.
    unread: Vec<Unread>,
}

/// The repositories the deployment excludes by id, and the List-IDs its Gmail source excludes,
/// lowercased, which a renamed repository's mail needs.
#[derive(Default)]
struct Excluded {
    ids: BTreeSet<u64>,
    list_ids: BTreeSet<String>,
}

/// The List-IDs `environment`, the value of `CTX_GMAIL_EXCLUDE_LIST_IDS`, names, lowercased.
fn declared_list_ids(environment: Option<&str>) -> BTreeSet<String> {
    environment
        .into_iter()
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Lists each installation's repositories, then reads each repository of `public` that no
/// installation lists ([`public::resolve`]), and drops those the deployment excludes by id,
/// each drop logged by the repository's stream ([`super::content_net::withheld`]). Every
/// pointer, request and stream of a repository starts from its listing, so one excluded by id
/// is dropped here, under whatever name GitHub gives it now. Its notification mail, though, the
/// Gmail source drops by the List-ID of a name, `<repo>.<owner>.github.com`: a warning names an
/// excluded repository whose current List-ID `CTX_GMAIL_EXCLUDE_LIST_IDS` does not, so a rename
/// or a transfer is seen. An entry with no id is not read, since no exclusion by id could be
/// checked against it; the warning counts such entries and names none, as a name may be one
/// the deployment excludes.
fn list_repositories<C: GithubApi + ?Sized>(
    installations: &[u64],
    excluded: &Excluded,
    public: &[public::Named],
    api: &C,
    governor: &mut Governor,
) -> Result<Listed> {
    let mut listed = Listed {
        repos: Vec::new(),
        withheld: BTreeSet::new(),
        any_throttled: false,
        warnings: Vec::new(),
        unread: Vec::new(),
    };
    let mut unidentified = Vec::new();
    for &installation in installations {
        let listing = Reader::new(api, installation, governor)
            .repositories()
            .with_context(|| format!("listing repositories for installation {installation}"))?;
        // GitHub refused to say what this installation covers, so none of its streams are known
        // this run. Their stored cursors stand untouched and the next fetch asks again.
        let Some(listing) = listing else {
            listed.any_throttled = true;
            let gap = Unread::new(None, UnreadReason::UnreadRepositoryListing, None);
            listed.warnings.push(gap.warning(&format!(
                concat!(
                    "; installation {}: GitHub refused its repository listing to protect its ",
                    "rate limit; its repositories are read by the next fetch"
                ),
                installation
            )));
            listed.unread.push(gap);
            continue;
        };
        if listing.without_id > 0 {
            unidentified.push((installation, listing.without_id));
        }
        for repo in listing.repos {
            if excluded.ids.contains(&repo.id) {
                withhold(&mut listed, excluded, &repo);
            } else {
                listed.repos.push((installation, repo));
            }
        }
    }
    for (installation, count) in unidentified {
        let gap = Unread::new(None, UnreadReason::MissingRepositoryId, None);
        listed.warnings.push(gap.warning(&format!(
            "; installation {installation}: GitHub listed {count} repository entr{} without an \
             id; {} not read",
            if count == 1 { "y" } else { "ies" },
            if count == 1 { "it is" } else { "they are" }
        )));
        listed.unread.push(gap);
    }
    if let Some(&first) = installations.first() {
        for named in public {
            match public::resolve(first, named, &listed, api, governor)? {
                public::Public::Listed(..) | public::Public::Withheld => {}
                public::Public::Read(repo) if excluded.ids.contains(&repo.id) => {
                    withhold(&mut listed, excluded, &repo);
                }
                public::Public::Read(repo) => listed.repos.push((first, repo)),
                public::Public::Unreadable(gap, warning) => {
                    listed.warnings.push(warning);
                    listed.unread.push(gap);
                }
                public::Public::Unanswered(gap, warning) => {
                    listed.any_throttled = true;
                    listed.warnings.push(warning);
                    listed.unread.push(gap);
                }
            }
        }
    }
    Ok(listed)
}

/// Drops `repo`, which the deployment excludes by id, logged by its stream, and warns when
/// `CTX_GMAIL_EXCLUDE_LIST_IDS` does not name the List-ID of its current name.
fn withhold(listed: &mut Listed, excluded: &Excluded, repo: &Repo) {
    let stream = stream_id(repo);
    super::content_net::withheld(&super::content_net::Hit::RepositoryId, &stream);
    let mut list_id = format!("{}.{}.github.com", repo.name, repo.owner);
    list_id.make_ascii_lowercase();
    if !excluded.list_ids.contains(&list_id) {
        listed.warnings.push(format!(
            "repository {}, which the deployment excludes by id, is {}/{} now; the Gmail source drops its notification mail by the List-ID {list_id}, which CTX_GMAIL_EXCLUDE_LIST_IDS does not name, so its mail is stored until the deployment names it",
            repo.id, repo.owner, repo.name
        ));
    }
    listed.withheld.insert(stream);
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
            (out.sink)(Message::Warning {
                stream: None,
                message: gap.warning(&format!(
                    concat!(
                        "; {} could not be read; its contents are preserved, no item facts are ",
                        "read this run, and each stream read holds its cursor for the next ",
                        "fetch: {:#}"
                    ),
                    request.state_dir.join(watch::WATCH_FILE).display(),
                    error
                )),
            })?;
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

/// Sends each of `messages` as a warning of the source as a whole.
fn warn(sink: &mut dyn FnMut(Message) -> Result<()>, messages: Vec<String>) -> Result<()> {
    for message in messages {
        sink(Message::Warning {
            stream: None,
            message,
        })?;
    }
    Ok(())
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
    let Listed {
        repos,
        withheld,
        any_throttled,
        warnings: listing_warnings,
        unread: listing_unread,
    } = list_repositories(
        installations,
        excluded,
        &config.public_repositories,
        api,
        governor,
    )?;
    let streams: Vec<String> = repos.iter().map(|(_, repo)| stream_id(repo)).collect();
    emit_fetch_hello(request, &streams, out.sink)?;
    warn(out.sink, listing_warnings)?;

    let (mut state, warnings) = State::load(&request.state_dir)?;
    warn(out.sink, warnings)?;
    let rule = config.rule()?;
    let asked = rule.as_ref().map_or(Asked::All, |_| Asked::ItemsOnly);
    let unchanged =
        unchanged_repositories(&repos, request, &state, api, out.sink, asked, governor)?;
    if rule.is_some() {
        for gap in listing_unread {
            (out.log)(Event::FactsUnread(gap));
        }
    }
    let exclusion = Exclusion::from_parts(&request.exclude, rule.as_ref().map(|_| "github:*@*"))?;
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
    let mut first_stopped = None;
    // The installation whose repositories were read last. Every installation is listed before
    // any repository is read, so with a token secret the tokens the listings read can be a long
    // run old by then: each installation's reads start from the secret's newest version.
    let mut reading = None;
    for (installation, repo) in repos.iter().cycle().skip(start).take(repos.len()) {
        let stream = stream_id(repo);
        let mut reader = Reader::new(api, *installation, governor);
        if let Some(reason) = reader.stop_reason() {
            state.unsettle(&stream);
            super::emit_stream(
                &stream,
                held_after_limit(repo, request, rule.is_some(), reason, None)
                    .map(|collected| reported(collected, out.log)),
                out.sink,
            )?;
            continue;
        }
        let watched = watched_items(&mut facts, &stream);
        if let Some(head) = unchanged.get(&stream) {
            let collected = unchanged_stream(head.clone(), request, facts.run(), repo, &mut reader);
            let collected = if let Some(reason) = reader.stop_reason() {
                restore_watched(&mut facts, &stream, &watched);
                held_after_limit(repo, request, rule.is_some(), reason, Some(collected))?
            } else {
                collected
            };
            if collected.stop.is_some() {
                state.unsettle(&stream);
            } else {
                state.settle(&stream, &collected.cursor);
            }
            super::emit_stream(&stream, Ok(reported(collected, out.log)), out.sink)?;
            continue;
        }
        let fresh = if reading == Some(*installation) {
            Ok(())
        } else {
            api.read_tokens_again()
                .inspect(|()| reading = Some(*installation))
        };
        let collected =
            fresh.and_then(|()| collect_repo(repo, request, &exclusion, &mut facts, &mut reader));
        let collected = if let Some(reason) = reader.stop_reason() {
            restore_watched(&mut facts, &stream, &watched);
            held_after_limit(repo, request, rule.is_some(), reason, collected.ok())
        } else {
            collected
        };
        mark_stream_state(
            &mut state,
            &stream,
            &collected,
            matches!(facts, Facts::Held),
            &mut first_stopped,
        );
        super::emit_stream(
            &stream,
            collected.map(|collected| reported(collected, out.log)),
            out.sink,
        )?;
    }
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
        }
        Ok(collected) => {
            if collected.stop.is_some_and(Stop::spent_the_budget) && first_stopped.is_none() {
                *first_stopped = Some(stream.to_owned());
            }
            state.unsettle(stream);
        }
        Err(_) => state.unsettle(stream),
    }
}

/// What a stream's reads return to the source, each pending review request they found and
/// each set of facts they left unread logged.
fn reported(
    collected: Collected,
    log: &mut dyn FnMut(Event),
) -> (Vec<String>, Vec<crate::record::Record>, String) {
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
        stored: request.window_end,
        head,
        reading: None,
    }
    .cursor();
    let followed = facts.map_or_else(Followed::default, |facts| {
        follow_items(repo, &[], facts, request.window_end, reader)
    });
    Collected {
        records: followed.records,
        warnings: followed.warnings,
        unread: followed.unread,
        requests: followed.requests,
        ..Collected::new(cursor)
    }
}

/// The repositories in which a REST read would list nothing, by the GraphQL pre-pass.
///
/// A REST read lists the issues and pull requests changed since the stream's stored time, the
/// follow-ups of those alone, and the default branch's commits the stream does not hold. One
/// query asks [`ACTIVITY_BATCH`] repositories for the newest `updatedAt` of an issue and of a
/// pull request. Without the rule it also asks for `pushedAt` and the default branch head's
/// `oid` and `committedDate`. A repository is quiet when the relevant times are older than its
/// stored time and, when commits are read, its head is the one its cursor names (or the cursor
/// names none). GitHub charges 1 point a query (`rateLimit { cost }`) whatever the batch holds.
///
/// That holds because GitHub moves an issue's or pull request's `updatedAt` for every follow-up
/// a REST read lists. Probed with the app's token on one busy repository (GraphQL
/// `pullRequests(first: 25, orderBy: UPDATED_AT DESC)` with each one's newest comment, review,
/// review-thread comment, commit and timeline item): `updatedAt` equalled, to the second, the
/// newest issue comment, the newest review, and a review with its review comment (a second
/// apart), and came 5 s after a pushed commit's time. The REST feed's `updated_at` equalled
/// GraphQL's `updatedAt` for all 25 pull requests compared. `pushedAt` alone does not cover the
/// default branch: on a few repositories it was older than the head's commit time, so the head
/// is asked too, and its `oid` catches a push of commits dated before the stored time.
///
/// Under the eligibility rule `github:*@*` excludes all commits, so `collect_repo` skips the
/// commits phase and the issue and pull-request times alone decide whether a repository is quiet.
///
/// Only a stream that is settled — whose cursor is the one a run proposed after reading it to
/// the end with nothing held — is asked about; any other is read through REST. A batch that
/// GitHub answers with an error, or without every repository, is read through REST. Each
/// unchanged stream comes back with the head its cursor names, which its next cursor keeps.
fn unchanged_repositories<C: GithubApi + ?Sized>(
    repos: &[(u64, Repo)],
    request: &FetchRequest,
    state: &State,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    asked: Asked,
    governor: &mut Governor,
) -> Result<BTreeMap<String, Option<String>>> {
    let mut candidates: BTreeMap<u64, Vec<(&Repo, Position)>> = BTreeMap::new();
    for (installation, repo) in repos {
        let stream = stream_id(repo);
        let Some(cursor) = request.cursors.get(&stream) else {
            continue;
        };
        if state.settled.get(&stream) != Some(cursor) {
            continue;
        }
        if let Ok(position) =
            Position::read(Some(cursor), request.window_end, request.backfill_hours)
        {
            candidates
                .entry(*installation)
                .or_default()
                .push((repo, position));
        }
    }
    let mut unchanged = BTreeMap::new();
    for (installation, listed) in candidates {
        for batch in listed.chunks(ACTIVITY_BATCH) {
            let batch_repos: Vec<&Repo> = batch.iter().map(|(repo, _)| *repo).collect();
            let mut reader = Reader::new(api, installation, governor);
            match newest_changes(&mut reader, &batch_repos, asked) {
                Ok(activity) => {
                    for ((repo, position), activity) in batch.iter().zip(activity) {
                        let quiet = activity.newest.is_none_or(|time| time < position.stored);
                        let same_head = asked == Asked::ItemsOnly || position
                            .head
                            .as_ref()
                            .is_none_or(|head| activity.head.as_ref() == Some(head));
                        if quiet && same_head {
                            unchanged.insert(stream_id(repo), position.head.clone());
                        }
                    }
                }
                Err(error) => sink(Message::Warning {
                    stream: None,
                    message: format!(
                        "installation {installation}: GitHub's GraphQL API did not say when {} repositories last changed, so each is read through its REST listings: {error:#}",
                        batch.len()
                    ),
                })?,
            }
        }
    }
    Ok(unchanged)
}

/// What the pre-pass learned of one repository: its newest change, and its default branch head.
struct Activity {
    newest: Option<DateTime<Utc>>,
    head: Option<String>,
}

/// Asks GitHub when each of `repos` last changed, in their order.
fn newest_changes<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repos: &[&Repo],
    asked: Asked,
) -> Result<Vec<Activity>> {
    let mut parameters = Vec::with_capacity(repos.len());
    let mut fields = Vec::with_capacity(repos.len());
    let mut variables = serde_json::Map::new();
    for (index, repo) in repos.iter().enumerate() {
        parameters.push(format!("$o{index}: String!, $n{index}: String!"));
        fields.push(format!(
            "r{index}: repository(owner: $o{index}, name: $n{index}) {{ {} }}",
            asked.fields()
        ));
        variables.insert(format!("o{index}"), Value::String(repo.owner.clone()));
        variables.insert(format!("n{index}"), Value::String(repo.name.clone()));
    }
    let query = format!(
        "query({}) {{ {} }}",
        parameters.join(", "),
        fields.join(" ")
    );
    let answer = reader.graphql(&json!({ "query": query, "variables": variables }))?;
    if let Some(errors) = answer
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        let text: String = Value::Array(errors.clone())
            .to_string()
            .chars()
            .take(300)
            .collect();
        bail!("it answered with errors: {text}");
    }
    let data = answer
        .get("data")
        .and_then(Value::as_object)
        .context("its answer carries no data")?;
    repos
        .iter()
        .enumerate()
        .map(|(index, repo)| {
            let node = data
                .get(&format!("r{index}"))
                .filter(|node| node.is_object())
                .with_context(|| {
                    format!("its answer says nothing of {}/{}", repo.owner, repo.name)
                })?;
            newest_change(node, asked)
                .with_context(|| format!("reading its answer for {}/{}", repo.owner, repo.name))
        })
        .collect()
}

/// One repository's answer: the newest of its times, or `None` when it has no issue, pull
/// request or commit, and its default branch head. A field the query asked for and the answer
/// lacks is an error.
fn newest_change(node: &Value, asked: Asked) -> Result<Activity> {
    let mut times = Vec::new();
    let mut head = None;
    if asked == Asked::All {
        times.push(nullable_time(node, "pushedAt")?);
        let branch = node
            .get("defaultBranchRef")
            .context("no defaultBranchRef")?;
        if !branch.is_null() {
            let target = branch.get("target").context("no default branch target")?;
            times.push(Some(required_time(target, "committedDate")?));
            let oid = target
                .get("oid")
                .and_then(Value::as_str)
                .context("no default branch oid")?;
            head = Some(oid.to_owned());
        }
    }
    for connection in ["issues", "pullRequests"] {
        let nodes = node
            .get(connection)
            .and_then(|found| found.get("nodes"))
            .and_then(Value::as_array)
            .with_context(|| format!("no {connection} nodes"))?;
        for item in nodes {
            times.push(Some(required_time(item, "updatedAt")?));
        }
    }
    Ok(Activity {
        newest: times.into_iter().flatten().max(),
        head,
    })
}

/// A time field that GitHub answers with `null` when there is none.
fn nullable_time(node: &Value, field: &str) -> Result<Option<DateTime<Utc>>> {
    match node.get(field) {
        Some(Value::Null) => Ok(None),
        Some(_) => required_time(node, field).map(Some),
        None => bail!("no {field}"),
    }
}

fn required_time(node: &Value, field: &str) -> Result<DateTime<Utc>> {
    let raw = node
        .get(field)
        .and_then(Value::as_str)
        .with_context(|| format!("no {field}"))?;
    Ok(DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("parsing {field} {raw}"))?
        .with_timezone(&Utc))
}

#[cfg(test)]
mod tests;
