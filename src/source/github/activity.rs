//! GitHub's repository activity pre-pass, and the queries of it the run sends before its hello
//! for the public repositories it owes a query, which also say what `GET /repos` would.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::api::github::{Repo, RepositoryRead};

use super::collect::{Governor, Reader};
use super::cursor_state::{Position, State};
use super::events::UnreadReason;
use super::public::Named;
use super::records::stream_id;
use super::{FetchRequest, GithubApi, Message, Warning};

/// How many repositories one pre-pass query asks about.
const ACTIVITY_BATCH: usize = 50;
/// What the pre-pass asks about each repository's issues and pull requests: the newest change to
/// an issue and to a pull request.
const ITEM_FIELDS: &str =
    "issues(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } } \
     pullRequests(first: 1, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { updatedAt } }";
/// What the pre-pass asks about the default branch's head.
const HEAD_FIELDS: &str = "target { oid ... on Commit { committedDate } }";
/// What `GET /repos` says of a repository that a query before the run's hello also asks
/// ([`ask_before_hello`]), beside the default branch's name: its id, whether it is private, and
/// its name as GitHub gives it now.
const IDENTITY_FIELDS: &str = "databaseId isPrivate nameWithOwner";

/// Which changes the pre-pass must discover.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Asked {
    /// Under the eligibility rule, only issues and pull requests can be stored.
    ItemsOnly,
    /// Without the rule, pushes and the default branch head are also read.
    All,
}
impl Asked {
    /// What the pre-pass asks about each repository, and with `identify` what `GET /repos` says
    /// of it too ([`IDENTITY_FIELDS`], and the default branch's name).
    fn fields(self, identify: bool) -> String {
        let branch = match (self, identify) {
            (Self::All, false) => format!("pushedAt defaultBranchRef {{ {HEAD_FIELDS} }} "),
            (Self::All, true) => format!("pushedAt defaultBranchRef {{ name {HEAD_FIELDS} }} "),
            (Self::ItemsOnly, false) => String::new(),
            (Self::ItemsOnly, true) => "defaultBranchRef { name } ".to_owned(),
        };
        if identify {
            format!("{branch}{ITEM_FIELDS} {IDENTITY_FIELDS}")
        } else {
            format!("{branch}{ITEM_FIELDS}")
        }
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
///
/// A public repository the event store serves (`served`) is asked about whatever its stream's
/// state, and comes back with when GitHub says it last changed ([`Prepass::changed`]): by that
/// the run tells a quiet repository from one the store holds nothing of ([`super::bus::Run::select`]).
/// It never comes back unchanged: an edit of a comment changes no issue, so GitHub can show a
/// repository quiet while the store holds a delivery its last read did not, which the run reads.
///
/// A repository that a query before the hello answered (`early`, [`ask_before_hello`]) is judged
/// by that answer and not asked again. One whose query GitHub did not answer is read through its
/// REST listings and not asked again when each name that query asked about is read, or left
/// unread by its `GET /repos` while GitHub's answer named no fault of it: the pre-pass's one
/// query would have asked those repositories and failed as well. Otherwise, when a name in it
/// did not resolve to a repository the run reads, it is asked as any other is.
#[allow(
    clippy::too_many_arguments,
    reason = "what the pre-pass asks, of whom, and where it warns"
)]
pub(super) fn unchanged_repositories<C: GithubApi + ?Sized>(
    repos: &[(u64, Repo)],
    served: &BTreeSet<u64>,
    request: &FetchRequest,
    state: &State,
    mut early: Early,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    asked: Asked,
    governor: &mut Governor,
) -> Result<Prepass> {
    let mut candidates: BTreeMap<u64, Vec<Candidate<'_>>> = BTreeMap::new();
    for (installation, repo) in repos {
        if let Some((position, settled)) =
            askable(request, state, &stream_id(repo), served.contains(&repo.id))
        {
            candidates
                .entry(*installation)
                .or_default()
                .push((repo, position, settled));
        }
    }
    let mut prepass = Prepass::default();
    // A query before the hello that GitHub did not answer counts as the pre-pass's failed query
    // when each name it asked about is read, or left unread by its `GET /repos` while GitHub's
    // answer named no fault of it ([`EarlyFailure::whole`]): it is warned of for the
    // repositories the run reads, which are read through their REST listings and not asked
    // again, as a failed query's are. When GitHub's rate limit stopped the run, which holds its
    // repositories as the stop holds a read ([`Early::stopped`]), it is warned of as any query
    // is. Otherwise the query asked about a name that resolved to no repository the run reads,
    // and the others are asked again below.
    let mut unanswered: BTreeSet<u64> = BTreeSet::new();
    for failed in &early.failed {
        if failed.whole() {
            let read = Unanswered {
                error: failed.unanswered.error.clone(),
                count: failed.bound.len(),
                from_store: failed.bound.iter().filter(|id| served.contains(id)).count(),
            };
            if read.count > 0 {
                warn_unanswered(sink, early.installation, &read)?;
            }
            unanswered.extend(&failed.bound);
        } else if early.stopped.is_some() {
            warn_unanswered(sink, early.installation, &failed.unanswered)?;
        }
    }
    for (installation, listed) in candidates {
        let mut unasked = Vec::new();
        for candidate in listed {
            if unanswered.contains(&candidate.0.id) {
                continue;
            }
            match early.bound.remove(&candidate.0.id) {
                Some(activity) => judge(&mut prepass, served, asked, &candidate, &activity),
                None => unasked.push(candidate),
            }
        }
        for batch in unasked.chunks(ACTIVITY_BATCH) {
            let asking: Vec<(&str, &str)> = batch
                .iter()
                .map(|(repo, _, _)| (repo.owner.as_str(), repo.name.as_str()))
                .collect();
            let mut reader = Reader::new(api, installation, governor);
            match ask(&mut reader, &asking, asked, false) {
                Ok(answers) => {
                    for (candidate, answer) in batch.iter().zip(answers) {
                        judge(&mut prepass, served, asked, candidate, &answer.activity);
                    }
                }
                Err(Failed { error, .. }) => {
                    let failed = Unanswered {
                        error: format!("{error:#}"),
                        count: batch.len(),
                        from_store: batch
                            .iter()
                            .filter(|(repo, _, _)| served.contains(&repo.id))
                            .count(),
                    };
                    warn_unanswered(sink, installation, &failed)?;
                }
            }
        }
    }
    Ok(prepass)
}

