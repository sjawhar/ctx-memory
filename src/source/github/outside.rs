//! The configured person's issues and pull requests in public repositories that no installation
//! lists and `public_repositories` does not name: the `outside_items` key.
//!
//! The person takes part in repositories the deployment's GitHub App is not installed on. A run
//! finds those items with two lists, and reads each item it finds alone: its own text, its
//! comments and review comments changed since the item was last read, and its reviews, never the
//! rest of its repository. Its text, when it was opened before then, and its reviews submitted
//! before then are history, which the fetch keeps only where a window delivered them before or
//! beside a new message of the item ([`SourceOutcome::history`](crate::source::SourceOutcome)).
//!
//! - GitHub's issue search, `involves:<login>` less the owners the key leaves out, once for
//!   issues and once for pull requests, as GitHub refuses an installation token's issue search
//!   that names neither `is:issue` nor `is:pr`. It asks for the items changed since
//!   [`LOOK_BACK`] before the last run's mark, as the search index can show a change late, with
//!   no upper bound, as an item that changed again after the window end can hold a comment
//!   within it. A full page splits its time range in two rather than following page numbers,
//!   since GitHub answers at most 1,000 results a query, and an item that changes moves within
//!   the order. An answer GitHub says is incomplete (`incomplete_results`), or a full page of a
//!   range too short to split, is read all the same, and the mark stays where that range
//!   started, so the next run searches it again.
//! - The person's public activity list (`/users/<login>/events/public`, at most 300 events),
//!   since search misses items: a pull request with a plain comment of the person's can be in no
//!   `involves:`, `commenter:` or `reviewed-by:` answer. GitHub says an event can appear up to
//!   6 hours after it happened, so the list is read back as far as the search ([`LOOK_BACK`]).
//!   An item only this list names is watched: it is read on every run until
//!   [`KEEP`] after its last activity, so a maintainer's later answer on it is read though
//!   neither list names it again. An item search names needs no watch, since its next change
//!   moves it into a later search's range, so search naming a watched item ends its watch.
//!   Watched items past what the request limit leaves take turns: a run reads first the item
//!   read longest ago.
//!
//! What another reader reads stays with it. An item of a repository an installation lists or
//! `public_repositories` names, of one the deployment excludes by id or by its patterns, or of
//! an owner the key leaves out, is dropped by its name or id before any request is sent for it.
//! Every other repository's own answer to `GET /repos/<owner>/<name>`, which the key's request
//! limit pays for once a run, decides: one GitHub says is private, or refuses, is dropped and
//! nothing names it, since search answers an installation's token with private repositories of
//! that installation's organization too. The repositories are read longest unread first, each
//! only while the limit left covers the items of those read before it, so each run reads items.
//! While GitHub gives no answer on one, or the limit does not reach it, the cursor keeps the
//! entries of its items until their watches end; an item a list named that the cursor has no
//! entry for holds the mark, since the cursor must not name a repository that may be private;
//! for a repository that does not answer, for at most [`MAX_HOLD`] of runs. The records are those an installed repository's items
//! give, in their repository's stream (`github:<owner>/<repo>`), under the same pointer form and
//! eligibility rule. No item facts (review requests, assignments) are read for them.
//!
//! The lists' position is the cursor of a stream of its own, `github:@<login>`, which holds no
//! record ([`Cursor`]). The items are found before the hello, which must name every stream the
//! run writes and must never name a private repository, with requests the key's request limit
//! pays and the run's budget does not; they are read after every listed repository, with what
//! both the key's limit and the run's budget leave. Items the run cannot read wait in the cursor
//! for the next run, whatever the lists say then.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Duration, Utc};
use serde::Deserialize;
use serde_json::Value;

use crate::api::client::percent_encode;
use crate::api::github::{api_base, is_gone, PageKind, Repo, RepositoryRead};
use crate::record::Record;
use crate::source::{
    emit_stream_with_history, emit_stream_with_stop, token_cursor, window_start, TokenCursor,
    Warning,
};

use super::bus::changes::belongs;
use super::collect::{self, Collected, Governor, Reader, Stop};
use super::cursor_state::rfc3339;
use super::events::{log_request_counts, RestCounts};
use super::planning::Patterns;
use super::public::Named;
use super::records::{issue_built, item_time, stream_id, Built, PAGE_SIZE};
use super::{FetchRequest, GithubApi, Out};

/// How long after an item's last activity a run still reads an item the activity list named.
///
/// Thirty days covers twice over the two weeks for which search was seen to miss a pull request
/// the person had commented on, and a month in which a maintainer does not answer. Each watched
/// item costs a request a run while it is watched, and any new activity on it, or a new action
/// of the person's, which the activity list names, watches it for thirty days more. Watching
/// every item for as long as it is open would grow that cost without bound.
pub(super) const KEEP: Duration = Duration::days(30);

/// How far back from the last run's mark a run reads both lists, and how long the cursor keeps
/// an item it read: as long as GitHub may take to first show a change in either. GitHub says an
/// event can appear in an activity list "from 30s to 6h" after it happened, as its documentation
/// of the events API says, and gives no bound for its issue search's index, which can show a
/// change late too. An item a list shows again unchanged within that time costs no request,
/// since the cursor says it was read past its change.
const LOOK_BACK: Duration = Duration::hours(6);

/// The pages of the activity list a run reads: GitHub serves 300 events, 100 a page.
const EVENT_PAGES: usize = 3;

/// The events GitHub serves of a person's activity list: a run that read this many and did
/// not reach the time it reads from cannot tell what lies past them.
const EVENT_CAP: usize = 300;

/// The owners the key may leave out: GitHub's issue search takes few user qualifiers.
const MAX_EXCLUDED_OWNERS: usize = 10;

/// The requests a run may send for these items when the key names no limit.
const DEFAULT_REQUEST_BUDGET: u32 = 100;

/// The activity list's events that name an issue or a pull request the person acted on.
const ITEM_EVENTS: [&str; 6] = [
    "IssuesEvent",
    "IssueCommentEvent",
    "PullRequestEvent",
    "PullRequestReviewEvent",
    "PullRequestReviewCommentEvent",
    "PullRequestReviewThreadEvent",
];

/// Why a run stopped short, as its `request-counts` line says.
const SEARCH_INCOMPLETE: &str = "search-incomplete";
const REPOSITORY_UNANSWERED: &str = "repository-unanswered";
const ITEM_ERROR: &str = "item-error";
const OUTSIDE_BUDGET: &str = "outside-budget";

/// Why a deleted item is no longer read.
const DELETED: &str = "GitHub answers 410 Gone to it, as for a deleted issue";

/// Why an item that moved to another repository is no longer read.
const MOVED: &str = "GitHub answers it with another item, as for one moved to another repository";

