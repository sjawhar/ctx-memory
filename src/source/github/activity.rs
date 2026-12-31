//! GitHub's repository activity pre-pass.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::{json, Value};

use crate::api::github::Repo;

use super::collect::{Governor, Reader};
use super::cursor_state::{Position, State};
use super::records::stream_id;
use super::{FetchRequest, GithubApi, Message, Warning};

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
pub(super) enum Asked {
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
#[allow(
    clippy::too_many_arguments,
    reason = "what the pre-pass asks, of whom, and where it warns"
)]
pub(super) fn unchanged_repositories<C: GithubApi + ?Sized>(
    repos: &[(u64, Repo)],
    served: &BTreeSet<u64>,
    request: &FetchRequest,
    state: &State,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
    asked: Asked,
    governor: &mut Governor,
) -> Result<Prepass> {
    let mut candidates: BTreeMap<u64, Vec<(&Repo, Position, bool)>> = BTreeMap::new();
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
    for (installation, listed) in candidates {
        for batch in listed.chunks(ACTIVITY_BATCH) {
            let batch_repos: Vec<&Repo> = batch.iter().map(|(repo, _, _)| *repo).collect();
            let mut reader = Reader::new(api, installation, governor);
            match newest_changes(&mut reader, &batch_repos, asked) {
                Ok(activity) => {
                    for ((repo, position, settled), activity) in batch.iter().zip(activity) {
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
                }
                // GitHub's errors name the repositories it could not resolve, so only the job
                // log carries them. A repository the event store serves is read from the store
                // all the same, and holds its cursor ([`super::bus::Selection::unconfirmed`]).
                Err(error) => {
                    let from_store = batch
                        .iter()
                        .filter(|(repo, _, _)| served.contains(&repo.id))
                        .count();
                    let read = match from_store {
                        0 => "each is read through its REST listings".to_owned(),
                        all if all == batch.len() => "each is read from the GitHub event store, which serves it, and holds its cursor until GitHub answers".to_owned(),
                        some => format!("each is read through its REST listings, except the {some} the GitHub event store serves, which are read from the store and hold their cursors until GitHub answers"),
                    };
                    let fallback = |why: &str| {
                        format!(
                            "installation {installation}: GitHub's GraphQL API did not say when {} repositories last changed, so {read}{why}",
                            batch.len()
                        )
                    };
                    sink(
                        Warning::new(fallback(""))
                            .with_detail(fallback(&format!(": {error:#}")))
                            .into_message(None),
                    )?;
                }
            }
        }
    }
    Ok(prepass)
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
