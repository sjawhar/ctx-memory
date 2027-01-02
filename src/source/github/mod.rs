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
//! no other token, permission or installation is needed, and no organization is searched. One
//! that `public_repositories_from_events` names too, whose deliveries the event store holds
//! because another installation of the webhook app sends them, is read from the store.
//!
//! The run reads the repositories the installations list from the GitHub event store
//! (`CTX_GITHUB_EVENTS_URL`): one paged `ClickHouse` window covers the configured
//! installations. Each stream reopens a ten-minute overlap and keeps delivery keys alongside
//! its published cursor. Records use the same builders as the REST reads. The last version of
//! an item in the window wins; a deletion drops an earlier version from this window and does
//! not write a tombstone for content already stored. A stale store holds cursors without
//! fetching; a quiet installed repository makes neither REST nor GraphQL requests. A run
//! without the store's setting fails rather than poll GitHub.
//!
//! GitHub's REST API is read for an installed repository only where the lane cannot serve it
//! ([`bus::Run::select`]): a one-time backfill of a stream with no cursor or a cursor older than
//! the lane's first row, which goes on until that read finishes; a rewind; a window holding a
//! delivery with no body and nothing that names its object, or naming more objects to read
//! alone than the request budget covers; the facts of the items a delivery names; the object
//! a delivery names without the body a record needs; and the commits of a push the delivery
//! truncates or that starts a branch. A public repository the store serves is read so too, and
//! through REST besides when GitHub's pre-pass shows a change the store holds no delivery for.
//! When the pre-pass gives no answer for it, it is read from the store and its stream holds
//! its cursor until a run can check that read ([`hold_unconfirmed`]).
//! Other public repositories that no installation lists are read through REST as before, and
//! the first run after the store stops serving one reads from ten minutes before where the
//! store's read ended ([`after_the_lane`]).
//!
//! For those REST reads the run guards the App's rate limit, which other clients of the App
//! share, three ways. A GraphQL pre-pass asks, for 50 public repositories a query, when each
//! last changed, so a repository with nothing new since its stream's stored time costs no REST
//! request; the queries it owes for the repositories `public_repositories` names go before the
//! hello and say what `GET /repos` would of each, which the run then does not send. Request
//! budgets bound the REST reads for the run and for each repository. A floor
//! under GitHub's reported remaining rate limit bounds the reads for each installation. A
//! stopped stream keeps where its feed resumes and the time it is stored through
//! (`<resume>@<stored>`). The next run starts where the whole-run budget stopped, not where a
//! repository used its own budget.

mod activity;
mod api;
mod bus;
pub(crate) mod capture;
mod collect;
mod comments;
mod cursor_state;
mod events;
mod facts;
mod marks;
mod outside;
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

use crate::api::github::{GithubClient, Repo};
use crate::credentials;
use crate::eligibility::{People, PersonRule};
use crate::exclude::Exclusion;

use super::{
    FetchRequest, Message, Op, Request, ResolveRequest, Source, Warning, PROTOCOL_VERSION,
};
use activity::{unchanged_repositories, Asked};
use api::GithubApi;
pub(crate) use collect::RunLimit;
use collect::{
    collect_repo, held_after_limit, Collected, Governor, Hold, Reader, RepositoryReadMissing, Stop,
};
pub(crate) use cursor_state::rewind_cursor;
use cursor_state::{Position, State};
use events::{log_request_counts, request_stop};
pub use events::{
    Event, RequestLine, RequestTo, RequestVerdict, RestCounts, Unread, UnreadReason, Why,
};
use facts::{follow_items, Facts, FactsBudget, FactsRun, Followed};
use marks::RunMarks;
use planning::{declared_list_ids, hold_unreached, Planned};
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
        run_with_limit(request, sink, &mut RunLimit::default(), None)
    }
}

