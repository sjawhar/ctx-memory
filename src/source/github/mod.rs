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

mod activity;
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
use collect::{collect_repo, held_after_limit, Collected, Governor, Hold, Reader, Stop};
use cursor_state::{Position, State};
pub use events::{Event, RequestLine, RequestTo, RequestVerdict, Unread, UnreadReason, Why};
use facts::{follow_items, Facts, FactsBudget, FactsRun, Followed};
pub(crate) use public::open_requests_in_run;
pub use public::{open_requests, OpenRequests};
pub use pulls::Wait;
use records::stream_id;
pub(crate) use watch::record_item;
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
        unlisted: false,
    })
}

/// What every installation's listing names, and the reads of the repositories
/// `public_repositories` names, as one run reads them.
struct Listed {
    /// The repositories to read, each with the installation whose token reads it, in listing
    /// order, the public repositories last.
    repos: Vec<(u64, Repo)>,
    /// The streams of the repositories the deployment excludes, by id or by a pointer pattern
    /// that names each of their pointers ([`Patterns::exclude_whole`]), as GitHub names them
    /// now.
    withheld: BTreeSet<String>,
    /// Whether GitHub refused to list an installation, to protect a rate limit, or gave no
    /// answer on a repository `public_repositories` names.
    any_throttled: bool,
    /// What the run says of the listings and the public reads: each refused one, each one
    /// GitHub did not answer, and each listing that gave entries no id.
    warnings: Vec<Warning>,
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

/// The deployment's pointer patterns, as they fall on a repository's pointers under the source's
/// pointer scheme. GitHub names a repository the same in any case, so the patterns and the name
/// are compared lowercased, as [`public::placed`] compares names.
struct Patterns {
    folded: Exclusion,
    scheme: String,
}

impl Patterns {
    /// The patterns of `exclusion`, under `scheme`.
    fn new(exclusion: &Exclusion, scheme: &str) -> Result<Self> {
        let folded = exclusion
            .patterns()
            .iter()
            .map(|pattern| pattern.to_ascii_lowercase())
            .collect::<Vec<_>>();
        Ok(Self {
            folded: Exclusion::new(&folded)?,
            scheme: scheme.to_ascii_lowercase(),
        })
    }

    /// No patterns.
    fn none() -> Self {
        Self {
            folded: Exclusion::default(),
            scheme: "github".to_owned(),
        }
    }