/// A pre-pass query GitHub did not answer: why, how many repositories it asked about, and how
/// many of those the event store serves.
struct Unanswered {
    error: String,
    count: usize,
    from_store: usize,
}

/// Warns that `failed`, a query sent with `installation`'s token, left its repositories to their
/// REST listings or to the event store. GitHub's errors name the repositories it could not
/// resolve, so only the job log carries them. A repository the event store serves is read from
/// the store all the same, and holds its cursor ([`super::bus::Selection::unconfirmed`]).
fn warn_unanswered(
    sink: &mut dyn FnMut(Message) -> Result<()>,
    installation: u64,
    failed: &Unanswered,
) -> Result<()> {
    let Unanswered {
        error,
        count,
        from_store,
    } = failed;
    let read = match *from_store {
        0 => "each is read through its REST listings".to_owned(),
        all if all == *count => "each is read from the GitHub event store, which serves it, and holds its cursor until GitHub answers".to_owned(),
        some => format!("each is read through its REST listings, except the {some} the GitHub event store serves, which are read from the store and hold their cursors until GitHub answers"),
    };
    let fallback = |why: &str| {
        format!(
            "installation {installation}: GitHub's GraphQL API did not say when {count} repositories last changed, so {read}{why}"
        )
    };
    sink(
        Warning::new(fallback(""))
            .with_detail(fallback(&format!(": {error}")))
            .into_message(None),
    )
}

