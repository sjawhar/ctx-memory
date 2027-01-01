//! GitHub's repository activity pre-pass, and the queries of it the run sends before its hello
//! for the public repositories it owes a query, which also say what `GET /repos` would.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context as _, Result};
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
/// the end with nothing held — is asked about; any other is read through REST. A repository
/// GitHub's answer says nothing of, or an error of which names it, is read through REST, and so
/// is each of a batch that GitHub fails whole. Each unchanged stream comes back with the head its
/// cursor names, which its next cursor keeps.
///
/// A public repository the event store serves (`served`) is asked about whatever its stream's
/// state, and comes back with when GitHub says it last changed ([`Prepass::changed`]): by that
/// the run tells a quiet repository from one the store holds nothing of ([`super::bus::Run::select`]).
/// It never comes back unchanged: an edit of a comment changes no issue, so GitHub can show a
/// repository quiet while the store holds a delivery its last read did not, which the run reads.
///
/// A repository a query before the hello asked about (`early`, [`ask_before_hello`]) is judged
/// by that answer, or read through REST when it gave none, and is not asked again.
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
        let stream = stream_id(repo);
        let Some(cursor) = request.cursors.get(&stream) else {
            continue;
        };
        let settled = state.settled.get(&stream) == Some(cursor);
        if !settled && !served.contains(&repo.id) {
            continue;
        }
        if let Ok(position) =
            Position::read(Some(cursor), request.window_end, request.backfill_hours)
        {
            candidates
                .entry(*installation)
                .or_default()
                .push((repo, position, settled));
        }
    }
    let mut prepass = Prepass::default();
    // Each query that left repositories unanswered, by query: its installation, GitHub's first
    // error, how many repositories it left, and how many of those the event store serves.
    let mut failed: BTreeMap<usize, (u64, String, usize, usize)> = BTreeMap::new();
    let mut fail = |batch: usize, installation: u64, error: String, from_store: bool| {
        let entry = failed
            .entry(batch)
            .or_insert_with(|| (installation, error, 0, 0));
        entry.2 += 1;
        entry.3 += usize::from(from_store);
    };
    let mut batches = early.batches;
    for (installation, listed) in candidates {
        let mut unasked = Vec::new();
        let mut answered = Vec::new();
        for candidate in listed {
            match early.bound.remove(&candidate.0.id) {
                Some((batch, answer)) => answered.push((candidate, batch, answer.activity)),
                None => unasked.push(candidate),
            }
        }
        for batch in unasked.chunks(ACTIVITY_BATCH) {
            let asking: Vec<(&str, &str)> = batch
                .iter()
                .map(|(repo, _, _)| (repo.owner.as_str(), repo.name.as_str()))
                .collect();
            let answers = ask(
                &mut Reader::new(api, installation, governor),
                &asking,
                asked,
                false,
            );
            for (candidate, answer) in batch.iter().zip(answers) {
                match answer.activity {
                    Ok(activity) => judge(&mut prepass, served, asked, candidate, &activity),
                    Err(error) => fail(
                        batches,
                        installation,
                        error,
                        served.contains(&candidate.0.id),
                    ),
                }
            }
            batches += 1;
        }
        for (candidate, batch, activity) in answered {
            match activity {
                Ok(activity) => judge(&mut prepass, served, asked, &candidate, &activity),
                Err(error) => fail(batch, installation, error, served.contains(&candidate.0.id)),
            }
        }
    }
    // A query before the hello that GitHub's rate limit stopped left its repositories unread,
    // each held as the stop holds a read ([`Early::stopped`]), and is warned of as any query.
    if early.stopped.is_some() {
        for (name, (batch, answer)) in early.names {
            if let Err(error) = answer.activity {
                fail(
                    batch,
                    early.installation,
                    error,
                    early.from_store.contains(&name),
                );
            }
        }
    }
    // GitHub's errors name the repositories it could not resolve, so only the job log carries
    // them. A repository the event store serves is read from the store all the same, and holds
    // its cursor ([`super::bus::Selection::unconfirmed`]).
    for (installation, error, count, from_store) in failed.into_values() {
        let read = match from_store {
            0 => "each is read through its REST listings".to_owned(),
            all if all == count => "each is read from the GitHub event store, which serves it, and holds its cursor until GitHub answers".to_owned(),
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
        )?;
    }
    Ok(prepass)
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

/// Whether the run's pre-pass owes a query for the public repository `named`, as
/// [`unchanged_repositories`] decides it by the stream of the name GitHub gives: a cursor names
/// its stream, by the name `public_repositories` gives or, when no cursor does, by the one
/// cursor that names it in another case; that cursor is readable; and its stream is settled, or
/// `served`, the names `public_repositories_from_events` gives, names it.
pub(super) fn owed(named: &Named, request: &FetchRequest, state: &State, served: &[Named]) -> bool {
    let Some((key, cursor)) = cursor_of(named, request) else {
        return false;
    };
    let stream = named.stream();
    let from_events = served
        .iter()
        .any(|name| name.stream().eq_ignore_ascii_case(&stream));
    (from_events || state.settled.get(key) == Some(cursor))
        && Position::read(Some(cursor), request.window_end, request.backfill_hours).is_ok()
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
        let other_case: Vec<_> = request
            .cursors
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case(&stream))
            .collect();
        match other_case.as_slice() {
            [only] => Some(*only),
            _ => None,
        }
    })
}