pub(crate) fn run_with_limit(
    request: &Request,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    limit: &mut RunLimit,
    capture: Option<&mut capture::Capture>,
) -> Result<()> {
    match request {
        Request::Fetch(request) => {
            let config = parse_config(&request.config)?;
            let installations = installations(&config)?;
            let excluded = excluded(&config)?;
            let client = GithubClient::load(&credentials::Config::new())?;
            let lane = bus::Store::load()?;
            limit.govern(config.request_budget, config.rate_limit_floor, |governor| {
                capture::run(&client, &request.source.scheme, capture, |api| {
                    fetch_with_api(
                        request,
                        &config,
                        &installations,
                        &excluded,
                        api,
                        &lane,
                        &mut Out {
                            sink,
                            log: &mut |event| eprintln!("{}", event.line()),
                        },
                        governor,
                    )
                })
            })
        }
        Request::Resolve(request) => emit_resolve_hello(request, sink),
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
    /// The lines an agent that posts from a person's login starts or ends its texts with.
    #[serde(default)]
    agent_signatures: Vec<String>,
    /// GraphQL fact queries one run may send under the eligibility rule.
    #[serde(default = "default_facts_queries")]
    facts_query_budget: u32,
    /// Public repositories no installation lists, each read with the first installation's
    /// token as an installed one is read.
    #[serde(default)]
    public_repositories: Vec<public::Named>,
    /// Those of `public_repositories`, in any case, whose webhook deliveries the GitHub event
    /// store holds because another installation of the webhook app sends them: each is read
    /// from the store as an installed repository is, and through REST only where the store
    /// cannot serve it or is not shown to hold it ([`bus::Run::select`]). The budgets, the
    /// reading order, the eligibility rule, the watch list and the fact reads stay a public
    /// repository's.
    #[serde(default, deserialize_with = "public::served_names")]
    public_repositories_from_events: Vec<public::Named>,
    #[serde(default)]
    repository_comment_reads: Vec<String>,
    /// The configured person's issues and pull requests in public repositories that no
    /// installation lists and `public_repositories` does not name ([`outside`]); off while
    /// unset.
    #[serde(default)]
    outside_items: Option<outside::Settings>,
}

/// What the source does under the eligibility rule: whose review requests and assignments it
/// reads, and how many fact queries one run may send for them.
pub(super) struct SourceRule {
    pub(super) people: People,
    pub(super) facts_query_budget: u32,
}

impl GithubConfig {
    fn reads_repository_comments(&self, repo: &Repo) -> bool {
        self.reads_comments_of(&repo.owner, &repo.name)
    }

    /// Whether the run reads the comments of the repository `owner`/`name` by repository.
    fn reads_comments_of(&self, owner: &str, name: &str) -> bool {
        self.repository_comment_reads.iter().any(|entry| {
            entry.split_once('/').is_some_and(|(listed, named)| {
                listed.eq_ignore_ascii_case(owner) && named.eq_ignore_ascii_case(name)
            })
        })
    }

    /// What the pre-pass asks about each repository, as the run's rule decides it
    /// ([`Self::rule`]), which only a person names.
    const fn asked(&self) -> Asked {
        if self.person_login.is_some() {
            Asked::ItemsOnly
        } else {
            Asked::All
        }
    }

    /// The eligibility rule this source runs under, when `person_login` names a person.
    fn rule(&self) -> Result<Option<SourceRule>> {
        self.person_login
            .as_ref()
            .map(|person_login| {
                let rule = PersonRule {
                    person_login: person_login.clone(),
                    agent_logins: self.agent_logins.clone(),
                    agent_signatures: self.agent_signatures.clone(),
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
            agent_signatures: Vec::new(),
            facts_query_budget: DEFAULT_FACTS_QUERIES,
            public_repositories: Vec::new(),
            public_repositories_from_events: Vec::new(),
            repository_comment_reads: Vec::new(),
            outside_items: None,
        });
    }
    let config = GithubConfig::deserialize(value).context("parsing GitHub source configuration")?;
    if config.repo_budget == 0 {
        bail!("repository_request_budget must be at least 1");
    }
    for entry in &config.repository_comment_reads {
        public::Named::parse(entry).context("parsing repository_comment_reads")?;
    }
    if let Some(settings) = &config.outside_items {
        settings.check(config.person_login.as_deref())?;
    }
    if let Some(stray) = config
        .public_repositories_from_events
        .iter()
        .find(|served| {
            !config
                .public_repositories
                .iter()
                .any(|named| named.stream().eq_ignore_ascii_case(&served.stream()))
        })
    {
        bail!("public_repositories_from_events names {stray}, which public_repositories does not");
    }
    Ok(config)
}

/// Checks that `stream` has the shape of a repository's stream, `github:<owner>/<name>`
/// ([`records::stream_id`]), or of the lists stream of the person's items outside the listed
/// repositories, `github:@<login>` ([`outside::stream`]). Which repositories the source reads it
/// learns as it fetches. A rewind hands each repository's stream a cursor whose issues feed
/// resumes at the rewind's time and that keeps the head the stream held, so its commits are
/// read since that time and then compared from that head, and the lists stream one that
/// searches from that time and reads each item it keeps from then ([`rewind_cursor`]).
pub(super) fn check_rewind_stream(stream: &str) -> Result<()> {
    if let Some(login) = stream.strip_prefix("github:@") {
        // The stream names the login in lower case, so a rewind in another case would match no
        // stream and do nothing.
        if outside::is_login(login) && !login.bytes().any(|byte| byte.is_ascii_uppercase()) {
            return Ok(());
        }
        bail!("a github source's lists stream is github:@<login>, in lower case, not {stream}");
    }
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
    bail!("a github source's streams are github:<owner>/<name> or github:@<login>, not {stream}")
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
/// run left, which brings back each pull request still waiting on the person, the items the
/// last run marked (the state's [`cursor_state::State::unread_items`]) and each repository's
/// point (its [`cursor_state::State::fact_resume`]), both taken from the state only when the
/// run reads facts, and the run's budget of fact queries. Without the rule nothing is read and
/// `watch.json` is never written. A watch list that cannot be read is kept as it is, with a
/// warning, and the run holds the cursor of each stream it reads ([`Facts::Held`]).
fn facts_run<'a>(
    rule: Option<&'a SourceRule>,
    request: &FetchRequest,
    state: &mut State,
    out: &mut Out<'_>,
) -> Result<Facts<'a>> {
    let Some(rule) = rule else {
        return Ok(Facts::Off);
    };
    let mut watch = match Watch::load(&request.state_dir) {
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
    // A mark of a read whose window the fetch stored goes now; the run reads each other item.
    let marks = RunMarks::resume(
        std::mem::take(&mut state.unread_items),
        &request.cursors,
        &mut watch,
    );
    // A state from before the points has the watch list's start alone.
    let mut points = std::mem::take(&mut state.fact_resume);
    if let Some((stream, number)) = watch.resume() {
        points.entry(stream.to_owned()).or_insert(number);
    }
    Ok(Facts::Read(Box::new(FactsRun {
        rule,
        budget: FactsBudget(rule.facts_query_budget),
        watch,
        points,
        reached: Vec::new(),
        start: None,
        rules: BTreeMap::new(),
        marks,
    })))
}

/// Reads every repository the installations list, a stream each, from `lane`. Under the
/// eligibility rule, each set of facts the run leaves unread is logged (`out.log`) beside its
/// warning.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one run's whole context: what it reads, where from, and where it writes, in the order it does"
)]
fn fetch_with_api<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    lane: &dyn bus::Lane,
    out: &mut Out<'_>,
    governor: &mut Governor,
) -> Result<()> {
    let Some((planned, events)) = source_plan(
        request,
        config,
        installations,
        excluded,
        api,
        lane,
        out,
        governor,
    )?
    else {
        return Ok(());
    };
    let Planned {
        repos,
        public_ids,
        uninstalled_ids,
        served_ids,
        withheld,
        any_throttled,
        listing_unread,
        streams,
        unreached,
        mut state,
        outside,
        early,
        stopped,
    } = planned;
    let rule = config.rule()?;
    let asked = config.asked();
    // The lane says what changed in an installed repository; only public ones are asked, and
    // of those the store serves, when they last changed ([`bus::Run::select`]).
    let public: Vec<_> = repos
        .iter()
        .filter(|(_, repo)| uninstalled_ids.contains(&repo.id))
        .cloned()
        .collect();
    let prepass = unchanged_repositories(
        &public,
        &served_ids,
        request,
        &state,
        early,
        api,
        out.sink,
        asked,
        governor,
    )?;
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
    // The run's reads mark items and finish them; the state saves the marks again at its end.
    let mut facts = facts_run(rule.as_ref(), request, &mut state, out)?;
    // The run starts at the repository the last run's budget stopped at and goes round, so the
    // budget reaches every installed repository in turn rather than the same ones first on every
    // run. Those no installation lists get what is left ([`reading_order`]). A repository its
    // installation's rate floor or GitHub's throttle held does not move that start: its
    // installation's next answer decides when it is read, and a start pinned to it would read the
    // other installations from their first repository on every run. A point in an installation
    // that did not answer this run is kept for the run that reads it.
    let previous = state.first.take();
    let start = starting_repository(
        &repos,
        &uninstalled_ids,
        facts.run().map(|run| &*run),
        previous.as_deref(),
    );
    if let Some(run) = facts.run() {
        run.start = repos.get(start).map(|(_, repo)| stream_id(repo));
    }
    // A start at a repository the deployment excludes is no start: that repository is not read.
    let unplanned = previous.filter(|first| !streams.contains(first) && !withheld.contains(first));
    let first_stopped = read_repositories(
        &mut RepositoryPass {
            repos: &repos,
            public_ids: &public_ids,
            unchanged: &prepass.unchanged,
            changed: &prepass.changed,
            start,
            repo_budget: config.repo_budget,
            config,
            uninstalled_ids: &uninstalled_ids,
            served_ids: &served_ids,
            events,
        },
        &hold,
        api,
        governor,
        &mut state,
        &mut facts,
        out,
    )?;
    hold_stopped(stopped, config, &hold, &mut state, out)?;
    hold_unreached(request, &exclusion, unreached, &mut state, out)?;
    // The person's items outside the listed repositories spend what the listed ones leave.
    if let Some(plan) = outside {
        outside::read(plan, request, api, governor, out)?;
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

/// Holds the stream of each public repository of `stopped`, which GitHub's rate limit stopped
/// the run before it read, as [`read_repositories`] holds a repository the stop blocked: with
/// the cursor it was given and the stop's reason ([`collect::held_stream_after_limit`]), and
/// the state a blocked read leaves.
fn hold_stopped(
    stopped: Vec<planning::StoppedRead>,
    config: &GithubConfig,
    hold: &Hold<'_>,
    state: &mut State,
    out: &mut Out<'_>,
) -> Result<()> {
    for planning::StoppedRead {
        stream,
        named,
        reason,
    } in stopped
    {
        let given = hold.request.cursors.get(&stream);
        let kept = state.skip(&stream, given.map(String::as_str));
        let collected = collect::held_stream_after_limit(hold, &stream, kept, reason, None);
        let mode = if config.reads_comments_of(&named.owner, &named.name) {
            collect::CommentMode::Repository { unchanged: None }
        } else {
            collect::CommentMode::Item
        };
        state.note_comment_coverage(&stream, mode, collected.as_ref().ok(), out.log);
        log_request_counts(
            out,
            &stream,
            (RestCounts::default(), 0),
            request_stop(&collected, Some(reason), false),
        );
        mark_stream_state(state, &stream, &collected, false, &mut None);
        emit_repository(&stream, collected, false, out)?;
    }
    Ok(())
}

/// What the run reads: the plan its listings make, and the lane's window. A stale lane holds
/// every cursor instead, and plans nothing.
#[allow(
    clippy::too_many_arguments,
    reason = "one run's whole context: what it reads, where from, and where it writes"
)]
fn source_plan<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    lane: &dyn bus::Lane,
    out: &mut Out<'_>,
    governor: &mut Governor,
) -> Result<Option<(Planned, bus::Run)>> {
    let window = match lane.bounds(chrono::Utc::now())? {
        bus::Liveness::Live(mut window) => {
            window.to = window.to.min(request.window_end);
            window
        }
        bus::Liveness::Stale(newest) => {
            hold_stale(request, excluded, newest, out)?;
            return Ok(None);
        }
    };
    let (planned, batch) = plan_event_run(
        request,
        config,
        installations,
        excluded,
        api,
        out,
        EventPlan {
            governor,
            lane,
            window,
        },
    )?;
    Ok(Some((planned, bus::Run::new(window, batch))))
}