/// A repository the pre-pass asks about, with the position its cursor names and whether its
/// stream is settled.
type Candidate<'r> = (&'r Repo, Position, bool);

/// Notes what `activity`, the pre-pass's answer on `candidate`, says: when the repository last
/// changed, if the event store serves it, and that a REST read would list nothing in it, if its
/// stream is settled, the store does not serve it, and it is quiet since its stored time with
/// the head its cursor names.
fn judge(
    prepass: &mut Prepass,
    served: &BTreeSet<u64>,
    asked: Asked,
    (repo, position, settled): &Candidate<'_>,
    activity: &Activity,
) {
    let is_served = served.contains(&repo.id);
    if is_served {
        prepass.changed.insert(stream_id(repo), activity.newest);
    }
    let quiet = activity.newest.is_none_or(|time| time < position.stored);
    let same_head = asked == Asked::ItemsOnly
        || position
            .head
            .as_ref()
            .is_none_or(|head| activity.head.as_ref() == Some(head));
    if *settled && quiet && same_head && !is_served {
        prepass
            .unchanged
            .insert(stream_id(repo), position.head.clone());
    }
}

/// Whether the pre-pass asks about `stream`, and if so the position its cursor names and whether
/// it is settled: a cursor names it, it is settled or the event store serves its repository
/// (`served`), and its cursor is readable.
pub(super) fn askable(
    request: &FetchRequest,
    state: &State,
    stream: &str,
    served: bool,
) -> Option<(Position, bool)> {
    let cursor = request.cursors.get(stream)?;
    let settled = state.settled.get(stream) == Some(cursor);
    if !settled && !served {
        return None;
    }
    Position::read(Some(cursor), request.window_end, request.backfill_hours)
        .ok()
        .map(|position| (position, settled))
}

/// Whether the run's pre-pass owes a query for the public repository `named`, as
/// [`unchanged_repositories`] decides it ([`askable`]) for the stream its cursor names
/// ([`cursor_of`]); the event store serves it when `served`, the names
/// `public_repositories_from_events` gives, names it.
pub(super) fn owed(named: &Named, request: &FetchRequest, state: &State, served: &[Named]) -> bool {
    cursor_of(named, request)
        .is_some_and(|(key, _)| askable(request, state, key, named.among(served)).is_some())
}

/// The stream and cursor `request` gives the public repository `named`: the cursor of its
/// stream by the name `public_repositories` gives or, when no cursor names that, the one cursor
/// that names it in another case.
pub(super) fn cursor_of<'r>(
    named: &Named,
    request: &'r FetchRequest,
) -> Option<(&'r String, &'r String)> {
    let stream = named.stream();
    request.cursors.get_key_value(&stream).or_else(|| {
        let mut other_case = request
            .cursors
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(&stream));
        match (other_case.next(), other_case.next()) {
            (Some(only), None) => Some(only),
            _ => None,
        }
    })
}

/// What the queries before the run's hello said of the public repositories the pre-pass owes a
/// query ([`ask_before_hello`]), for the run's reads of those repositories
/// ([`super::public::by_read`]) and for its pre-pass after the hello ([`unchanged_repositories`]).
#[derive(Default)]
pub(super) struct Early {
    /// The answer on each name not yet bound to a repository, by the lower-case stream of the
    /// name `public_repositories` gives. A query GitHub did not answer gives none.
    names: BTreeMap<String, Answer>,
    /// When GitHub says each repository the run reads as a public one last changed, by the
    /// repository's id.
    bound: BTreeMap<u64, Activity>,
    /// Each query GitHub did not answer.
    failed: Vec<EarlyFailure>,
    /// The installation whose token asked.
    installation: u64,
    /// Why GitHub's rate limit stopped the run's reads while it asked, when it did.
    stopped: Option<UnreadReason>,
}