/// How long, in window ends, a new item of a repository GitHub gives no answer on holds the mark
/// at most: then the mark moves on, so a repository that never answers cannot keep each run
/// searching a growing range. A hold for a limit has no such bound: the repositories take turns,
/// so the next runs read on from it.
const MAX_HOLD: Duration = Duration::hours(24);

/// What the cursor's text starts with.
const ITEMS: &str = "items=";

/// What the part of the cursor that names where a hold began starts with.
const HELD: &str = "held~";

/// The `outside_items` key of a GitHub source: its presence turns the reader on, for the person
/// `person_login` names.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Settings {
    /// Owners whose repositories the reader leaves out, such as an organization another source
    /// reads; search leaves them out too, so their items cost no page.
    #[serde(default)]
    pub(super) exclude_owners: Vec<String>,
    /// The REST requests one run may send to find and read these items, taken only from what
    /// the repositories the run lists leave of the run's budget.
    #[serde(default = "default_budget")]
    pub(super) request_budget: u32,
}

const fn default_budget() -> u32 {
    DEFAULT_REQUEST_BUDGET
}

impl Settings {
    /// Checks the key, and `person_login`, which names the person whose items it reads and goes
    /// into a search and a URL path.
    pub(super) fn check(&self, person_login: Option<&str>) -> Result<()> {
        let login = person_login.context(
            "outside_items needs person_login, which names the person whose items it reads",
        )?;
        if !is_login(login) {
            bail!("outside_items needs person_login to be a GitHub login of letters, digits and -, not {login:?}");
        }
        if self.request_budget == 0 {
            bail!("outside_items.request_budget must be at least 1");
        }
        if self.exclude_owners.len() > MAX_EXCLUDED_OWNERS {
            bail!(
                "outside_items.exclude_owners names {} owners; GitHub's issue search takes at most {MAX_EXCLUDED_OWNERS}",
                self.exclude_owners.len()
            );
        }
        if let Some(owner) = self.exclude_owners.iter().find(|owner| !is_login(owner)) {
            bail!("outside_items.exclude_owners names {owner:?}, which is not a GitHub owner");
        }
        Ok(())
    }
}

/// Whether `text` has a GitHub login's characters: letters, digits and `-`.
pub(super) fn is_login(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// The lists stream of `login`, `github:@<login>` in lower case: `@` is in no repository's
/// owner, so it is no repository's stream.
pub(super) fn stream(login: &str) -> String {
    format!("github:@{}", login.to_ascii_lowercase())
}

/// The search for `login`'s issues, or pull requests (`pulls`), changed from `from` to `to`, or
/// since `from` when `to` is `None`, less the repositories of `owners`, oldest change first.
pub(super) fn search_url(
    base: &str,
    login: &str,
    pulls: bool,
    from: DateTime<Utc>,
    to: Option<DateTime<Utc>>,
    owners: &[String],
) -> String {
    let kind = if pulls { "pr" } else { "issue" };
    let range = match to {
        Some(to) => format!("{}..{}", rfc3339(from), rfc3339(to)),
        None => format!(">={}", rfc3339(from)),
    };
    let mut query = format!("involves:{login} is:{kind} updated:{range}");
    for owner in owners {
        query.push_str(" -user:");
        query.push_str(owner);
    }
    format!(
        "{base}/search/issues?q={}&sort=updated&order=asc&per_page={PAGE_SIZE}",
        percent_encode(&query)
    )
}

/// The first page of `login`'s public activity list, newest first.
pub(super) fn events_url(base: &str, login: &str) -> String {
    format!("{base}/users/{login}/events/public?per_page={PAGE_SIZE}")
}

/// One item, as the lists cursor names it: its repository's `owner/name`, in lower case since
/// GitHub names a repository the same in any case, and its number.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    repository: String,
    number: u64,
}

impl Key {
    fn new(repository: &str, number: u64) -> Self {
        Self {
            repository: repository.to_ascii_lowercase(),
            number,
        }
    }
}

/// Why the cursor keeps an item.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Watch {
    /// Search found it and a run read it. It is kept so a run whose search names it again in
    /// the overlap reads only what changed since, and only while that overlap can name it.
    Seen,
    /// A run found it and did not finish it: the next run reads it, whatever the lists say.
    Pending,
    /// The activity list named it, or a run could not read it: each run reads it until then.
    Until(DateTime<Utc>),
}

/// What the cursor keeps of one item: the time the item is stored through, and why it is kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Entry {
    stored: DateTime<Utc>,
    watch: Watch,
}

impl Entry {
    fn keep(self) -> Option<DateTime<Utc>> {
        match self.watch {
            Watch::Until(keep) => Some(keep),
            Watch::Seen | Watch::Pending => None,
        }
    }

    /// Whether a run whose window ends at `end` still keeps the entry when it cannot read its
    /// item: a watch lasts until its time, and an unfinished item until [`KEEP`] after the time
    /// it is stored through, so a repository that never answers keeps neither for good.
    fn live(self, end: DateTime<Utc>) -> bool {
        match self.watch {
            Watch::Seen => true,
            Watch::Pending => self.stored + KEEP >= end,
            Watch::Until(keep) => keep >= end,
        }
    }

    /// One entry for an item two names of its repository stood for.
    fn merge(self, other: Self) -> Self {
        let watch = match (self.watch, other.watch) {
            (Watch::Until(one), Watch::Until(two)) => Watch::Until(one.max(two)),
            (Watch::Until(keep), _) | (_, Watch::Until(keep)) => Watch::Until(keep),
            (Watch::Pending, _) | (_, Watch::Pending) => Watch::Pending,
            (Watch::Seen, Watch::Seen) => Watch::Seen,
        };
        Self {
            stored: self.stored.min(other.stored),
            watch,
        }
    }
}

/// The cursor of the lists stream: the time through which both lists are read, and the items
/// a later run must know of. Written
/// `items=[held~<began>,]<owner>/<repo>#<n>~<stored>[~<until>|~pending],…@<mark>`, with nothing
/// between `=` and `@` when it keeps no item and no hold. `held~<began>` is the window end of the
/// run that began holding the mark for a repository GitHub gave no answer on ([`MAX_HOLD`]). Each entry holds the time its item is stored through, and
/// whether it is watched until a time or waits to be finished; an entry with neither is one
/// search found and a run read. The time after `@` is where the cursor says the stream is read
/// through ([`crate::source::cursor_time`]), and no other cursor of this source starts `items=`,
/// so each older cursor reads as before. A bare time is a first run's start, as a rewind of a
/// stream with no cursor gives it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Cursor {
    mark: DateTime<Utc>,
    entries: BTreeMap<Key, Entry>,
    held: Option<DateTime<Utc>>,
}

impl Cursor {
    /// Reads `text`, or `None` when it is not a lists cursor.
    pub(super) fn parse(text: &str) -> Option<Result<Self>> {
        let TokenCursor::Token {
            token,
            stored_through,
        } = TokenCursor::parse(text)
        else {
            return None;
        };
        let listed = token.strip_prefix(ITEMS)?;
        Some(
            Self::read(listed, stored_through)
                .with_context(|| format!("parsing source cursor {text}")),
        )
    }