struct EventPlan<'a> {
    governor: &'a mut Governor,
    lane: &'a dyn bus::Lane,
    window: bus::Window,
}

fn plan_event_run<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    out: &mut Out<'_>,
    plan: EventPlan<'_>,
) -> Result<(Planned, bus::Batch)> {
    let EventPlan {
        governor,
        lane,
        window,
    } = plan;
    let (mut state, warnings) = State::load(&request.state_dir)?;
    let scope = bus::scope(lane, installations, request, excluded)?;
    if state
        .catalog
        .as_ref()
        .is_some_and(|catalog| catalog.scope != scope)
    {
        state.events.clear();
        state.catalog = None;
    }
    // A catalog checked longer ago than the shared read reaches is listed again, so the read
    // never widens to find the installation deliveries since.
    let existing = state.catalog.as_ref().filter(|catalog| {
        catalog.scope == scope
            && window.can_resume(catalog.checked)
            && window.recent(catalog.checked)
    });
    let options = if let Some(catalog) = existing {
        let repos = catalog.repos.values().flatten();
        let reads = window.reads(request, &state, repos.clone());
        let batch = bus::read_lane(lane, window, reads, bus::owners(repos))?;
        let reuse = !batch.refreshes(installations, catalog, request, window.to);
        Some((batch, reuse))
    } else {
        None
    };
    let reuse = options.as_ref().is_some_and(|(_, reuse)| *reuse);
    let planned = planning::plan(
        request,
        config,
        installations,
        excluded,
        api,
        out.sink,
        bus::Discovery {
            governor,
            state,
            warnings,
            scope,
            to: window.to,
            reuse,
        },
    )?;
    let mut batch = if let Some((batch, _)) = options {
        batch
    } else {
        let repos = planned
            .repos
            .iter()
            .filter(|(_, repo)| !planned.uninstalled_ids.contains(&repo.id))
            .map(|(_, repo)| repo);
        let reads = window.reads(request, &planned.state, repos.clone());
        bus::read_lane(lane, window, reads, bus::owners(repos))?
    };
    // Only the listings say which public repositories the store serves, and by which ids, so
    // those are read once the run is planned, each by itself.
    let served = planned
        .repos
        .iter()
        .filter(|(_, repo)| planned.served_ids.contains(&repo.id))
        .map(|(_, repo)| repo);
    bus::read_served(lane, window, request, &planned.state, served, &mut batch)?;
    Ok((planned, batch))
}