/// What the queries before the run's hello said of the public repositories the pre-pass owes a
/// query ([`ask_before_hello`]), for the run's reads of those repositories
/// ([`super::public::resolve`]) and for its pre-pass after the hello ([`unchanged_repositories`]).
#[derive(Default)]
pub(super) struct Early {
    /// The answer on each name not yet bound to a repository, with the query that asked it, by
    /// the lower-case stream of the name `public_repositories` gives.
    names: BTreeMap<String, (usize, Answer)>,
    /// The answer on each repository the run reads as a public one, with the query that asked
    /// it, by the repository's id.
    bound: BTreeMap<u64, (usize, Answer)>,
    /// How many queries it sent, and with which installation's token.
    batches: usize,
    installation: u64,
    /// The names among `names` that the event store serves, as `names` keys them.
    from_store: BTreeSet<String>,
    /// Why GitHub's rate limit stopped the run's reads while it asked, when it did.
    stopped: Option<UnreadReason>,
}

impl Early {
    /// What `GET /repos` would say of `named`, when the query said all of it.
    pub(super) fn read(&mut self, named: &Named) -> Option<RepositoryRead> {
        self.names
            .get_mut(&named.stream().to_ascii_lowercase())?
            .1
            .read
            .take()
    }

    /// Keeps the answer on `named` as the answer on repository `id`, which the run reads it as.
    pub(super) fn bind(&mut self, named: &Named, id: u64) {
        if let Some(answer) = self.names.remove(&named.stream().to_ascii_lowercase()) {
            self.bound.insert(id, answer);
        }
    }

    /// Why GitHub's rate limit stopped the run's reads while these queries were asked, when it
    /// did: the run sends no read after, so each public repository it has not resolved is held
    /// as the stop holds a repository's read ([`super::collect::held_after_limit`]).
    pub(super) const fn stopped(&self) -> Option<UnreadReason> {
        self.stopped
    }
}

/// Sends before the run's hello, with `installation`'s token, the pre-pass queries that the run
/// owes for `names` ([`owed`]), the public repositories it would read with `GET /repos`, each
/// query also asking what `GET /repos` says of each; `served` names those the event store
/// serves. An error of GitHub's, for the query or for one repository, leaves that repository to
/// `GET /repos`; the pre-pass after the hello warns of it ([`unchanged_repositories`]).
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
    let before = Reader::new(api, installation, governor).stop_reason();
    for batch in names.chunks(ACTIVITY_BATCH) {
        let asking: Vec<(&str, &str)> = batch
            .iter()
            .map(|named| (named.owner.as_str(), named.name.as_str()))
            .collect();
        let answers = ask(
            &mut Reader::new(api, installation, governor),
            &asking,
            asked,
            true,
        );
        for (named, answer) in batch.iter().zip(answers) {
            let name = named.stream().to_ascii_lowercase();
            if served
                .iter()
                .any(|other| other.stream().eq_ignore_ascii_case(&name))
            {
                early.from_store.insert(name.clone());
            }
            early.names.insert(name, (early.batches, answer));
        }
        early.batches += 1;
    }
    if before.is_none() {
        early.stopped = Reader::new(api, installation, governor).stop_reason();
    }
    early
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

/// One repository's answer: when it last changed, or why GitHub's answer does not say; and what
/// `GET /repos` would say of it, when the query asked that and the answer says all of it.
struct Answer {
    activity: Result<Activity, String>,
    read: Option<RepositoryRead>,
}

/// Asks GitHub when each of `repos`, `(owner, name)`, last changed, in one query, and with
/// `identify` what `GET /repos` says of each. Returns each one's answer, in their order. An
/// error whose `path` starts at one repository's alias fails that repository alone; any other
/// error, or a query GitHub does not answer, fails every one.
fn ask<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repos: &[(&str, &str)],
    asked: Asked,
    identify: bool,
) -> Vec<Answer> {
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
    let all_fail = |error: String| -> Vec<Answer> {
        repos
            .iter()
            .map(|_| Answer {
                activity: Err(error.clone()),
                read: None,
            })
            .collect()
    };
    let answer = match reader.graphql(&json!({ "query": query, "variables": variables })) {
        Ok(answer) => answer,
        Err(error) => return all_fail(format!("{error:#}")),
    };
    let mut blamed = BTreeMap::new();
    if let Some(errors) = answer
        .get("errors")
        .and_then(Value::as_array)
        .filter(|errors| !errors.is_empty())
    {
        for error in errors {
            let alias = error
                .pointer("/path/0")
                .and_then(Value::as_str)
                .and_then(|alias| alias.strip_prefix('r'))
                .and_then(|index| index.parse::<usize>().ok())
                .filter(|index| *index < repos.len());
            let Some(index) = alias else {
                return all_fail(format!("it answered with errors: {}", excerpt(errors)));
            };
            blamed
                .entry(index)
                .or_insert_with(|| format!("it answered with errors: {}", excerpt(error)));
        }
    }
    let Some(data) = answer.get("data").and_then(Value::as_object) else {
        return all_fail("its answer carries no data".to_owned());
    };
    repos
        .iter()
        .enumerate()
        .map(|(index, (owner, name))| {
            let node = data
                .get(&format!("r{index}"))
                .filter(|node| node.is_object());
            let activity = match (blamed.remove(&index), node) {
                (Some(error), _) => Err(error),
                (None, None) => Err(format!("its answer says nothing of {owner}/{name}")),
                (None, Some(node)) => newest_change(node, asked)
                    .map_err(|error| format!("reading its answer for {owner}/{name}: {error:#}")),
            };
            let read = node
                .filter(|_| identify && activity.is_ok())
                .and_then(identity);
            Answer { activity, read }
        })
        .collect()
}

/// The first 300 characters of `errors`, GitHub's errors, as JSON.
fn excerpt<T: serde::Serialize>(errors: &T) -> String {
    serde_json::to_string(errors)
        .unwrap_or_default()
        .chars()
        .take(300)
        .collect()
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