    fn read(listed: &str, mark: Option<DateTime<Utc>>) -> Result<Self> {
        let mark = mark.context("it names no time it is read through")?;
        let mut entries = BTreeMap::new();
        let mut held = None;
        for part in listed.split(',').filter(|part| !part.is_empty()) {
            if let Some(began) = part.strip_prefix(HELD) {
                held = Some(parse_time(began)?);
                continue;
            }
            let (key, entry) = read_entry(part).with_context(|| format!("entry {part}"))?;
            entries.insert(key, entry);
        }
        Ok(Self {
            mark,
            entries,
            held,
        })
    }

    /// The cursor a rewind to `from` hands the stream: it searches from `from`, and reads each
    /// item it keeps from `from` at the latest, so a watched item stays watched.
    pub(super) fn rewound(mut self, from: DateTime<Utc>) -> Self {
        self.mark = from;
        self.held = None;
        for entry in self.entries.values_mut() {
            entry.stored = entry.stored.min(from);
        }
        self
    }

    /// The cursor without the items `named` names, by repository (`owner/name`) and number.
    pub(super) fn without(mut self, named: impl Fn(&str, u64) -> bool) -> Self {
        self.entries
            .retain(|key, _| !named(&key.repository, key.number));
        self
    }
}

/// Reads one entry, `<owner>/<repo>#<n>~<stored>[~<until>|~pending]`.
fn read_entry(part: &str) -> Result<(Key, Entry)> {
    let mut fields = part.split('~');
    let item = fields.next().unwrap_or_default();
    let (repository, number) = item
        .rsplit_once('#')
        .context("it names no item as <owner>/<repo>#<number>")?;
    Named::parse(repository)?;
    let number = number
        .parse()
        .with_context(|| format!("{number} is not an item number"))?;
    let stored = parse_time(fields.next().context("it names no time")?)?;
    let watch = match fields.next() {
        None => Watch::Seen,
        Some("pending") => Watch::Pending,
        Some(until) => Watch::Until(parse_time(until)?),
    };
    if fields.next().is_some() {
        bail!("it has more fields than an entry has");
    }
    Ok((Key::new(repository, number), Entry { stored, watch }))
}

fn parse_time(text: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(text)
        .with_context(|| format!("{text} is not a time"))?
        .with_timezone(&Utc))
}

impl fmt::Display for Cursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let held = self.held.map(|began| format!("{HELD}{}", rfc3339(began)));
        let entries: Vec<String> = held
            .into_iter()
            .chain(self.entries.iter().map(|(key, entry)| {
                let watch = match entry.watch {
                    Watch::Seen => String::new(),
                    Watch::Pending => "~pending".to_owned(),
                    Watch::Until(until) => format!("~{}", rfc3339(until)),
                };
                format!(
                    "{}#{}~{}{watch}",
                    key.repository,
                    key.number,
                    rfc3339(entry.stored)
                )
            }))
            .collect();
        formatter.write_str(&token_cursor(
            &format!("{ITEMS}{}", entries.join(",")),
            self.mark,
        ))
    }
}

/// The repositories another reader of the run reads, or the deployment excludes, by name and by
/// id: the reader leaves their items alone.
#[derive(Default)]
pub(super) struct Taken {
    names: BTreeSet<String>,
    ids: BTreeSet<u64>,
}

impl Taken {
    /// Notes `repository`, `owner/name` in any case.
    pub(super) fn name(&mut self, repository: &str) {
        self.names.insert(repository.to_ascii_lowercase());
    }

    /// Notes the repository GitHub knows by `id`.
    pub(super) fn id(&mut self, id: u64) {
        self.ids.insert(id);
    }
}

/// What a run asks for: the person's items, as the key and the run's listings bound them.
pub(super) struct Ask<'a> {
    pub(super) request: &'a FetchRequest,
    pub(super) settings: &'a Settings,
    pub(super) login: &'a str,
    pub(super) taken: &'a Taken,
    pub(super) patterns: &'a Patterns,
    /// The installation whose token reads them, the first configured one, as GitHub lets any
    /// token read public data.
    pub(super) installation: u64,
}

impl Ask<'_> {
    /// Whether the run leaves the items of `repository`, `owner/name`, alone by its name:
    /// another reader reads it, the deployment's patterns name each of its pointers, or the key
    /// leaves its owner out.
    fn leaves(&self, repository: &str) -> bool {
        let owner = repository
            .split_once('/')
            .map_or(repository, |(owner, _)| owner);
        self.taken.names.contains(&repository.to_ascii_lowercase())
            || self
                .settings
                .exclude_owners
                .iter()
                .any(|left| left.eq_ignore_ascii_case(owner))
            || self.patterns.exclude_whole(repository)
    }
}

/// What a run found to read, before its hello: the streams it plans, and what it sent.
pub(super) struct Plan {
    stream: String,
    installation: u64,
    /// The requests finding the items sent.
    counts: RestCounts,
    found: Result<Found>,
}

impl Plan {
    /// The streams the run writes: the lists stream, and the stream of each repository whose
    /// items it reads.
    pub(super) fn streams(&self) -> Vec<String> {
        let mut streams = vec![self.stream.clone()];
        if let Ok(found) = &self.found {
            streams.extend(found.repos.iter().map(|read| stream_id(&read.repo)));
        }
        streams
    }
}

/// The items one run reads, by repository, and what it knows of the lists.
struct Found {
    end: DateTime<Utc>,
    /// The mark the run was given, or where a first run starts.
    mark: DateTime<Utc>,
    /// How far both searches read: the window end, or where a search stopped.
    coverage: DateTime<Utc>,
    /// Why the mark stays where it was: the activity list stopped, or an item a list named, with
    /// no entry in the cursor, waits on a repository a limit kept the run from reading, so the
    /// next run must see the same range again.
    hold: Option<&'static str>,
    /// Whether such an item waits on a repository GitHub gave no answer on, which holds the mark
    /// for at most [`MAX_HOLD`] of runs.
    waiting: bool,
    /// The window end of the run that began that hold, as the cursor keeps it.
    held: Option<DateTime<Utc>>,
    /// Why a search stopped short.
    stop: Option<&'static str>,
    repos: Vec<Repository>,
    /// The entries of the cursor no item of this run stands for, kept as they are.
    carried: BTreeMap<Key, Entry>,
    warnings: Vec<Warning>,
    /// What finding the items left of the key's request limit.
    left: u32,
}

/// A public repository no other reader reads, as GitHub names it now, and its items to read.
struct Repository {
    repo: Repo,
    items: Vec<Candidate>,
}