fn hold_stale(
    request: &FetchRequest,
    excluded: &Excluded,
    newest: Option<chrono::DateTime<chrono::Utc>>,
    out: &mut Out<'_>,
) -> Result<()> {
    let since = newest.map_or_else(|| "unknown".to_owned(), |time| time.to_rfc3339());
    eprintln!("ctx fetch: source github: stale since {since}");
    eprintln!("ctx fetch: source github: events=0 rest=0");
    let (state, _) = State::load(&request.state_dir)?;
    let patterns = planning::Patterns::new(request)?;
    let streams: Vec<_> = request
        .cursors
        .keys()
        .filter(|stream| {
            stream
                .strip_prefix("github:")
                .is_some_and(|repo| !patterns.exclude_whole(repo))
                && (excluded.ids.is_empty()
                    || state
                        .ids
                        .get(*stream)
                        .is_some_and(|id| !excluded.ids.contains(id)))
        })
        .cloned()
        .collect();
    (out.sink)(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: OPS.to_vec(),
        verbatim: true,
        unlisted: streams.is_empty(),
        streams: streams.clone(),
    })?;
    for stream in streams {
        log_request_counts(
            out,
            &stream,
            (RestCounts::default(), 0),
            Some("event-store-stale"),
        );
        let cursor = request
            .cursors
            .get(&stream)
            .context("stale stream has no stored cursor")?;
        super::emit_stream_with_stop(
            &stream,
            Ok((Vec::<Warning>::new(), Vec::new(), cursor.clone())),
            true,
            out.sink,
        )?;
    }
    Ok(())
}