/// A query before the hello that GitHub did not answer: why; the lower-case streams of the
/// names it asked about, and of those whose fault GitHub's answer named; the ids of the
/// repositories the run reads those names as, and the names it reads so; and the names whose
/// `GET /repos` GitHub did not answer.
struct EarlyFailure {
    unanswered: Unanswered,
    names: BTreeSet<String>,
    about: BTreeSet<String>,
    bound: BTreeSet<u64>,
    read: BTreeSet<String>,
    unread: BTreeSet<String>,
}

impl EarlyFailure {
    /// Whether the query counts as the pre-pass's one failed query: each name it asked about is
    /// read, or left unread by its `GET /repos` while GitHub's answer named no fault of it, so
    /// the pre-pass would have asked the repositories the run reads of them, and nothing in the
    /// answer says it would have been answered.
    fn whole(&self) -> bool {
        self.names.iter().all(|name| {
            self.read.contains(name) || (self.unread.contains(name) && !self.about.contains(name))
        })
    }
}

impl Early {
    /// What `GET /repos` would say of `named`, when the query said all of it.
    pub(super) fn read(&mut self, named: &Named) -> Option<RepositoryRead> {
        self.names
            .get_mut(&named.stream().to_ascii_lowercase())?
            .read
            .take()
    }

    /// Keeps the answer on `named` as the answer on `repo`, which the run reads it as: the
    /// answer on that name or on the name `repo` has now, as when a stale name's `GET /repos`
    /// answers the repository a query asked by its new name. An answer that gives another id is
    /// of another repository, as when GitHub gave the name to another one between the query and
    /// the `GET /repos`: it is dropped, and the pre-pass after the hello asks about `repo`.
    /// Otherwise notes that the run reads as `repo` a name a query GitHub did not answer asked
    /// about.
    pub(super) fn bind(&mut self, named: &Named, repo: &Repo) {
        let keys = [
            named.stream().to_ascii_lowercase(),
            stream_id(repo).to_ascii_lowercase(),
        ];
        if let Some(answer) = keys.iter().find_map(|key| self.names.remove(key)) {
            if answer.id.is_none_or(|id| id == repo.id) {
                self.bound.insert(repo.id, answer.activity);
            }
        } else if let Some((failed, key)) = self.failed.iter_mut().find_map(|failed| {
            let key = keys.iter().find(|key| failed.names.contains(*key))?.clone();
            Some((failed, key))
        }) {
            failed.bound.insert(repo.id);
            failed.read.insert(key);
        }
    }

    /// Notes that GitHub did not answer the `GET /repos` of `named`, a name a query GitHub did
    /// not answer asked about: as for a name the run reads, that query is not asked again for it.
    pub(super) fn left_unread(&mut self, named: &Named) {
        let name = named.stream().to_ascii_lowercase();
        if let Some(failed) = self
            .failed
            .iter_mut()
            .find(|failed| failed.names.contains(&name))
        {
            failed.unread.insert(name);
        }
    }

    /// Why GitHub's rate limit stopped the run's reads while this query was asked, when it
    /// did: the run sends no read after, so each public repository it has not resolved is held
    /// as the stop holds a repository's read ([`super::collect::held_after_limit`]).
    pub(super) const fn stopped(&self) -> Option<UnreadReason> {
        self.stopped
    }
}