/// One item to read.
struct Candidate {
    number: u64,
    /// The time from which its comments are read: where it is stored through, or where this
    /// run's lists begin for an item new to the cursor.
    since: DateTime<Utc>,
    /// The item as search answered it, which saves reading it.
    item: Option<Value>,
    /// The person's newest action on it the activity list names.
    acted: Option<DateTime<Utc>>,
    entry: Option<Entry>,
}

/// What the lists and the cursor say of one item, before its repository is read.
#[derive(Default)]
struct Sighting {
    item: Option<Value>,
    acted: Option<DateTime<Utc>>,
    entry: Option<Entry>,
}

impl Sighting {
    fn merge(&mut self, other: Self) {
        if self.item.is_none() {
            self.item = other.item;
        }
        self.acted = self.acted.max(other.acted);
        self.entry = match (self.entry, other.entry) {
            (Some(one), Some(two)) => Some(one.merge(two)),
            (one, two) => one.or(two),
        };
    }

    /// The time its item is read from: where it is stored through, else where this run's lists
    /// begin (`from`). An action of the person's that the activity list still names is no
    /// earlier start: the item was read past it, and the list names it for hours after.
    fn since(&self, from: DateTime<Utc>) -> DateTime<Utc> {
        self.entry.map_or(from, |entry| entry.stored)
    }

    /// The requests reading its item takes when one page of each listing holds what it reads:
    /// its own read and three listings, as a pull request takes, when search did not give it;
    /// else one listing for an issue and three for a pull request. A run reads what more it
    /// takes, or the next run does.
    fn cost(&self) -> u32 {
        match &self.item {
            None => 4,
            Some(item) if item.get("pull_request").is_some() => 3,
            Some(_) => 1,
        }
    }

    /// The item to read, from [`Sighting::since`].
    fn candidate(self, number: u64, from: DateTime<Utc>) -> Candidate {
        let since = self.since(from);
        Candidate {
            number,
            since,
            item: self.item,
            acted: self.acted,
            entry: self.entry,
        }
    }
}

/// What the lists and the cursor name in one repository, as they name it.
struct Group {
    spelled: String,
    ids: BTreeSet<u64>,
    items: BTreeMap<u64, Sighting>,
}

/// Finds the person's items: searches both kinds, reads the activity list, and reads each
/// repository they name that no other reader reads, before the run's hello. Its requests count
/// against the key's request limit, not the run's budget. A failure ends only the lists stream.
pub(super) fn discover<C: GithubApi + ?Sized>(
    ask: &Ask<'_>,
    api: &C,
    governor: &mut Governor,
) -> Plan {
    let mut reader =
        Reader::for_discovery(api, ask.installation, governor, ask.settings.request_budget);
    let found = find(ask, &mut reader);
    Plan {
        stream: stream(ask.login),
        installation: ask.installation,
        counts: reader.rest_counts,
        found,
    }
}

/// The cursor the run was given, and whether the run is a first one, which starts at the
/// stream's bare time or the backfill's start.
fn given(request: &FetchRequest, stream: &str) -> Result<(Cursor, bool)> {
    let text = request.cursors.get(stream).map(String::as_str);
    if let Some(read) = text.and_then(Cursor::parse) {
        return Ok((read?, false));
    }
    let start = window_start(text, request.window_end, request.backfill_hours)?;
    Ok((
        Cursor {
            mark: start,
            entries: BTreeMap::new(),
            held: None,
        },
        true,
    ))
}

/// Finds what a run reads: the times it reads from, both searches, the activity list, and the
/// repositories they name.
fn find<C: GithubApi + ?Sized>(ask: &Ask<'_>, reader: &mut Reader<'_, C>) -> Result<Found> {
    let request = ask.request;
    let end = request.window_end;
    let (cursor, first) = given(request, &stream(ask.login))?;
    // Both lists are read back from the last run's mark as far as GitHub may show a change late.
    let from = if first {
        cursor.mark
    } else {
        cursor.mark - LOOK_BACK
    }
    .min(end);
    let mut warnings = Vec::new();
    let searched = search(reader, ask, from, end)?;
    if searched.stop == Some(SEARCH_INCOMPLETE) {
        warnings.push(Warning::new(format!(
            "GitHub's issue search answered the person's items incompletely; the next fetch searches again from {}",
            rfc3339(searched.coverage)
        )));
    }
    let acted = activity(reader, ask.login, from)?;
    warnings.extend(acted.gap);
    let sightings = Sightings::gather(ask, searched.items, acted.items, cursor.entries);
    let acceptance = accept(ask, reader, sightings, (from, end));
    if acceptance.unanswered {
        warnings.push(Warning::new(
            "GitHub gave no answer on a repository the person's items are in; the next fetch asks again",
        ));
    }
    let repos = acceptance
        .accepted
        .into_values()
        .map(|(repo, items)| Repository {
            repo,
            items: items
                .into_iter()
                .map(|(number, sighting)| sighting.candidate(number, from))
                .collect(),
        })
        .filter(|read| !read.items.is_empty())
        .collect();
    Ok(Found {
        end,
        mark: cursor.mark,
        coverage: searched.coverage,
        hold: acted.stop.or(acceptance.limited),
        waiting: acceptance.waiting,
        held: cursor.held,
        stop: searched.stop,
        repos,
        carried: acceptance.carried,
        warnings,
        left: reader.repository_budget().unwrap_or(0),
    })
}

/// What the lists and the cursor name, by repository as they name it, before any repository is
/// read; and the cursor's entries no list names and no run must read again.
#[derive(Default)]
struct Sightings {
    named: BTreeMap<String, Group>,
    carried: BTreeMap<Key, Entry>,
}

impl Sightings {
    fn group(&mut self, repository: &str) -> &mut Group {
        self.named
            .entry(repository.to_ascii_lowercase())
            .or_insert_with(|| Group {
                spelled: repository.to_owned(),
                ids: BTreeSet::new(),
                items: BTreeMap::new(),
            })
    }

    /// Gathers each item search answered (`searched`), each the activity list named (`acted`)
    /// and each the cursor keeps (`entries`). An entry of a repository the run now leaves alone,
    /// or of an item a pattern names, is dropped.
    fn gather(
        ask: &Ask<'_>,
        searched: BTreeMap<u64, Value>,
        acted: BTreeMap<(String, u64), (u64, DateTime<Utc>)>,
        entries: BTreeMap<Key, Entry>,
    ) -> Self {
        let mut sightings = Self::default();
        for item in searched.into_values() {
            if let Some((repository, number)) = searched_item(&item) {
                sightings
                    .group(&repository)
                    .items
                    .entry(number)
                    .or_default()
                    .item = Some(item);
            }
        }
        for ((repository, number), (id, time)) in acted {
            let group = sightings.group(&repository);
            group.ids.insert(id);
            let sighting = group.items.entry(number).or_default();
            sighting.acted = sighting.acted.max(Some(time));
        }
        for (key, entry) in entries {
            if ask.leaves(&key.repository)
                || ask.patterns.excludes_item(&key.repository, key.number)
            {
                continue;
            }
            let listed = sightings
                .named
                .get_mut(&key.repository)
                .and_then(|group| group.items.get_mut(&key.number));
            if let Some(sighting) = listed {
                sighting.entry = Some(entry);
            } else if entry.watch == Watch::Seen {
                sightings.carried.insert(key, entry);
            } else {
                sightings
                    .group(&key.repository)
                    .items
                    .entry(key.number)
                    .or_default()
                    .entry = Some(entry);
            }
        }
        sightings
    }
}