struct RepositoryPass<'a> {
    repos: &'a [(u64, Repo)],
    public_ids: &'a BTreeSet<u64>,
    unchanged: &'a BTreeMap<String, Option<String>>,
    /// When GitHub's pre-pass says each public repository the store serves last changed, by
    /// stream ([`activity::Prepass::changed`]).
    changed: &'a BTreeMap<String, Option<chrono::DateTime<chrono::Utc>>>,
    start: usize,
    repo_budget: u32,
    config: &'a GithubConfig,
    uninstalled_ids: &'a BTreeSet<u64>,
    /// The public repositories among `uninstalled_ids` the run reads from the event store.
    served_ids: &'a BTreeSet<u64>,
    events: bus::Run,
}

impl<'a> RepositoryPass<'a> {
    /// The most REST requests a run spends on one repository.
    fn requests(&self) -> u32 {
        self.repo_budget.min(self.config.request_budget)
    }

    /// How the run reads `repo`'s comments, `unchanged` when the pre-pass found its stream so.
    fn comment_mode(
        &self,
        repo: &Repo,
        unchanged: Option<&'a Option<String>>,
    ) -> collect::CommentMode<'a> {
        if self.config.reads_repository_comments(repo) {
            collect::CommentMode::Repository { unchanged }
        } else {
            collect::CommentMode::Item
        }
    }

    /// What GitHub's pre-pass says of when `stream`, a public repository the store serves,
    /// last changed.
    fn changed(&self, stream: &str) -> bus::Changed {
        match self.changed.get(stream) {
            None => bus::Changed::Unknown,
            Some(None) => bus::Changed::Never,
            Some(Some(at)) => bus::Changed::At(*at),
        }
    }
}

fn refresh_installation<C: GithubApi + ?Sized>(
    api: &C,
    reading: &mut Option<u64>,
    installation: u64,
) -> Result<()> {
    if *reading != Some(installation) {
        api.read_tokens_again()?;
        *reading = Some(installation);
    }
    Ok(())
}

#[allow(clippy::too_many_lines)] // One loop owns the token, quota and terminal message for each repository.
fn read_repositories<C: GithubApi + ?Sized>(
    pass: &mut RepositoryPass<'_>,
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
    for (installation, repo) in reading_order(pass.repos, pass.start, pass.uninstalled_ids) {
        let stream = stream_id(repo);
        let kept = state.skip(&stream, request.cursors.get(&stream).map(String::as_str));
        let mut reader = Reader::for_repository(api, *installation, governor, pass.repo_budget);
        let served = pass.served_ids.contains(&repo.id);
        let from_rest = pass.uninstalled_ids.contains(&repo.id) && !served;
        let after_lane = if from_rest {
            after_the_lane(request, &state.events, repo)
        } else {
            None
        };
        // The pre-pass compared GitHub with the cursor, not with where the REST read starts.
        let unchanged = pass.unchanged.get(&stream).filter(|_| after_lane.is_none());
        let comment_mode = pass.comment_mode(repo, unchanged);
        let blocked = reader.stop_reason();
        let head = unchanged.filter(|_| comment_mode == collect::CommentMode::Item);
        let watched = if blocked.is_none() {
            watched_items(facts, &stream)
        } else {
            Watched::default()
        };
        let selection = if from_rest {
            None
        } else {
            let changed = served.then(|| pass.changed(&stream));
            let selected =
                pass.events
                    .select(repo, request, &state.events, pass.requests(), changed);
            let end = selected.end;
            Some((selected, end))
        };
        // With no answer from GitHub's pre-pass, a served repository is read from the store all
        // the same and holds its cursor ([`bus::Selection::unconfirmed`]).
        let unconfirmed = blocked.is_none()
            && selection
                .as_ref()
                .is_some_and(|(selected, _)| selected.unconfirmed && selected.fallback.is_none());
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
        } else if let Some((selected, to)) = selection
            .as_ref()
            .filter(|(selected, _)| selected.fallback.is_none())
        {
            if unconfirmed {
                (out.log)(Event::CursorHeld {
                    stream: stream.clone(),
                    why: bus::ACTIVITY_UNREAD,
                });
            }
            collect_bus_repo(
                repo,
                collect::RepoWindow {
                    request,
                    exclusion: hold.exclusion,
                    comment_mode,
                },
                selected,
                *to,
                facts,
                &mut reader,
                served,
            )
            .map(|mut collected| {
                if unconfirmed {
                    hold_unconfirmed(&mut collected, request.cursors.get(&stream), kept);
                }
                collected
            })
        } else {
            let why = selection
                .as_ref()
                .and_then(|(selected, _)| selected.fallback);
            if let Some(why) = why {
                (out.log)(Event::RestFeed {
                    stream: stream.clone(),
                    why,
                });
            }
            let window = collect::RepoWindow {
                request: after_lane.as_ref().unwrap_or(request),
                exclusion: hold.exclusion,
                comment_mode,
            };
            refresh_installation(api, &mut reading, *installation)
                .and_then(|()| {
                    collect_repo(
                        repo,
                        window,
                        kept.filter(|_| after_lane.is_none()),
                        facts,
                        &mut reader,
                        (comment_mode != collect::CommentMode::Item)
                            .then(|| state.comment_parents.entry(stream.clone()).or_default()),
                    )
                })
                .map(|mut collected| {
                    if why == Some(bus::STORE_SILENT) {
                        collected.warnings.push(store_silent());
                    }
                    collected
                })
        };
        // A read that failed stores nothing, so it gives back what it took, as a held one does.
        if result.is_err() {
            restore_watched(facts, &stream, &watched);
        }
        let counts = (reader.rest_counts, reader.graphql_items);
        let (event_count, checkpoint) = events_checkpoint(
            selection,
            &result,
            request.cursors.get(&stream),
            matches!(facts, Facts::Held) || reader.globally_stopped() || unconfirmed,
        );
        pass.events.count += event_count;
        pass.events.rest += u64::from(counts.0.total());
        if let Some(checkpoint) = checkpoint {
            state.events.insert(stream.clone(), checkpoint);
        }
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
        // The stream's marks end with its read, and a mark it adds is saved before its cursor
        // moves past the item's delivery.
        let collected = end_marks(
            facts,
            &stream,
            &watched,
            collected,
            request.cursors.get(&stream),
            &request.state_dir,
        );
        // The store's checkpoint names the cursor its last read published, and so where the
        // next run would read REST from less [`bus::OVERLAP`]; once REST moves the cursor on,
        // the checkpoint names a cursor the stream no longer holds.
        if after_lane.is_some()
            && collected
                .as_ref()
                .is_ok_and(|collected| request.cursors.get(&stream) != Some(&collected.cursor))
        {
            state.events.remove(&stream);
        }
        let facts_held = blocked.is_none() && matches!(facts, Facts::Held);
        state.note_comment_coverage(&stream, comment_mode, collected.as_ref().ok(), out.log);
        log_request_counts(
            out,
            &stream,
            counts,
            request_stop(&collected, limited, facts_held)
                .or_else(|| unconfirmed.then_some(bus::ACTIVITY_UNREAD)),
        );
        let collected = match collected {
            Ok(collected) if head.is_some() && blocked.is_none() => {
                emit_unchanged(out, state, &stream, collected, facts_held)?;
                continue;
            }
            collected => collected,
        };
        // A stream holds its cursor when its item facts cannot be read or GitHub gave no answer.
        let cursor_held = facts_held || unconfirmed;
        mark_stream_state(state, &stream, &collected, cursor_held, &mut first_stopped);
        emit_repository(&stream, collected, cursor_held, out)?;
    }
    finish_missing_reads(missing, api, governor, state, facts, out)?;
    eprintln!(
        "ctx fetch: source github: events={} rest={}",
        pass.events.count, pass.events.rest
    );
    Ok(first_stopped)
}