/// Sends before the run's hello, with `installation`'s token, one pre-pass query that the run
/// owes ([`owed`]), for the first [`ACTIVITY_BATCH`] of `names`, the public repositories it would
/// read with `GET /repos`, the query also asking what `GET /repos` says of each; `served` names
/// those the event store serves. It sends one query alone, so a rate-limit stop on a later
/// `GET /repos`, after which the pre-pass sends nothing, follows one point at most: each name
/// after the first [`ACTIVITY_BATCH`] is read with `GET /repos` and asked about after the hello,
/// as before. A query GitHub does not answer whole says nothing of any of its repositories: each
/// is read with `GET /repos`, and the pre-pass after the hello judges it as a failed query's
/// ([`unchanged_repositories`]), asking again those the failed query asked, in as few queries as
/// the pre-pass would send. It sends nothing when GitHub's rate limit already stopped the run's
/// reads.
pub(super) fn ask_before_hello<C: GithubApi + ?Sized>(
    names: &[&Named],
    served: &[Named],
    installation: u64,
    asked: Asked,
    (api, governor): (&C, &mut Governor),
) -> Early {
    let mut early = Early {
        installation,
        ..Early::default()
    };
    if Reader::new(api, installation, governor)
        .stop_reason()
        .is_some()
    {
        return early;
    }
    let batch = names.get(..ACTIVITY_BATCH).unwrap_or(names);
    if batch.is_empty() {
        return early;
    }
    let asking: Vec<(&str, &str)> = batch
        .iter()
        .map(|named| (named.owner.as_str(), named.name.as_str()))
        .collect();
    let mut reader = Reader::new(api, installation, governor);
    let answer = ask(&mut reader, &asking, asked, true);
    let stopped = reader.stop_reason().is_some();
    match answer {
        Ok(answers) => {
            for (named, answer) in batch.iter().zip(answers) {
                early
                    .names
                    .insert(named.stream().to_ascii_lowercase(), answer);
            }
        }
        Err(Failed { error, .. }) if !stopped && unanswered_once(&error) => {
            // The query is sent once: after an answer lost in transit, a refused token or a
            // rate limit the run waits out, each name is read with `GET /repos` and asked after
            // the hello, as before the change, with its resends.
            eprintln!(
                "github: the query before the hello got no answer ({error:#}); each repository is read with GET /repos and asked after the hello"
            );
        }
        Err(Failed { error, about }) => {
            let stream = |named: &&Named| named.stream().to_ascii_lowercase();
            early.failed.push(EarlyFailure {
                unanswered: Unanswered {
                    error: format!("{error:#}"),
                    count: batch.len(),
                    from_store: batch.iter().filter(|named| named.among(served)).count(),
                },
                names: batch.iter().map(stream).collect(),
                about: about
                    .iter()
                    .filter_map(|index| batch.get(*index))
                    .map(stream)
                    .collect(),
                bound: BTreeSet::new(),
                read: BTreeSet::new(),
                unread: BTreeSet::new(),
            });
        }
    }
    early.stopped = Reader::new(api, installation, governor).stop_reason();
    early
}

/// Whether GitHub gave the query before the hello no answer for a reason the run would send it
/// again for: an answer lost in transit, a refused token, or a rate limit the run waits out.
fn unanswered_once(error: &anyhow::Error) -> bool {
    crate::api::client::transient(error).is_some()
        || error
            .downcast_ref::<crate::api::github::Unauthorized>()
            .is_some()
        || error
            .downcast_ref::<crate::api::github::Throttled>()
            .is_some()
}

/// What the pre-pass learned: the streams a REST read would list nothing in, each with the
/// head its cursor names, and when GitHub says each public repository the event store serves
/// last changed, by stream, or `None` when it holds nothing that can change.
#[derive(Default)]
pub(super) struct Prepass {
    pub(super) unchanged: BTreeMap<String, Option<String>>,
    pub(super) changed: BTreeMap<String, Option<DateTime<Utc>>>,
}

/// What the pre-pass learned of one repository: its newest change, and its default branch head.
struct Activity {
    newest: Option<DateTime<Utc>>,
    head: Option<String>,
}

/// One repository's answer: when it last changed and, when the query asked what `GET /repos`
/// says of it, the id it gives and what `GET /repos` would say, when the answer says all of it.
struct Answer {
    activity: Activity,
    id: Option<u64>,
    read: Option<RepositoryRead>,
}

/// A query GitHub did not answer whole: why, and the position of each repository whose fault
/// GitHub's answer names: an error about its alias, or an answer on it that leaves it out or
/// lacks a field.
struct Failed {
    error: anyhow::Error,
    about: BTreeSet<usize>,
}