/// The repositories whose items a run reads, by GitHub's id, as GitHub names them now.
type Accepted = BTreeMap<u64, (Repo, BTreeMap<u64, Sighting>)>;

/// What reading the repositories the lists and the cursor name came to.
struct Acceptance {
    accepted: Accepted,
    /// The cursor's entries no item of this run's reads stands for, kept for a later run.
    carried: BTreeMap<Key, Entry>,
    /// Whether GitHub gave no answer on a repository.
    unanswered: bool,
    /// Why the mark must stay: an item a list named, with no entry in the cursor, waits on a
    /// repository a limit kept the run from reading.
    limited: Option<&'static str>,
    /// Whether such an item waits on a repository GitHub gave no answer on.
    waiting: bool,
}

/// Reads the repositories `sightings` names that no other reader reads by its name or id, the
/// one whose items were read longest ago first, and keeps the items of each GitHub answers is
/// public and no other reader reads by its current name or id. Each read is paid from the key's
/// request limit, and sent only while the limit left after it covers one request more than the
/// items of the repositories already kept take ([`Sighting::cost`]): every run reads items, and
/// the repositories past the limit take turns. The items of a repository the run did not read,
/// as GitHub gave no answer or the limit did not cover it, are kept as [`keep_unread`] says.
fn accept<C: GithubApi + ?Sized>(
    ask: &Ask<'_>,
    reader: &mut Reader<'_, C>,
    sightings: Sightings,
    (from, end): (DateTime<Utc>, DateTime<Utc>),
) -> Acceptance {
    let Sightings { named, carried } = sightings;
    let mut acceptance = Acceptance {
        accepted: Accepted::new(),
        carried,
        unanswered: false,
        limited: None,
        waiting: false,
    };
    let mut groups: Vec<_> = named
        .into_iter()
        .filter(|(repository, group)| {
            !ask.leaves(repository) && !group.ids.iter().any(|id| ask.taken.ids.contains(id))
        })
        .filter_map(|(repository, group)| {
            let items: BTreeMap<u64, Sighting> = group
                .items
                .into_iter()
                .filter(|(number, _)| !ask.patterns.excludes_item(&repository, *number))
                .collect();
            let oldest = items.values().map(|sighting| sighting.since(from)).min()?;
            Some((oldest, repository, group.spelled, items))
        })
        .collect();
    groups.sort_by(|one, two| (one.0, &one.1).cmp(&(two.0, &two.1)));
    let mut reserved = 0_u32;
    for (_, repository, spelled, items) in groups {
        let Some((owner, name)) = spelled.split_once('/') else {
            continue;
        };
        let covered = reader
            .repository_budget()
            .is_none_or(|left| left > reserved.saturating_add(1));
        let read = if covered {
            reader
                .paid_repository(owner, name)
                .unwrap_or_else(|error| Ok(RepositoryRead::Unanswered(format!("{error:#}"))))
        } else {
            Err(Stop::RepositoryBudget)
        };
        // The job log alone names a repository the run did not read: it may be a private one.
        let unread = match read {
            Ok(RepositoryRead::Found {
                repo,
                private: false,
            }) => {
                let current = format!("{}/{}", repo.owner, repo.name);
                if ask.leaves(&current) || ask.taken.ids.contains(&repo.id) {
                    continue;
                }
                reserved = reserved.saturating_add(items.values().map(Sighting::cost).sum());
                let (_, kept) = acceptance
                    .accepted
                    .entry(repo.id)
                    .or_insert_with(|| (repo.clone(), BTreeMap::new()));
                for (number, sighting) in items {
                    if !ask.patterns.excludes_item(&current, number) {
                        kept.entry(number).or_default().merge(sighting);
                    }
                }
                continue;
            }
            // Private, refused or gone: nothing of it is kept, and nothing names it.
            Ok(RepositoryRead::Found { .. } | RepositoryRead::Refused(_)) => continue,
            Ok(RepositoryRead::Unanswered(reason)) => {
                acceptance.unanswered = true;
                eprintln!(
                    "ctx fetch: source github: GitHub gave no answer on {spelled}, which the person's items are in: {reason}"
                );
                None
            }
            Err(stop) => {
                eprintln!(
                    "ctx fetch: source github: {spelled} is not read, which the person's items are in: the run stopped first ({})",
                    label(stop)
                );
                Some(label(stop))
            }
        };
        let expires = unread.is_none();
        if keep_unread(
            (&repository, &spelled),
            items,
            (end, expires),
            &mut acceptance.carried,
        ) {
            match unread {
                None => acceptance.waiting = true,
                Some(why) => acceptance.limited = acceptance.limited.or(Some(why)),
            }
        }
    }
    acceptance
}

/// Keeps what the cursor knows of the `items` of a repository the run did not read
/// (`repository`, spelled as the lists spell it), in `carried`. When a limit kept the run from
/// reading it, each entry is kept as it is, since its place must not be lost. When GitHub gave no
/// answer on it (`expires`), each is kept until its watch ends before the window end `end`, as any
/// other, so a repository that never answers ends the watches on its items. Returns whether a list named an item the cursor has no entry for: the
/// repository may be a private one, so the cursor must not name the item, and the mark stays
/// where the next run's lists name it again.
fn keep_unread(
    (repository, spelled): (&str, &str),
    items: BTreeMap<u64, Sighting>,
    (end, expires): (DateTime<Utc>, bool),
    carried: &mut BTreeMap<Key, Entry>,
) -> bool {
    let mut waits = false;
    for (number, sighting) in items {
        match sighting.entry {
            None => waits = true,
            Some(entry) if !expires || entry.live(end) => {
                carried.insert(Key::new(repository, number), entry);
            }
            Some(_) => eprintln!(
                "ctx fetch: source github: {spelled}#{number} is no longer read: its watch ended while its repository went unread"
            ),
        }
    }
    waits
}

/// What both searches answered: each item by its id, how far they read, and why one stopped.
struct Searched {
    items: BTreeMap<u64, Value>,
    coverage: DateTime<Utc>,
    stop: Option<&'static str>,
}

impl Searched {
    /// A search stopped at `start`: the run is read through no later than that.
    fn stopped(&mut self, start: DateTime<Utc>, why: &'static str) {
        self.coverage = self.coverage.min(start);
        self.stop = self.stop.or(Some(why));
    }
}