/// Reads `repo`'s deliveries `selected` names to `to`. A public repository the store serves
/// (`served`) reads the facts of its whole watch list too, as its REST read did.
fn collect_bus_repo<C: GithubApi + ?Sized>(
    repo: &Repo,
    window: collect::RepoWindow<'_>,
    selected: &bus::Selection<'_>,
    to: chrono::DateTime<chrono::Utc>,
    facts: &mut Facts<'_>,
    reader: &mut Reader<'_, C>,
    served: bool,
) -> Result<Collected> {
    let cursor = window
        .request
        .cursors
        .get(&stream_id(repo))
        .context("event stream has no stored cursor")?;
    let since = selected
        .position
        .as_ref()
        .context("event stream has no REST position")?
        .stored;
    let (mut collected, head) = collect::collect_events(
        bus::changes::Projection {
            repo,
            window,
            since,
            resumes_events: selected.resumes_events(),
        },
        &selected.events,
        cursor,
        facts,
        reader,
        served,
    )?;
    if event_complete(&collected) && !matches!(facts, Facts::Held) {
        collected.cursor = selected.cursor(to, head);
    }
    Ok(collected)
}

/// The request to read `repo`, a public repository the store no longer serves, through REST
/// with, when the store's read published its cursor (its checkpoint in `saved` names that
/// cursor): its cursor moved back to [`bus::OVERLAP`] before where the store's read ended. A
/// change shortly before that end whose delivery the store wrote after it would have reached
/// the store's next read; the REST feed, which lists what changed since the cursor's time,
/// lists it from there. What the store's read stored comes again as the same version, which
/// the fetch takes as delivered again. `None` for any other repository, and for a cursor part
/// way through a read, which REST resumes as it is.
fn after_the_lane(
    request: &FetchRequest,
    saved: &BTreeMap<String, cursor_state::EventCursor>,
    repo: &Repo,
) -> Option<FetchRequest> {
    let stream = stream_id(repo);
    let checkpoint = saved
        .get(&stream)
        .filter(|saved| request.cursors.get(&stream) == Some(&saved.cursor))?;
    let position = bus::position(request, repo)?;
    if position.after.is_some()
        || position.past != 0
        || position.reading.is_some()
        || position.rewound
        || position.resume != position.stored
    {
        return None;
    }
    let from = position.stored.min(checkpoint.to) - bus::OVERLAP;
    let cursor = Position {
        resume: from,
        stored: from,
        after: None,
        past: 0,
        head: position.head,
        reading: None,
        rewound: false,
    }
    .cursor();
    let mut moved = request.clone();
    moved.cursors.insert(stream, cursor);
    Some(moved)
}