impl From<anyhow::Error> for Failed {
    fn from(error: anyhow::Error) -> Self {
        Self {
            error,
            about: BTreeSet::new(),
        }
    }
}

/// Asks GitHub when each of `repos`, `(owner, name)`, last changed, in one query, and with
/// `identify` what `GET /repos` says of each. Returns each one's answer, in their order, or why
/// GitHub's answer does not say when every one last changed. With `identify` it asks before the
/// hello, and sends the query once: an answer lost in transit is not asked for again.
fn ask<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repos: &[(&str, &str)],
    asked: Asked,
    identify: bool,
) -> Result<Vec<Answer>, Failed> {
    let fields = asked.fields(identify);
    let mut parameters = Vec::with_capacity(repos.len());
    let mut aliases = Vec::with_capacity(repos.len());
    let mut variables = serde_json::Map::new();
    for (index, (owner, name)) in repos.iter().enumerate() {
        parameters.push(format!("$o{index}: String!, $n{index}: String!"));
        aliases.push(format!(
            "r{index}: repository(owner: $o{index}, name: $n{index}) {{ {fields} }}"
        ));
        variables.insert(format!("o{index}"), Value::String((*owner).to_owned()));
        variables.insert(format!("n{index}"), Value::String((*name).to_owned()));
    }
    let query = format!(
        "query({}) {{ {} }}",
        parameters.join(", "),
        aliases.join(" ")
    );
    let request = json!({ "query": query, "variables": variables });
    let answer = if identify {
        reader.graphql_once(&request)?
    } else {
        reader.graphql(&request)?
    };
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
        let about = errors
            .iter()
            .filter_map(|error| {
                let alias = error.pointer("/path/0")?.as_str()?.strip_prefix('r')?;
                alias.parse::<usize>().ok()
            })
            .filter(|index| *index < repos.len())
            .collect();
        return Err(Failed {
            error: anyhow!("it answered with errors: {text}"),
            about,
        });
    }
    let data = answer
        .get("data")
        .and_then(Value::as_object)
        .context("its answer carries no data")?;
    repos
        .iter()
        .enumerate()
        .map(|(index, (owner, name))| {
            let node = data.get(&format!("r{index}"));
            answer_on(node, &format!("{owner}/{name}"), asked, identify).map_err(|error| Failed {
                error,
                about: BTreeSet::from([index]),
            })
        })
        .collect()
}

/// The answer `node` gives on `repository`, in a query that asked `asked` and, with `identify`,
/// what `GET /repos` says of it; an error when it leaves the repository out or lacks a field.
fn answer_on(
    node: Option<&Value>,
    repository: &str,
    asked: Asked,
    identify: bool,
) -> Result<Answer> {
    let node = node
        .filter(|node| node.is_object())
        .with_context(|| format!("its answer says nothing of {repository}"))?;
    let activity = newest_change(node, asked)
        .with_context(|| format!("reading its answer for {repository}"))?;
    let (id, read) = if identify {
        (
            node.get("databaseId").and_then(Value::as_u64),
            identity(node),
        )
    } else {
        (None, None)
    };
    Ok(Answer { activity, id, read })
}

/// What `GET /repos` would say of the repository `node` answers on, when `node` says all of it:
/// its id, whether it is private, its owner and name as GitHub gives them now, and its default
/// branch.
fn identity(node: &Value) -> Option<RepositoryRead> {
    let (owner, name) = node.get("nameWithOwner")?.as_str()?.split_once('/')?;
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(RepositoryRead::Found {
        repo: Repo {
            id: node.get("databaseId")?.as_u64()?,
            owner: owner.to_owned(),
            name: name.to_owned(),
            default_branch: node.pointer("/defaultBranchRef/name")?.as_str()?.to_owned(),
        },
        private: node.get("isPrivate")?.as_bool()?,
    })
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