/// Searches the person's issues, then pull requests, changed since `from`, with no upper bound:
/// an item that changed again after the window end (`end`) is in no search that ends there, and
/// the next run's starts after what it holds within the window. The record builders hold back
/// what it holds after `end`, which a later run reads.
///
/// A full page splits its time range in two halves, the lower asked first, as GitHub answers at
/// most 1,000 results a query; a range never starts at a time GitHub returned, which is the time
/// of an item's latest change, and can be later than the change that placed the item in the
/// page. A range shorter than two seconds whose page is still full is no full answer.
fn search<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    ask: &Ask<'_>,
    from: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Searched> {
    let base = api_base();
    let mut searched = Searched {
        items: BTreeMap::new(),
        coverage: end,
        stop: None,
    };
    for pulls in [false, true] {
        // The ranges left to ask, each from its start to its end or open, the lowest last, so
        // everything before the range asked is read.
        let mut ranges = vec![(from, None)];
        while let Some((start, to)) = ranges.pop() {
            let url = search_url(
                &base,
                ask.login,
                pulls,
                start,
                to,
                &ask.settings.exclude_owners,
            );
            let page = match reader.page(&url, 0, false)? {
                Ok(page) => page,
                Err(stop) => {
                    searched.stopped(start, label(stop));
                    break;
                }
            };
            // A full page that holds every item GitHub says match is the whole answer.
            let full = u64::try_from(page.items.len()).is_ok_and(|count| {
                count >= PAGE_SIZE && page.total.is_none_or(|total| total > count)
            });
            for item in page.items {
                if let Some(id) = item.get("id").and_then(Value::as_u64) {
                    searched.items.insert(id, item);
                }
            }
            if page.incomplete_listing {
                searched.stopped(start, SEARCH_INCOMPLETE);
                break;
            }
            if !full {
                continue;
            }
            // Both halves list an item of the middle second, which is read once.
            let half = (to.unwrap_or(end) - start).num_seconds() / 2;
            if half < 1 {
                searched.stopped(start, SEARCH_INCOMPLETE);
                break;
            }
            let middle = start + Duration::seconds(half);
            ranges.push((middle, to));
            ranges.push((start, Some(middle)));
        }
    }
    Ok(searched)
}

/// The repository (`owner/name`) and number of an item search answered.
fn searched_item(item: &Value) -> Option<(String, u64)> {
    let number = item.get("number").and_then(Value::as_u64)?;
    let url = item.get("repository_url").and_then(Value::as_str)?;
    let mut parts = url.rsplit('/');
    let (name, owner) = (parts.next()?, parts.next()?);
    if parts.next() != Some("repos") {
        return None;
    }
    let named = Named::parse(&format!("{owner}/{name}")).ok()?;
    Some((named.to_string(), number))
}

/// What the activity list named: each item by its repository as it names it and its number,
/// with the repository's id and the person's newest action on it; why the list stopped, and
/// the warning when it ends after the time the run reads it from.
#[derive(Default)]
struct Acted {
    items: BTreeMap<(String, u64), (u64, DateTime<Utc>)>,
    stop: Option<&'static str>,
    gap: Option<Warning>,
}

/// Reads the person's public activity list back to `floor`, at most its 300 events.
fn activity<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    login: &str,
    floor: DateTime<Utc>,
) -> Result<Acted> {
    let mut acted = Acted::default();
    let mut url = Some(events_url(&api_base(), login));
    let mut pages = 0;
    let mut events = 0;
    let mut oldest: Option<DateTime<Utc>> = None;
    let mut reached = false;
    while let Some(current) = url.take() {
        if pages == EVENT_PAGES {
            break;
        }
        let page = match reader.page(&current, 0, false)? {
            Ok(page) => page,
            Err(stop) => {
                acted.stop = Some(label(stop));
                break;
            }
        };
        pages += 1;
        events += page.items.len();
        for event in &page.items {
            let Some(created) = item_time(event, "created_at") else {
                continue;
            };
            oldest = Some(oldest.map_or(created, |old| old.min(created)));
            if created < floor {
                reached = true;
                continue;
            }
            if let Some((repository, id, number)) = acted_on(event) {
                let slot = acted
                    .items
                    .entry((repository, number))
                    .or_insert((id, created));
                slot.1 = slot.1.max(created);
            }
        }
        if reached {
            break;
        }
        url = page.next;
    }
    if let Some(oldest) = oldest.filter(|_| acted.stop.is_none() && !reached && events >= EVENT_CAP)
    {
        acted.gap = Some(Warning::new(format!(
            "the person's public activity list ends at its {} events, at {}, after {}, where this fetch needed it to begin; an item that only an earlier action names, and no search, is not found",
            events,
            rfc3339(oldest),
            rfc3339(floor)
        )));
    }
    Ok(acted)
}

/// The repository (`owner/name`), its id and the item number an event of the activity list
/// names, when it is an action on an issue or a pull request. GitHub trims the payload of the
/// pull request events to the number, which it keeps under `pull_request`.
fn acted_on(event: &Value) -> Option<(String, u64, u64)> {
    let kind = event.get("type").and_then(Value::as_str)?;
    if !ITEM_EVENTS.contains(&kind) {
        return None;
    }
    let repository = event.pointer("/repo/name").and_then(Value::as_str)?;
    let named = Named::parse(repository).ok()?;
    let id = event.pointer("/repo/id").and_then(Value::as_u64)?;
    let payload = event.get("payload")?;
    let number = ["/issue/number", "/pull_request/number", "/number"]
        .iter()
        .find_map(|path| payload.pointer(path).and_then(Value::as_u64))?;
    Some((named.to_string(), id, number))
}

/// The `request-counts` label of a stop: a reader whose own budget ran out spent the key's
/// request limit.
fn label(stop: Stop) -> &'static str {
    match stop {
        Stop::RepositoryBudget | Stop::Truncated { repository: true } => OUTSIDE_BUDGET,
        other => other.count_reason(),
    }
}