/// The warning of a public repository the store serves whose read went through its REST feed
/// because GitHub shows a change the store holds no delivery for ([`bus::STORE_SILENT`]): a
/// key that names it by mistake, or a store that stopped receiving it, costs the REST feed on
/// every run, so the deployment is told.
fn store_silent() -> Warning {
    Warning::new(
        "public_repositories_from_events names this repository, but the GitHub event store holds no delivery of a change GitHub shows in it, so this run read it through its REST feed; check that another installation of the webhook app sends its deliveries",
    )
}

/// Ends the read of a public repository the store serves, which GitHub gave no answer of
/// ([`bus::ACTIVITY_UNREAD`]), with the cursor it was `given` and the issue `kept` beside it.
/// Its deliveries are sent, but the run cannot tell that the store still receives it, so the
/// next run that GitHub answers reads the same window again, checks the store, and moves the
/// cursor; what comes again unchanged is not new. The stream says it stopped, so its lag
/// shows how long GitHub gives no answer.
fn hold_unconfirmed(collected: &mut Collected, given: Option<&String>, kept: Option<u64>) {
    if let Some(given) = given {
        collected.cursor.clone_from(given);
        collected.skip = kept;
    }
    collected.warnings.push(Warning::new(
        "activity-unread: GitHub gave no answer of when this repository last changed, so this run read it from the GitHub event store without checking that the store holds its newest change; its cursor is held for the next fetch",
    ));
}

