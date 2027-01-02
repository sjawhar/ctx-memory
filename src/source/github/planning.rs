//! What one run of the GitHub source reads, and the hello that plans it.
//!
//! The installations' listings and the reads of the repositories `public_repositories` names
//! say which repositories a run reads ([`list_repositories`]), which of them the deployment
//! excludes, and which streams no listing reached while a listing was refused
//! ([`unreached_streams`]). A fetch run reads those public repositories from the pre-pass
//! queries it owes for them, sent first ([`activity::ask_before_hello`]), where those answer.
//! The person's items outside those repositories are found next ([`outside_plan`]). [`plan`]
//! sends the hello that declares them, and says which of the public repositories read that no
//! installation lists the GitHub event store serves (`public_repositories_from_events`,
//! [`Planned::served_ids`]).

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};

use crate::api::github::Repo;
use crate::exclude::Exclusion;
use crate::source::{content_net, emit_stream, emit_stream_with_stop, Warning, PROTOCOL_VERSION};

use super::activity::{self, Asked, Early};
use super::collect::{self, Governor, Reader};
use super::cursor_state::{Catalog, State};
use super::events::{Unread, UnreadReason};
use super::records::stream_id;
use super::{outside, public, Excluded, FetchRequest, GithubApi, GithubConfig, Message};

/// What every installation's listing names, and the reads of the repositories
/// `public_repositories` names, as one run reads them.
pub(super) struct Listed {
    /// The repositories to read, each with the installation whose token reads it, in listing
    /// order, the public repositories last.
    pub(super) repos: Vec<(u64, Repo)>,
    /// IDs explicitly configured as public, even if an installation also lists them.
    public_ids: BTreeSet<u64>,
    uninstalled_ids: BTreeSet<u64>,
    /// The id of each public repository read that no installation lists, by the lower-case
    /// stream of the name `public_repositories` gives it, which GitHub may now spell otherwise.
    read_as: BTreeMap<String, u64>,
    complete: bool,
    /// The streams of the repositories the deployment excludes, by id or by a pointer pattern
    /// that names each of their pointers ([`Patterns::exclude_whole`]), as GitHub names them
    /// now.
    pub(super) withheld: BTreeSet<String>,
    /// Whether GitHub refused to list an installation, to protect a rate limit, or gave no
    /// answer on a repository `public_repositories` names.
    pub(super) any_throttled: bool,
    /// What the run says of the listings and the public reads: each refused one, each one
    /// GitHub did not answer, and each listing that gave entries no id.
    warnings: Vec<Warning>,
    /// The facts those listings leave unread, each one a warning too.
    unread: Vec<Unread>,
    /// What the query before the hello said of the public repositories.
    early: Early,
    /// Each public repository GitHub's rate limit stopped the run before it read.
    stopped: Vec<StoppedRead>,
}

/// A public repository GitHub's rate limit stopped the run before it read, held as the stop
/// holds a read: the stream its cursor names, the name `public_repositories` gives, and the
/// stop's reason.
pub(super) struct StoppedRead {
    pub(super) stream: String,
    pub(super) named: public::Named,
    pub(super) reason: UnreadReason,
}

/// What a fetch run brings to its listings: the catalog's listings, when the run may reuse them,
/// and what says which public repositories its pre-pass owes a query ([`activity::owed`]).
struct RunListing<'a> {
    cached: Option<&'a Catalog>,
    request: &'a FetchRequest,
    state: &'a State,
    /// The names `public_repositories_from_events` gives.
    served: &'a [public::Named],
    asked: Asked,
}

/// The deployment's pointer patterns, as they fall on a repository's pointers under the source's
/// pointer scheme, which is a GitHub source's: GitHub names a repository the same in any case,
/// so a pattern names its pointers in any case ([`Exclusion::with_github_schemes`]), as
/// [`public::placed`] compares names.
pub(super) struct Patterns {
    exclusion: Exclusion,
    scheme: String,
}

impl Patterns {
    /// The patterns of `request`, under its scheme.
    pub(super) fn new(request: &FetchRequest) -> Result<Self> {
        let scheme = request.source.scheme.clone();
        Ok(Self {
            exclusion: Exclusion::new(&request.exclude)?.with_github_schemes([scheme.clone()]),
            scheme,
        })
    }