/// What reading one item came to.
enum Read {
    /// Every listing it needed was read.
    Done {
        records: Vec<Record>,
        /// Whether something of it changed after the window end, which a later run reads.
        held: bool,
        updated: Option<DateTime<Utc>>,
        /// The pointers of its records written before the time it is read from.
        history: BTreeSet<String>,
    },
    /// GitHub no longer shows it here, for the reason given: it was deleted, moved to another
    /// repository, or moved where the token cannot see it.
    Gone(&'static str),
    /// A limit stopped it.
    Stopped(Stop),
    Failed(anyhow::Error),
}

/// What one repository's reads came to.
#[derive(Default)]
struct Outcome {
    records: Vec<Record>,
    /// The pointers of its records written before the time their item is read from.
    history: BTreeSet<String>,
    warnings: Vec<Warning>,
    counts: RestCounts,
    stop: Option<&'static str>,
    unread: usize,
}

impl Outcome {
    /// Notes what reading `candidate`, item `key` of `stream` at `pointer`, came to (`read`),
    /// in this outcome and in the cursor's `entries`. A warning about the item names its
    /// pointer, so a pattern that names the item keeps it from the window, and GitHub's answer
    /// reaches only the job log.
    fn note(
        &mut self,
        (stream, pointer, key, candidate): (&str, String, Key, &Candidate),
        read: Read,
        end: DateTime<Utc>,
        entries: &mut BTreeMap<Key, Entry>,
    ) {
        let number = candidate.number;
        match read {
            Read::Done {
                records,
                held,
                updated,
                history,
            } => {
                self.records.extend(records);
                self.history.extend(history);
                match finished(candidate, held, updated, end) {
                    Some(entry) => entries.insert(key, entry),
                    None => entries.remove(&key),
                };
            }
            Read::Gone(why) => {
                self.warnings.push(Warning::about(
                    pointer,
                    format!("{stream}: #{number} is no longer read: {why}"),
                ));
                entries.remove(&key);
            }
            Read::Stopped(halt) => {
                self.stop = self.stop.or(Some(label(halt)));
                self.unread += 1;
                entries.insert(key, unfinished(candidate));
            }
            Read::Failed(error) => {
                self.stop = self.stop.or(Some(ITEM_ERROR));
                let entry = failed(candidate, end);
                let until = entry.keep().unwrap_or(end);
                let next = if until < end {
                    entries.remove(&key);
                    format!(
                        "it is no longer read, as its reads failed through {}",
                        rfc3339(until)
                    )
                } else {
                    entries.insert(key, entry);
                    format!("each fetch reads it again until {}", rfc3339(until))
                };
                self.warnings.push(
                    Warning::about(
                        pointer,
                        format!("{stream}: reading #{number} failed; {next}"),
                    )
                    .with_detail(format!(
                        "{stream}: reading #{number} failed: {error:#}; {next}"
                    )),
                );
            }
        }
    }
}

/// Reads the items `plan` found, oldest first, after every listed repository, with what the
/// key's request limit and the run's budget leave; then ends each repository's stream and the
/// lists stream. An item a limit stops is kept for the next run, and its records of this run are
/// dropped, so the next run reads them again from the same time.
pub(super) fn read<C: GithubApi + ?Sized>(
    plan: Plan,
    request: &FetchRequest,
    api: &C,
    governor: &mut Governor,
    out: &mut Out<'_>,
) -> Result<()> {
    let Plan {
        stream,
        installation,
        counts,
        found,
    } = plan;
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            log_request_counts(out, &stream, (counts, 0), Some("repository-error"));
            return emit_stream_with_stop::<Warning>(
                &stream,
                Err(error.context("finding the person's items outside the listed repositories")),
                false,
                out.sink,
            );
        }
    };
    let mut entries = found.carried;
    let outcomes = read_items(
        &found.repos,
        (request, installation, found.left),
        api,
        governor,
        &mut entries,
    );
    let unfinished = end_repositories(&found.repos, outcomes, request, out)?;
    // A search that stopped holds the mark where it started. A stop of the activity list, or a
    // new item of a repository a limit kept the run from reading, holds it where it was, so the
    // next run sees again what this one could not use. A new item of a repository GitHub gave no
    // answer on holds it too, until that hold has lasted MAX_HOLD of runs, counted from the window
    // end of the run that began it: then the mark moves on to where both searches read, as if
    // nothing held it. That loses nothing of a repository that answered, as each of its items was
    // read or keeps its entry; only the new items of the one that did not, which the cursor may
    // not name, are not read unless a list names them again.
    let began = found.waiting.then(|| found.held.unwrap_or(found.end));
    let lasted = began.is_some_and(|began| found.end - began >= MAX_HOLD);
    if lasted {
        eprintln!(
            "ctx fetch: source github: {stream}: GitHub has given no answer for {} hours of runs on a repository the person's new items are in; the mark moves on, and those items are not read unless a list names them again",
            MAX_HOLD.num_hours()
        );
    }
    let hold = found
        .hold
        .or_else(|| (found.waiting && !lasted).then_some(REPOSITORY_UNANSWERED));
    let mark = if hold.is_some() {
        found.mark
    } else {
        found.coverage.max(found.mark)
    }
    .min(found.end);
    // The hold's start stays while an item still waits on a repository that does not answer and
    // the mark stays; it goes as soon as either ends.
    let still = began.filter(|_| hold.is_some());
    // An item read within the look-back stays, so a list that shows it again unchanged costs
    // no request.
    entries.retain(|_, entry| entry.watch != Watch::Seen || entry.stored >= mark - LOOK_BACK);
    let stopped = found.stop.or(hold).or(unfinished);
    log_request_counts(out, &stream, (counts, 0), stopped);
    emit_stream_with_stop(
        &stream,
        Ok((
            found.warnings,
            Vec::new(),
            Cursor {
                mark,
                entries,
                held: still,
            }
            .to_string(),
        )),
        stopped.is_some(),
        out.sink,
    )
}

/// Reads each item of `repos` in the order of the time it is read from, each with a reader of
/// its own whose budget is what is left of the key's request limit (`left`), and notes in
/// `entries` what became of it. Returns each repository's outcome, by its stream.
fn read_items<C: GithubApi + ?Sized>(
    repos: &[Repository],
    (request, installation, mut left): (&FetchRequest, u64, u32),
    api: &C,
    governor: &mut Governor,
    entries: &mut BTreeMap<Key, Entry>,
) -> BTreeMap<String, Outcome> {
    let mut outcomes = BTreeMap::new();
    let mut order: Vec<(DateTime<Utc>, String, &Repo, &Candidate)> = repos
        .iter()
        .flat_map(|read| {
            read.items
                .iter()
                .map(|item| (item.since, stream_id(&read.repo), &read.repo, item))
        })
        .collect();
    order.sort_by(|one, two| (one.0, &one.1, one.3.number).cmp(&(two.0, &two.1, two.3.number)));
    for (_, stream, repo, candidate) in order {
        let mut reader = Reader::for_repository(api, installation, governor, left);
        let read = read_item(repo, candidate, request, &mut reader);
        left = reader.repository_budget().unwrap_or(0);
        let key = Key::new(&format!("{}/{}", repo.owner, repo.name), candidate.number);
        let pointer = format!(
            "{}:{}/{}#{}",
            request.source.scheme, repo.owner, repo.name, candidate.number
        );
        let outcome: &mut Outcome = outcomes.entry(stream.clone()).or_default();
        outcome.counts += reader.rest_counts;
        outcome.note(
            (&stream, pointer, key, candidate),
            read,
            request.window_end,
            entries,
        );
    }
    outcomes
}