    /// Whether the patterns name every pointer of `repository`, `owner/name`: each of its
    /// issues and pull requests (`#`) and each of its commits (`@`). Such a repository is not
    /// read, and nothing the run says names it.
    fn exclude_whole(&self, repository: &str) -> bool {
        let repository = repository.to_ascii_lowercase();
        ['#', '@'].iter().all(|mark| {
            self.folded
                .covers(&format!("{}:{repository}{mark}", self.scheme))
        })
    }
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
/// each drop logged by the repository's stream ([`super::content_net::withheld`]), and those
/// whose every pointer `patterns` name, which nothing names. Every pointer, request and stream
/// of a repository starts from its listing, so one excluded by id is dropped here, under
/// whatever name GitHub gives it now. Its notification mail, though, the Gmail source drops by
/// the List-ID of a name, `<repo>.<owner>.github.com`: the job log names an excluded repository
/// whose current List-ID `CTX_GMAIL_EXCLUDE_LIST_IDS` does not, so a rename or a transfer is
/// seen, and the run's warning gives only its id ([`withhold`]). An entry with no id is not
/// read, since no exclusion by id could be checked against it; the warning counts such entries
/// and names none, as a name may be one the deployment excludes.
fn list_repositories<C: GithubApi + ?Sized>(
    installations: &[u64],
    excluded: &Excluded,
    patterns: &Patterns,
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
            listed.warnings.push(Warning::new(gap.warning(&format!(
                concat!(
                    "; installation {}: GitHub refused its repository listing to protect its ",
                    "rate limit; its repositories are read by the next fetch"
                ),
                installation
            ))));
            listed.unread.push(gap);
            continue;
        };
        if listing.without_id > 0 {
            unidentified.push((installation, listing.without_id));
        }
        for repo in listing.repos {
            if excluded.ids.contains(&repo.id) {
                withhold(&mut listed, excluded, &repo);
            } else if patterns.exclude_whole(&format!("{}/{}", repo.owner, repo.name)) {
                listed.withheld.insert(stream_id(&repo));
            } else {
                listed.repos.push((installation, repo));
            }
        }
    }
    for (installation, count) in unidentified {
        let gap = Unread::new(None, UnreadReason::MissingRepositoryId, None);
        listed.warnings.push(Warning::new(gap.warning(&format!(
            "; installation {installation}: GitHub listed {count} repository entr{} without an \
             id; {} not read",
            if count == 1 { "y" } else { "ies" },
            if count == 1 { "it is" } else { "they are" }
        ))));
        listed.unread.push(gap);
    }
    if let Some(&first) = installations.first() {
        for named in public {
            match public::resolve(first, named, &listed, excluded, patterns, api, governor)? {
                public::Public::Listed(..) | public::Public::Withheld => {}
                public::Public::Excluded(repo) => withhold(&mut listed, excluded, &repo),
                public::Public::Covered(repo) => {
                    listed.withheld.insert(stream_id(&repo));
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

/// Drops `repo`, which the deployment excludes by id, logged by its stream. When
/// `CTX_GMAIL_EXCLUDE_LIST_IDS` does not name the List-ID of its current name, the run's
/// warning says so by its id alone, and the job log names the repository and that List-ID, so
/// the deployment sees a rename: a warning reaches the window's manifest, which the ingest
/// reads, and the List-ID holds the name ([`Warning::detail`]).
fn withhold(listed: &mut Listed, excluded: &Excluded, repo: &Repo) {
    let stream = stream_id(repo);
    super::content_net::withheld(&super::content_net::Hit::RepositoryId, &stream);
    let mut list_id = format!("{}.{}.github.com", repo.name, repo.owner);
    list_id.make_ascii_lowercase();
    if !excluded.list_ids.contains(&list_id) {
        listed.warnings.push(
            Warning::new(format!(
                "repository {}, which the deployment excludes by id, has a Gmail List-ID that CTX_GMAIL_EXCLUDE_LIST_IDS does not name, so its notification mail is stored until the deployment names it; the job log names the repository and its List-ID",
                repo.id
            ))
            .with_detail(format!(
                "repository {}, which the deployment excludes by id, is {}/{} now; the Gmail source drops its notification mail by the List-ID {list_id}, which CTX_GMAIL_EXCLUDE_LIST_IDS does not name, so its mail is stored until the deployment names it",
                repo.id, repo.owner, repo.name
            )),
        );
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

/// Sends each of `warnings` as a warning of the source as a whole.
fn warn(sink: &mut dyn FnMut(Message) -> Result<()>, warnings: Vec<Warning>) -> Result<()> {
    for warning in warnings {
        sink(warning.into_message(None))?;
    }
    Ok(())
}

/// What one run reads, as the installations' listings and the public reads name it, once the
/// hello that plans it and the warnings of the listings and of the state are sent.
struct Planned {
    repos: Vec<(u64, Repo)>,
    withheld: BTreeSet<String>,
    any_throttled: bool,
    listing_unread: Vec<Unread>,
    /// The streams of `repos`.
    streams: Vec<String>,
    /// The streams the run could not list, with their cursors ([`unreached_streams`]).
    unreached: Vec<(String, String)>,
    state: State,
}

/// Lists the repositories ([`list_repositories`]), sends the hello that plans their streams
/// and those the run could not list, then the listings' warnings, and reads the state, whose
/// warnings it sends too.
fn plan<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    governor: &mut Governor,
) -> Result<Planned> {
    let patterns = Patterns::new(&Exclusion::new(&request.exclude)?, &request.source.scheme)?;
    let Listed {
        repos,
        withheld,
        any_throttled,
        warnings: listing_warnings,
        unread: listing_unread,
    } = list_repositories(
        installations,
        excluded,
        &patterns,
        &config.public_repositories,
        api,
        governor,
    )?;
    let streams: Vec<String> = repos.iter().map(|(_, repo)| stream_id(repo)).collect();
    let loaded = State::load(&request.state_dir);
    let known = loaded.as_ref().ok().map(|(state, _)| &state.ids);
    let unreached = unreached_streams(
        request,
        any_throttled,
        &streams,
        known,
        &excluded.ids,
        &patterns,
    );
    hello_declaring(request, &streams, &unreached, any_throttled, sink)?;
    warn(sink, listing_warnings)?;
    let (mut state, warnings) = loaded?;
    note_ids(&mut state, &repos, &excluded.ids, &patterns);
    warn(sink, warnings)?;
    Ok(Planned {
        repos,
        withheld,
        any_throttled,
        listing_unread,
        streams,
        unreached,
        state,
    })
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
    let mut first_stopped = None;
    // The installation whose repositories were read last. Every installation is listed before
    // any repository is read, so with a token secret the tokens the listings read can be a long
    // run old by then: each installation's reads start from the secret's newest version.
    let mut reading = None;
    for (installation, repo) in repos.iter().cycle().skip(start).take(repos.len()) {
        let stream = stream_id(repo);
        let kept = state.skip(&stream, request.cursors.get(&stream).map(String::as_str));
        let mut reader = Reader::new(api, *installation, governor);
        if let Some(reason) = reader.stop_reason() {
            state.unsettle(&stream);
            let stopped = held_after_limit(&hold, repo, kept, reason, None)
                .inspect(|stopped| state.note_skip(&stream, &stopped.cursor, stopped.skip));
            emit_repository(&stream, stopped, false, out)?;
            continue;
        }
        let watched = watched_items(&mut facts, &stream);
        if let Some(head) = unchanged.get(&stream) {
            let collected = unchanged_stream(head.clone(), request, facts.run(), repo, &mut reader);
            let collected = if let Some(reason) = reader.stop_reason() {
                restore_watched(&mut facts, &stream, &watched);
                held_after_limit(&hold, repo, kept, reason, Some(collected))?
            } else {
                collected
            };
            if collected.stop.is_some() {
                state.unsettle(&stream);
            } else {
                state.settle(&stream, &collected.cursor);
            }
            state.note_skip(&stream, &collected.cursor, collected.skip);
            emit_repository(&stream, Ok(collected), matches!(facts, Facts::Held), out)?;
            continue;
        }
        let fresh = if reading == Some(*installation) {
            Ok(())
        } else {
            api.read_tokens_again()
                .inspect(|()| reading = Some(*installation))
        };
        let collected = fresh
            .and_then(|()| collect_repo(repo, request, &exclusion, kept, &mut facts, &mut reader));
        let collected = if let Some(reason) = reader.stop_reason() {
            restore_watched(&mut facts, &stream, &watched);
            held_after_limit(&hold, repo, kept, reason, collected.ok())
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
        emit_repository(&stream, collected, matches!(facts, Facts::Held), out)?;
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

/// Ends each stream of `unreached` with its cursor held and `stopped` ([`unreached_streams`]):
/// the cursor it was given as a run holds it ([`collect::Given::read`]), with the issue the
/// state keeps beside it, which the state keeps beside the held cursor in turn.
fn hold_unreached(
    request: &FetchRequest,
    exclusion: &Exclusion,
    unreached: Vec<(String, String)>,
    state: &mut State,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let scheme = request.source.scheme.as_str();
    for (stream, _) in unreached {
        let kept = state.skip(&stream, request.cursors.get(&stream).map(String::as_str));
        let repository = stream.strip_prefix("github:").unwrap_or(&stream).to_owned();
        let given = collect::Given::read(request, &stream, kept, |number| {
            collect::excludes_issue(exclusion, scheme, &repository, number)
        })?;
        state.note_skip(&stream, &given.cursor, given.skip);
        let held = Ok((Vec::<Warning>::new(), Vec::new(), given.cursor));
        super::emit_stream_with_stop(&stream, held, true, sink)?;
    }
    Ok(())
}

/// `cursor`, the one a GitHub source whose pointers are under `scheme` was given for `stream`,
/// as a window may hold it: without the issue it resumes after when a pattern of `exclusion`
/// names that issue, as the source holds it. The fetch writes this as the stream's `cursor_used`.
pub(crate) fn cursor_in_window(
    stream: &str,
    cursor: &str,
    scheme: &str,
    exclusion: &Exclusion,
) -> String {
    let repository = stream.strip_prefix("github:").unwrap_or(stream);
    collect::cursor_in_window(cursor, |number| {
        collect::excludes_issue(exclusion, scheme, repository, number)
    })
}

/// Notes in the state the id of each repository the listings named, and forgets each id the
/// deployment excludes, and each repository whose every pointer `patterns` name, so the state
/// never names a repository it excludes.
fn note_ids(
    state: &mut State,
    repos: &[(u64, Repo)],
    excluded: &BTreeSet<u64>,
    patterns: &Patterns,
) {
    state
        .ids
        .extend(repos.iter().map(|(_, repo)| (stream_id(repo), repo.id)));
    state.ids.retain(|stream, id| {
        !excluded.contains(id)
            && !stream
                .strip_prefix("github:")
                .is_some_and(|repository| patterns.exclude_whole(repository))
    });
}

/// The fetch's hello: the streams of the repositories the listings reached, then those of
/// `unreached` ([`unreached_streams`]). When a listing was refused (`any_throttled`) and the run
/// can name no stream, the hello says the streams are unlisted: the run could not tell which
/// they are, so the fetch keeps counting their lag rather than forget them, and names none.
fn hello_declaring(
    request: &FetchRequest,
    streams: &[String],
    unreached: &[(String, String)],
    any_throttled: bool,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let declared: Vec<String> = streams
        .iter()
        .chain(unreached.iter().map(|(stream, _)| stream))
        .cloned()
        .collect();
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: vec![Op::Fetch],
        verbatim: true,
        unlisted: any_throttled && declared.is_empty(),
        streams: declared,
    })
}

/// The streams this run's cursors name that no listing reached while GitHub refused an
/// installation's listing or gave no answer on a public repository (`any_throttled`), with
/// their cursors. Any of them can be a repository the run could not list: each is declared and
/// ends with its cursor unchanged and `stopped`, as one the run could not read, so the fetch
/// keeps counting its lag rather than forget it. Only a stream whose id an earlier listing
/// recorded in the state (`known`) is declared, and only when the deployment does not exclude
/// that id (`excluded`) or each pointer of that repository (`patterns`): a repository the
/// deployment excludes is never named, and one whose id no listing recorded cannot be told from
/// one, so it waits for its listing. The state is read before the hello that declares these
/// streams; one that cannot be read declares none, and fails the run after the hello, as
/// before. Once every listing answers, a stream no listing names is one the app no longer
/// reads, and none is declared.
fn unreached_streams(
    request: &FetchRequest,
    any_throttled: bool,
    streams: &[String],
    known: Option<&BTreeMap<String, u64>>,
    excluded: &BTreeSet<u64>,
    patterns: &Patterns,
) -> Vec<(String, String)> {
    let Some(known) = known.filter(|_| any_throttled) else {
        return Vec::new();
    };
    let listed: BTreeSet<&String> = streams.iter().collect();
    request
        .cursors
        .iter()
        .filter(|(stream, _)| !listed.contains(stream))
        .filter(|(stream, _)| known.get(*stream).is_some_and(|id| !excluded.contains(id)))
        .filter(|(stream, _)| {
            !stream
                .strip_prefix("github:")
                .is_some_and(|repository| patterns.exclude_whole(repository))
        })
        .map(|(stream, cursor)| (stream.clone(), cursor.clone()))
        .collect()
}

/// The deployment's exclusions and, under the eligibility rule, every commit under the source's
/// scheme, which the rule leaves unread.
fn rule_exclusion(request: &FetchRequest, ruled: bool) -> Result<Exclusion> {
    let commits = ruled.then(|| format!("{}:*@*", request.source.scheme));
    Exclusion::from_parts(&request.exclude, commits.as_deref())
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
/// stopped ([`Collected::stop`]: the run's budget, GitHub's rate limit or throttle), when the
/// fact budget or an unanswered fact query left a watched item's facts for a later run
/// ([`Collected::facts_left`]), or when it holds its cursor because its item facts cannot be
/// read (`facts_held`). An item held past the window end is no stop: the stream read to the
/// window's end.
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