    /// No patterns.
    pub(super) fn none() -> Self {
        Self {
            exclusion: Exclusion::default(),
            scheme: "github".to_owned(),
        }
    }

    /// Whether the patterns name every pointer of `repository`, `owner/name`: each of its
    /// issues and pull requests (`#`) and each of its commits (`@`). Such a repository is not
    /// read, and nothing the run says names it.
    pub(super) fn exclude_whole(&self, repository: &str) -> bool {
        ['#', '@'].iter().all(|mark| {
            self.exclusion
                .covers(&format!("{}:{repository}{mark}", self.scheme))
        })
    }

    /// Whether the patterns name issue or pull request `number` of `repository`, `owner/name`,
    /// as [`collect::excludes_issue`] asks it of a stream's issues.
    pub(super) fn excludes_item(&self, repository: &str, number: u64) -> bool {
        collect::excludes_issue(&self.exclusion, &self.scheme, repository, number)
    }
}

/// The List-IDs `environment`, the value of `CTX_GMAIL_EXCLUDE_LIST_IDS`, names, lowercased.
pub(super) fn declared_list_ids(environment: Option<&str>) -> BTreeSet<String> {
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
pub(super) fn list_repositories<C: GithubApi + ?Sized>(
    installations: &[u64],
    excluded: &Excluded,
    patterns: &Patterns,
    public: &[public::Named],
    api: &C,
    governor: &mut Governor,
) -> Result<Listed> {
    list_with(
        installations,
        excluded,
        patterns,
        public,
        (api, governor),
        None,
    )
}

fn list_with<C: GithubApi + ?Sized>(
    installations: &[u64],
    excluded: &Excluded,
    patterns: &Patterns,
    public: &[public::Named],
    (api, governor): (&C, &mut Governor),
    run: Option<&RunListing<'_>>,
) -> Result<Listed> {
    let mut listed = Listed {
        repos: Vec::new(),
        public_ids: BTreeSet::new(),
        uninstalled_ids: BTreeSet::new(),
        read_as: BTreeMap::new(),
        complete: true,
        withheld: BTreeSet::new(),
        any_throttled: false,
        warnings: Vec::new(),
        unread: Vec::new(),
        early: Early::default(),
        stopped: Vec::new(),
    };
    let cached = run.and_then(|run| run.cached);
    let mut unidentified = Vec::new();
    for &installation in installations {
        let listing = match cached.and_then(|catalog| catalog.repos.get(&installation)) {
            Some(repos) => Some(crate::api::github::Listing {
                repos: repos.clone(),
                without_id: 0,
                complete: true,
            }),
            None => Reader::new(api, installation, governor)
                .repositories()
                .with_context(|| format!("listing repositories for installation {installation}"))?,
        };
        // GitHub refused to say what this installation covers, so none of its streams are known
        // this run. Their stored cursors stand untouched and the next fetch asks again.
        let Some(listing) = listing else {
            listed.any_throttled = true;
            listed.complete = false;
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
        listed.complete &= listing.complete;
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
        read_public(
            &mut listed,
            first,
            public,
            (excluded, patterns),
            (api, governor),
            run,
        )?;
    }
    Ok(listed)
}

/// Reads into `listed` each repository of `public` that no installation lists, with `first`'s
/// token ([`public::resolve`]): for a fetch `run`, from the first pre-pass query it owes for
/// them, sent first, where it answers ([`ask_owed`]).
fn read_public<C: GithubApi + ?Sized>(
    listed: &mut Listed,
    first: u64,
    public: &[public::Named],
    (excluded, patterns): (&Excluded, &Patterns),
    (api, governor): (&C, &mut Governor),
    run: Option<&RunListing<'_>>,
) -> Result<()> {
    let mut early = match run {
        Some(run) => ask_owed(
            public,
            listed,
            (excluded, patterns),
            run,
            first,
            (api, &mut *governor),
        ),
        None => Early::default(),
    };
    for named in public {
        let resolved = if let Some(resolved) = public::before_read(named, listed, patterns) {
            resolved
        } else {
            // After an early stop, a name whose stream has a cursor and an id an earlier listing
            // gave is held as the stop holds a read, or withheld when the deployment excludes
            // that id; any other is read as the stop refuses a read, with no request sent, since
            // nothing tells whether the deployment excludes it.
            let read = match (early.read(named), early.stopped()) {
                (Some(read), _) => read,
                (None, Some(reason)) if run.and_then(|run| known_id(named, run)).is_some() => {
                    hold_stopped(listed, named, excluded, run, reason);
                    continue;
                }
                (None, _) => public::read(first, named, api, &mut *governor)?,
            };
            public::by_read(named, listed, excluded, patterns, read)
        };
        match resolved {
            public::Public::Listed(_, repo) => {
                listed.public_ids.insert(repo.id);
            }
            public::Public::Withheld => {}
            public::Public::Excluded(repo) => withhold(listed, excluded, &repo),
            public::Public::Covered(repo) => {
                listed.withheld.insert(stream_id(&repo));
            }
            public::Public::Read(repo) => {
                early.bind(named, &repo);
                listed.public_ids.insert(repo.id);
                listed.uninstalled_ids.insert(repo.id);
                listed
                    .read_as
                    .insert(named.stream().to_ascii_lowercase(), repo.id);
                listed.repos.push((first, repo));
            }
            public::Public::Unreadable(gap, warning) => {
                listed.warnings.push(warning);
                listed.unread.push(gap);
            }
            public::Public::Unanswered(gap, warning) => {
                early.left_unread(named);
                listed.any_throttled = true;
                listed.warnings.push(warning);
                listed.unread.push(gap);
            }
        }
    }
    listed.early = early;
    Ok(())
}

/// Holds `named`, which GitHub's rate limit stopped the run before it read, under the stream
/// its cursor names, with the stop's `reason`; or withholds it, when the id an earlier listing
/// gave that stream is one the deployment excludes now.
fn hold_stopped(
    listed: &mut Listed,
    named: &public::Named,
    excluded: &Excluded,
    run: Option<&RunListing<'_>>,
    reason: UnreadReason,
) {
    let stream = run
        .and_then(|run| activity::cursor_of(named, run.request))
        .map_or_else(|| named.stream(), |(stream, _)| stream.clone());
    let known = run.and_then(|run| run.state.ids.get(&stream));
    if known.is_some_and(|id| excluded.ids.contains(id)) {
        listed.withheld.insert(stream);
    } else if !listed
        .stopped
        .iter()
        .any(|held| held.stream.eq_ignore_ascii_case(&stream))
    {
        listed.stopped.push(StoppedRead {
            stream,
            named: named.clone(),
            reason,
        });
    }
}

/// The id an earlier listing gave the stream of the cursor `run` gives `named`
/// ([`activity::cursor_of`]), when it gave one.
fn known_id(named: &public::Named, run: &RunListing<'_>) -> Option<u64> {
    activity::cursor_of(named, run.request).and_then(|(key, _)| run.state.ids.get(key).copied())
}

/// Sends before the run's hello, with `installation`'s token, the first pre-pass query the run
/// owes ([`activity::owed`]) for the names of `public` it would read with `GET /repos`: each
/// that no listing places, whose every pointer `patterns` do not name, and whose stream an
/// earlier listing did not give an id `excluded` names, once by its lower-case stream, the
/// first 50 of them ([`activity::ask_before_hello`]).
///
/// It sends none when the state knows no id for the stream of a name it would ask, since the
/// deployment may exclude that repository, which the pre-pass after the hello would not ask.
///
/// It sends none when a name it does not ask could resolve to a repository the pre-pass after
/// the hello would ask otherwise than the early query does: a cursor no listing places and no
/// asked name's cursor names, of a stream that is settled, or of any stream when a name it does
/// not ask is one the event store serves; or the repository of a name the run owes a query only
/// because the event store serves it, which the run reads from the store only when that name is
/// the one it resolves first ([`Planned::served_ids`]). A repository renamed since its
/// configured name, whose stream a run already moved to the new name, is such a name; asked
/// after the hello, it would take a query of its own, and read by its stale name, it is not
/// read from the store.
fn ask_owed<C: GithubApi + ?Sized>(
    public: &[public::Named],
    listed: &Listed,
    (excluded, patterns): (&Excluded, &Patterns),
    run: &RunListing<'_>,
    installation: u64,
    (api, governor): (&C, &mut Governor),
) -> Early {
    let mut seen = BTreeSet::new();
    let (owed, unowed): (Vec<&public::Named>, Vec<&public::Named>) = public
        .iter()
        .filter(|named| seen.insert(named.stream().to_ascii_lowercase()))
        .filter(|named| public::before_read(named, listed, patterns).is_none())
        .partition(|named| activity::owed(named, run.request, run.state, run.served));
    let keys: BTreeSet<&String> = owed
        .iter()
        .filter_map(|named| activity::cursor_of(named, run.request))
        .map(|(key, _)| key)
        .collect();
    let served = unowed.iter().any(|named| named.among(run.served));
    let placed = |stream: &str| {
        listed
            .repos
            .iter()
            .any(|(_, repo)| stream_id(repo).eq_ignore_ascii_case(stream))
            || listed
                .withheld
                .iter()
                .any(|withheld| withheld.eq_ignore_ascii_case(stream))
    };
    let served_only = owed.iter().any(|named| {
        activity::cursor_of(named, run.request)
            .is_some_and(|(key, _)| activity::askable(run.request, run.state, key, false).is_none())
    });
    let could_miss = !unowed.is_empty()
        && (served_only
            || run.request.cursors.keys().any(|stream| {
                stream.starts_with("github:")
                    && !stream.starts_with("github:@")
                    && !keys.contains(stream)
                    && !placed(stream)
                    && activity::askable(run.request, run.state, stream, served).is_some()
            }));
    if could_miss {
        return Early::default();
    }
    let ids: Option<Vec<u64>> = owed.iter().map(|named| known_id(named, run)).collect();
    let Some(ids) = ids else {
        return Early::default();
    };
    let owed: Vec<&public::Named> = owed
        .into_iter()
        .zip(ids)
        .filter(|(_, id)| !excluded.ids.contains(id))
        .map(|(named, _)| named)
        .collect();
    activity::ask_before_hello(&owed, run.served, installation, run.asked, (api, governor))
}

/// Drops `repo`, which the deployment excludes by id, logged by its stream. When
/// `CTX_GMAIL_EXCLUDE_LIST_IDS` does not name the List-ID of its current name, the run's
/// warning says so by its id alone, and the job log names the repository and that List-ID, so
/// the deployment sees a rename: a warning reaches the window's manifest, which the ingest
/// reads, and the List-ID holds the name ([`Warning::detail`]).
fn withhold(listed: &mut Listed, excluded: &Excluded, repo: &Repo) {
    let stream = stream_id(repo);
    content_net::withheld(&content_net::Hit::RepositoryId, &stream);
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

/// Sends each of `warnings` as a warning of the source as a whole.
fn warn(sink: &mut dyn FnMut(Message) -> Result<()>, warnings: Vec<Warning>) -> Result<()> {
    for warning in warnings {
        sink(warning.into_message(None))?;
    }
    Ok(())
}

/// What one run reads, as the installations' listings and the public reads name it, once the
/// hello that plans it and the warnings of the listings and of the state are sent.
pub(super) struct Planned {
    pub(super) repos: Vec<(u64, Repo)>,
    pub(super) public_ids: BTreeSet<u64>,
    pub(super) uninstalled_ids: BTreeSet<u64>,
    /// The ids among `uninstalled_ids` of the repositories `public_repositories_from_events`
    /// names, which the run reads from the GitHub event store as it reads an installed one.
    pub(super) served_ids: BTreeSet<u64>,
    pub(super) withheld: BTreeSet<String>,
    pub(super) any_throttled: bool,
    pub(super) listing_unread: Vec<Unread>,
    /// The streams of `repos`, then those of `stopped`.
    pub(super) streams: Vec<String>,
    /// The streams the run could not list ([`unreached_streams`]).
    pub(super) unreached: Vec<String>,
    pub(super) state: State,
    /// The person's items outside the listed repositories, which the run reads after them,
    /// when the configuration asks for them and every listing answered whole.
    pub(super) outside: Option<outside::Plan>,
    /// What the query before the hello said of the public repositories, for the pre-pass.
    pub(super) early: Early,
    /// Each public repository GitHub's rate limit stopped the run before it read, which the run
    /// holds as the stop holds a read.
    pub(super) stopped: Vec<StoppedRead>,
}

/// Lists the repositories, or takes the catalog's list when `discovery` may reuse it, finds the
/// person's items outside them ([`outside_plan`]), sends the hello that plans their streams and
/// those the run could not list, then the listings' warnings and the state's.
pub(super) fn plan<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    discovery: super::bus::Discovery<'_>,
) -> Result<Planned> {
    let super::bus::Discovery {
        governor,
        mut state,
        warnings,
        scope,
        to,
        reuse,
    } = discovery;
    let patterns = Patterns::new(request)?;
    let run = RunListing {
        cached: if reuse { state.catalog.as_ref() } else { None },
        request,
        state: &state,
        served: &config.public_repositories_from_events,
        asked: config.asked(),
    };
    let listed = list_with(
        installations,
        excluded,
        &patterns,
        &config.public_repositories,
        (api, &mut *governor),
        Some(&run),
    )?;
    if let Some(catalog) = state.catalog.as_mut().filter(|_| reuse && listed.complete) {
        catalog.checked = catalog.checked.max(to);
    } else if listed.complete {
        let mut repos: BTreeMap<_, Vec<_>> =
            installations.iter().map(|&id| (id, Vec::new())).collect();
        for (installation, repo) in &listed.repos {
            if !listed.uninstalled_ids.contains(&repo.id) {
                repos.entry(*installation).or_default().push(repo.clone());
            }
        }
        state.catalog = Some(super::cursor_state::Catalog {
            scope,
            checked: to,
            repos,
        });
    } else {
        state.catalog = None;
    }
    let outside = outside_plan(
        request,
        config,
        installations,
        excluded,
        &patterns,
        &listed,
        (api, governor),
    );
    finish_plan(
        request,
        excluded,
        sink,
        &patterns,
        (listed, &config.public_repositories_from_events),
        (state, warnings),
        outside,
    )
}

/// Finds the person's items outside the repositories the run lists, when the configuration
/// asks for them ([`outside`]). The items of a repository `listed` names, or withholds, or
/// `public_repositories` names, or whose id `excluded` names, stay with that reader or
/// unread. A run whose listings did not answer whole cannot tell those, so it finds nothing,
/// plans no lists stream, and leaves its cursor to the next run.
fn outside_plan<C: GithubApi + ?Sized>(
    request: &FetchRequest,
    config: &GithubConfig,
    installations: &[u64],
    excluded: &Excluded,
    patterns: &Patterns,
    listed: &Listed,
    (api, governor): (&C, &mut Governor),
) -> Option<outside::Plan> {
    let settings = config.outside_items.as_ref()?;
    let login = config.person_login.as_deref()?;
    let &installation = installations.first()?;
    if listed.any_throttled || !listed.complete {
        eprintln!(
            "ctx fetch: source github: a repository listing did not answer whole, so the person's items outside the listed repositories wait for the next fetch"
        );
        return None;
    }
    let mut taken = outside::Taken::default();
    for (_, repo) in &listed.repos {
        taken.name(&format!("{}/{}", repo.owner, repo.name));
        taken.id(repo.id);
    }
    for stream in &listed.withheld {
        taken.name(stream.strip_prefix("github:").unwrap_or(stream));
    }
    for named in &config.public_repositories {
        taken.name(&named.to_string());
    }
    for &id in &excluded.ids {
        taken.id(id);
    }
    Some(outside::discover(
        &outside::Ask {
            request,
            settings,
            login,
            taken: &taken,
            patterns,
            installation,
        },
        api,
        governor,
    ))
}

fn finish_plan(
    request: &FetchRequest,
    excluded: &Excluded,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    patterns: &Patterns,
    (listed, served): (Listed, &[public::Named]),
    (mut state, warnings): (State, Vec<Warning>),
    outside: Option<outside::Plan>,
) -> Result<Planned> {
    let Listed {
        repos,
        public_ids,
        uninstalled_ids,
        read_as,
        withheld,
        any_throttled,
        warnings: listing_warnings,
        unread: listing_unread,
        early,
        stopped,
        ..
    } = listed;
    let served_ids = served
        .iter()
        .filter_map(|named| read_as.get(&named.stream().to_ascii_lowercase()))
        .copied()
        .collect();
    let streams: Vec<String> = repos
        .iter()
        .map(|(_, repo)| stream_id(repo))
        .chain(stopped.iter().map(|held| held.stream.clone()))
        .collect();
    let known = Some(&state.ids);
    let unreached = unreached_streams(
        request,
        any_throttled,
        &streams,
        known,
        &excluded.ids,
        patterns,
    );
    let outside_streams = outside.as_ref().map(outside::Plan::streams);
    hello_declaring(
        request,
        (
            &streams,
            &unreached,
            outside_streams.as_deref().unwrap_or_default(),
        ),
        any_throttled,
        sink,
    )?;
    warn(sink, listing_warnings)?;
    note_ids(&mut state, &repos, &excluded.ids, patterns);
    warn(sink, warnings)?;
    Ok(Planned {
        repos,
        public_ids,
        uninstalled_ids,
        served_ids,
        withheld,
        any_throttled,
        listing_unread,
        streams,
        unreached,
        state,
        outside,
        early,
        stopped,
    })
}

/// Ends each stream of `unreached` with its cursor held and `stopped` ([`unreached_streams`]):
/// the cursor it was given as a run holds it ([`collect::Given::read`]), with the issue the
/// state keeps beside it, which the state keeps beside the held cursor in turn. A cursor this
/// build cannot read ends that stream with its error, as a read of the stream would, and the
/// run goes on: the other streams' cursors and the skips beside them are still the run's to
/// write, and the stream holds no cursor, since an unread one can name an issue a pattern names.
pub(super) fn hold_unreached(
    request: &FetchRequest,
    exclusion: &Exclusion,
    unreached: Vec<String>,
    state: &mut State,
    out: &mut super::Out<'_>,
) -> Result<()> {
    let scheme = request.source.scheme.as_str();
    for stream in unreached {
        let kept = state.skip(&stream, request.cursors.get(&stream).map(String::as_str));
        let repository = stream.strip_prefix("github:").unwrap_or(&stream).to_owned();
        let given = collect::Given::read(request, &stream, kept, |number| {
            collect::excludes_issue(exclusion, scheme, &repository, number)
        });
        let stopped = if given.is_ok() {
            "repository-unreached"
        } else {
            "repository-error"
        };
        super::log_request_counts(
            out,
            &stream,
            (super::RestCounts::default(), 0),
            Some(stopped),
        );
        let given = match given {
            Ok(given) => given,
            Err(error) => {
                emit_stream::<Warning>(&stream, Err(error), out.sink)?;
                continue;
            }
        };
        state.note_skip(&stream, &given.cursor, given.skip);
        let held = Ok((Vec::<Warning>::new(), Vec::new(), given.cursor));
        emit_stream_with_stop(&stream, held, true, out.sink)?;
    }
    Ok(())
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
/// `unreached` ([`unreached_streams`]), then those of the person's items outside them
/// ([`outside::Plan::streams`]). When a listing was refused (`any_throttled`) and the run can
/// name no stream, the hello says the streams are unlisted: the run could not tell which they
/// are, so the fetch keeps counting their lag rather than forget them, and names none.
fn hello_declaring(
    request: &FetchRequest,
    (streams, unreached, outside): (&[String], &[String], &[String]),
    any_throttled: bool,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let declared: Vec<String> = streams
        .iter()
        .chain(unreached)
        .chain(outside)
        .cloned()
        .collect();
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: super::OPS.to_vec(),
        verbatim: true,
        unlisted: any_throttled && declared.is_empty(),
        streams: declared,
    })
}

/// The streams this run's cursors name that no listing reached while GitHub refused an
/// installation's listing or gave no answer on a public repository (`any_throttled`). Any of
/// them can be a repository the run could not list: each is declared and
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
) -> Vec<String> {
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
        .map(|(stream, _)| stream.clone())
        .collect()
}