fn events_checkpoint(
    selection: Option<(bus::Selection<'_>, chrono::DateTime<chrono::Utc>)>,
    result: &Result<Collected>,
    given: Option<&String>,
    held: bool,
) -> (usize, Option<cursor_state::EventCursor>) {
    let Some((selected, to)) = selection else {
        return (0, None);
    };
    let checkpoint = result
        .as_ref()
        .ok()
        .filter(|collected| {
            !held
                && event_complete(collected)
                && (given != Some(&collected.cursor) || collected.records.is_empty())
        })
        .map(|collected| selected.checkpoint(&collected.cursor, to));
    (selected.events.len(), checkpoint)
}

/// Whether a delivery window read to its end and holds nothing back, so its cursor and the
/// store's checkpoint move: no read stopped it and no item changed after its end. An item whose
/// facts a spent budget, an unanswered query or a page cut short left unread holds nothing: its
/// mark has the next event window read it ([`cursor_state::State::unread_items`]).
fn event_complete(collected: &Collected) -> bool {
    collected.stop.is_none() && collected.held == 0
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
            log_request_counts(out, &stream, (rest, graphql_items), Some(stopped));
            if retired {
                state.forget(&stream);
                if let Some(facts) = facts.run() {
                    facts.watch.forget_stream(&stream);
                    facts.marks.forget(&stream);
                    facts.points.remove(&stream);
                    facts.reached.retain(|(read, _)| *read != stream);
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
/// names that issue, as the source holds it, and a lists cursor without each item such a
/// pattern names ([`outside::Cursor`]). The fetch writes this as the stream's `cursor_used`, and
/// writes none for a cursor this build cannot read, which could name an issue a pattern names.
pub(crate) fn cursor_in_window(
    stream: &str,
    cursor: &str,
    scheme: &str,
    exclusion: &Exclusion,
) -> Option<String> {
    if let Some(lists) = outside::Cursor::parse(cursor) {
        return lists.ok().map(|lists| {
            lists
                .without(|repository, number| {
                    collect::excludes_issue(exclusion, scheme, repository, number)
                })
                .to_string()
        });
    }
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

/// What a stream's fact reads held before a read: its watch list's entries, and its items whose
/// facts an earlier read left unread. A read whose records are dropped gives them back
/// ([`restore_watched`]).
#[derive(Default)]
struct Watched {
    entries: Vec<(u64, Option<watch::Pull>)>,
    unread: Vec<u64>,
}

fn watched_items(facts: &mut Facts<'_>, stream: &str) -> Watched {
    facts
        .run()
        .map(|facts| Watched {
            entries: facts.watch.entries(stream),
            unread: facts.marks.unread(stream).collect(),
        })
        .unwrap_or_default()
}

/// A held stream drops its records, so items watched or marked before the read must be
/// revisited, and no mark the read finished is taken away.
fn restore_watched(facts: &mut Facts<'_>, stream: &str, watched: &Watched) {
    if let Some(facts) = facts.run() {
        for (number, pull) in &watched.entries {
            facts.watch.restore(stream, *number, pull.clone());
        }
        facts.marks.restore(stream, &watched.unread);
    }
}

/// Ends `stream`'s marks with its read, `collected`, whose stream was `given` its cursor
/// ([`marks::RunMarks::end`]). The fetch stores the window, and moves the cursor, only after
/// the source has ended, and the source saves its state only at its end; so a stream whose
/// cursor moves while it marks an item the state file does not mark has the marks and the
/// watch list saved first ([`save_marks`]), else a failed save at the end would leave the
/// cursor past the item's delivery with nothing to read it again. When that save fails, the
/// stream ends with the error, so its cursor stays, and its read gives back what it took.
fn end_marks(
    facts: &mut Facts<'_>,
    stream: &str,
    watched: &Watched,
    collected: Result<Collected>,
    given: Option<&String>,
    dir: &std::path::Path,
) -> Result<Collected> {
    let moved = collected
        .as_ref()
        .ok()
        .map(|read| read.cursor.clone())
        .filter(|cursor| given != Some(cursor));
    let saved = match facts.run() {
        Some(run) if moved.is_some() && run.marks.unsaved(stream) => save_marks(run, dir),
        _ => Ok(()),
    };
    if let Err(error) = saved {
        restore_watched(facts, stream, watched);
        return Err(error.context(
            "this read left an item's facts unread, and saving that failed, so the stream keeps its cursor",
        ));
    }
    if let Some(run) = facts.run() {
        run.marks.end(stream, moved.as_deref());
    }
    collected
}

/// Saves the watch list and the marks as they stand, before the run's end
/// ([`cursor_state::State::save_marks`]).
fn save_marks(run: &mut FactsRun<'_>, dir: &std::path::Path) -> Result<()> {
    run.watch.save(dir)?;
    let marks = run.marks.to_save();
    State::save_marks(dir, &marks)?;
    run.marks.saved(&marks);
    Ok(())
}

fn finish_source_run(
    mut state: State,
    withheld: &BTreeSet<String>,
    streams: &[String],
    any_throttled: bool,
    mut facts: Facts<'_>,
    state_dir: &std::path::Path,
) -> Result<()> {
    if let Some(run) = facts.run() {
        state.unread_items = run.marks.finish();
        state.fact_resume.clone_from(&run.points);
    }
    // The state never names a repository the deployment excludes, its event checkpoint included.
    for stream in withheld {
        state.unsettle(stream);
        state.events.remove(stream);
        state.unread_items.remove(stream);
        state.fact_resume.remove(stream);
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
    held: bool,
    first_stopped: &mut Option<String>,
) {
    match collected {
        Ok(collected) if collected.stop.is_none() && collected.held == 0 && !held => {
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

/// Emits a repository's stream, naming its history ([`Collected::history`]). It stopped before it
/// read to the window end when its reads stopped ([`Collected::stop`]), when a spent budget or
/// unanswered query left a watched item's facts for a later run ([`Collected::facts_left`]), or
/// when it holds its cursor (`held`) because its item facts cannot be read or, for a public
/// repository the store serves, GitHub gave no answer of when it last changed
/// ([`hold_unconfirmed`]). An item held past the window end is no stop: the stream read to the
/// window's end.
fn emit_repository(
    stream: &str,
    mut collected: Result<Collected>,
    held: bool,
    out: &mut Out<'_>,
) -> Result<()> {
    events::log_comment_scan_limit(out, stream, &collected);
    let stopped = held
        || collected
            .as_ref()
            .is_ok_and(|read| read.stop.is_some() || read.facts_left);
    let history = collected
        .as_mut()
        .map(|read| std::mem::take(&mut read.history))
        .unwrap_or_default();
    super::emit_stream_with_history(
        stream,
        collected.map(|collected| reported(collected, out.log)),
        stopped,
        history,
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

/// The repositories in the order a run reads them: round from `start`, and those no installation
/// lists after all the others. The run's REST requests and fact queries go in this order, so the
/// backlog of a repository `public_repositories` names spends only what the installed ones leave.
fn reading_order<'a>(
    repos: &'a [(u64, Repo)],
    start: usize,
    uninstalled_ids: &BTreeSet<u64>,
) -> Vec<&'a (u64, Repo)> {
    let round = repos.iter().cycle().skip(start).take(repos.len());
    let (uninstalled, mut order): (Vec<_>, Vec<_>) =
        round.partition(|(_, repo)| uninstalled_ids.contains(&repo.id));
    order.extend(uninstalled);
    order
}

/// Where the run's round starts: at the repository the last run's fact reads chose
/// ([`FactsRun::next_start`]), else at the one its REST requests stopped at (`previous`). An
/// installed one comes before one no installation lists, which is read last wherever the round
/// starts.
fn starting_repository(
    repos: &[(u64, Repo)],
    uninstalled_ids: &BTreeSet<u64>,
    facts: Option<&FactsRun<'_>>,
    previous: Option<&str>,
) -> usize {
    let resume = facts.and_then(|facts| facts.watch.resume().map(|(stream, _)| stream));
    let stops = || {
        [resume, previous].into_iter().flatten().filter_map(|stop| {
            repos
                .iter()
                .enumerate()
                .find(|(_, (_, repo))| stream_id(repo) == stop)
        })
    };
    stops()
        .find(|(_, (_, repo))| !uninstalled_ids.contains(&repo.id))
        .or_else(|| stops().next())
        .map_or(0, |(index, _)| index)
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
            facts::ItemReads::default(),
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