/// Ends the stream of each repository of `repos` with its records and its request counts, and
/// returns why the first that stopped short did.
fn end_repositories(
    repos: &[Repository],
    mut outcomes: BTreeMap<String, Outcome>,
    request: &FetchRequest,
    out: &mut Out<'_>,
) -> Result<Option<&'static str>> {
    let mut unfinished = None;
    for read in repos {
        let stream = stream_id(&read.repo);
        let mut outcome = outcomes.remove(&stream).unwrap_or_default();
        if outcome.unread > 0 {
            outcome.warnings.push(Warning::new(format!(
                "{stream}: {} of the person's items were not read: {}; the next fetch reads them",
                outcome.unread,
                outcome.stop.unwrap_or(OUTSIDE_BUDGET)
            )));
        }
        unfinished = unfinished.or(outcome.stop);
        log_request_counts(out, &stream, (outcome.counts, 0), outcome.stop);
        // The stream's cursor is the one it was given, or where a stream with none starts: the
        // reads of these items claim nothing of the rest of the repository, which a reader that
        // lists it later must read.
        let cursor = match request.cursors.get(&stream) {
            Some(cursor) => cursor.clone(),
            None => rfc3339(window_start(
                None,
                request.window_end,
                request.backfill_hours,
            )?),
        };
        emit_stream_with_history(
            &stream,
            Ok((outcome.warnings, outcome.records, cursor)),
            outcome.stop.is_some(),
            outcome.history,
            out.sink,
        )?;
    }
    Ok(unfinished)
}

/// Reads one item: its own text unless search gave it, then, when it changed since the time it
/// is read from, its comments and review comments changed since then and its reviews. Its text,
/// when it was opened before that time, and each review submitted before then were written
/// before that time: the read names them as history, which the fetch keeps only where a window
/// delivered their message before, or as context beside a new message of the item.
fn read_item<C: GithubApi + ?Sized>(
    repo: &Repo,
    candidate: &Candidate,
    request: &FetchRequest,
    reader: &mut Reader<'_, C>,
) -> Read {
    let item = if let Some(item) = &candidate.item {
        item.clone()
    } else {
        let url = format!(
            "{}/repos/{}/{}/issues/{}",
            api_base(),
            repo.owner,
            repo.name,
            candidate.number
        );
        match reader.page(&url, 0, true) {
            Ok(Ok(page)) if page.kind == PageKind::Missing => {
                return Read::Gone("GitHub answers 404 Not Found to it");
            }
            Ok(Ok(page)) => match page.items.into_iter().next() {
                // GitHub answers a read of an item moved to another repository, which can be a
                // private one, with the item it became there.
                Some(item)
                    if belongs(&item, repo)
                        && item.get("number").and_then(Value::as_u64) == Some(candidate.number) =>
                {
                    item
                }
                Some(_) => return Read::Gone(MOVED),
                None => return Read::Failed(anyhow!("GitHub answered no item, to GET {url}")),
            },
            Ok(Err(stop)) => return Read::Stopped(stop),
            Err(error) if is_gone(&error) => return Read::Gone(DELETED),
            Err(error) => return Read::Failed(error),
        }
    };
    let updated = item_time(&item, "updated_at");
    // Every comment, review and review comment moves the item's time, so an item last changed
    // before that time holds nothing new.
    if updated.is_some_and(|updated| updated < candidate.since) {
        return Read::Done {
            records: Vec::new(),
            held: false,
            updated,
            history: BTreeSet::new(),
        };
    }
    let text = issue_built(&item, repo, &request.source.scheme, request.window_end);
    let opened_before =
        item_time(&item, "created_at").is_some_and(|opened| opened < candidate.since);
    let mut history = match &text {
        Built::Record(record) if opened_before => BTreeSet::from([record.pointer.clone()]),
        _ => BTreeSet::new(),
    };
    let mut collected = Collected::new(String::new());
    collect::push_built(&mut collected, text);
    match collect::follow_item(
        repo,
        request,
        &item,
        candidate.since,
        reader,
        &mut collected,
    ) {
        Ok(None) => {
            // Comments changed before that time are not listed, but reviews are listed whole.
            history.extend(
                collected
                    .records
                    .iter()
                    .filter(|record| record.ts < candidate.since)
                    .map(|record| record.pointer.clone()),
            );
            Read::Done {
                records: collected.records,
                held: collected.held > 0,
                updated,
                history,
            }
        }
        Ok(Some(stop)) => Read::Stopped(stop),
        Err(error) if is_gone(&error) => Read::Gone(DELETED),
        Err(error) => Read::Failed(error),
    }
}

/// The entry of an item the run read to `end`. An item search named this run is kept as seen,
/// with no watch, whatever the activity list says: its next change moves it into a later
/// search's range. Any other is watched until [`KEEP`] after its last activity when it was
/// watched, the activity list named it, or something of it waits beyond the window, and dropped
/// once that has passed; else kept as seen.
fn finished(
    candidate: &Candidate,
    held: bool,
    updated: Option<DateTime<Utc>>,
    end: DateTime<Utc>,
) -> Option<Entry> {
    let seen = Entry {
        stored: end,
        watch: Watch::Seen,
    };
    let kept = candidate.entry.and_then(Entry::keep);
    if candidate.item.is_some() || (kept.is_none() && candidate.acted.is_none() && !held) {
        return Some(seen);
    }
    let until = [
        kept,
        candidate.acted.map(|acted| acted + KEEP),
        updated.map(|updated| updated + KEEP),
    ]
    .into_iter()
    .flatten()
    .max()?;
    (until >= end).then_some(Entry {
        stored: end,
        watch: Watch::Until(until),
    })
}

/// The entry of an item a limit stopped: read from the same time next run; watched as it was,
/// or as the activity list asks, unless search named it this run.
fn unfinished(candidate: &Candidate) -> Entry {
    let acted = candidate.acted.map(|acted| acted + KEEP);
    let watch = match candidate.entry.and_then(Entry::keep).max(acted) {
        Some(until) if candidate.item.is_none() => Watch::Until(until),
        _ => Watch::Pending,
    };
    Entry {
        stored: candidate.since,
        watch,
    }
}

/// The entry of an item whose read failed: read from the same time on each run until
/// [`KEEP`] after its last activity the run knows of, or after `end` when it knows of none.
fn failed(candidate: &Candidate, end: DateTime<Utc>) -> Entry {
    let updated = candidate
        .item
        .as_ref()
        .and_then(|item| item_time(item, "updated_at"))
        .map(|updated| updated + KEEP);
    let until = [
        candidate.entry.and_then(Entry::keep),
        candidate.acted.map(|acted| acted + KEEP),
        updated,
    ]
    .into_iter()
    .flatten()
    .max()
    .unwrap_or(end + KEEP);
    Entry {
        stored: candidate.since,
        watch: Watch::Until(until),
    }
}
