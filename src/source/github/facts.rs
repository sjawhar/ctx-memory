//! Item facts under the eligibility rule: the GraphQL reads of each listed or watched item, its
//! base branch's rules and its head, and the review-request and assigned records they make.
//! The REST feed reaches this only through [`Reader`].

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::api::github::{api_base, PageKind, Repo};
use crate::eligibility::raw::{self, PullFactsRaw};
use crate::record::Record;
use crate::source::Warning;

use super::collect::{FactBudgetExhausted, Reader};
use super::events::{Gates, RequestLine, RequestTo, RequestVerdict, Unread, UnreadReason, Why};
use super::marks::RunMarks;
use super::pulls::{
    append_contexts, contexts_query, heads_query, items_query, kind, needs_head, parse_heads,
    parse_items, watched, BranchRules, Completeness, HeadFacts, ItemFacts, Kind, RequiredCheck,
    Reviewer, Wait, CONTEXTS_PATH, ITEMS_PER_QUERY,
};
use super::records::{assigned_built, review_request_built, stream_id, Built};
use super::states::{CheckState, MergeState};
use super::watch::Watch;
use super::{GithubApi, SourceRule};

/// What the run does about item facts under the eligibility rule.
pub(super) enum Facts<'a> {
    /// The rule is off: no fact is read and no watch list is kept.
    Off,
    /// The watch list cannot be read: no fact is read, the list stays as it is, and each
    /// stream read holds the cursor it was given, so the items it lists are listed again, and
    /// their facts read, once the list can be read.
    Held,
    Read(Box<FactsRun<'a>>),
}

impl<'a> Facts<'a> {
    /// The fact reads, when the run reads facts.
    pub(super) fn run(&mut self) -> Option<&mut FactsRun<'a>> {
        match self {
            Self::Read(run) => Some(run),
            Self::Off | Self::Held => None,
        }
    }
}

/// What one run's fact reads carry from repository to repository under the eligibility rule:
/// the rule, the fact queries left, the watch list, and the items whose facts are unread.
pub(super) struct FactsRun<'a> {
    pub(super) rule: &'a SourceRule,
    pub(super) budget: FactsBudget,
    pub(super) watch: Watch,
    /// Where the fact budget stopped in each repository: the item it did not reach that waited
    /// longest, which the repository's next read asks for first. The source's state keeps them
    /// ([`super::cursor_state::State::fact_resume`]); they only order the reads.
    pub(super) points: BTreeMap<String, u64>,
    /// Each repository this run's fact reads read, in the order they read them, and whether the
    /// budget left an item of it unreached ([`Self::next_start`]).
    pub(super) reached: Vec<(String, bool)>,
    /// The repository the run's round started at.
    pub(super) start: Option<String>,
    pub(super) rules: BTreeMap<(String, String), RulesRead>,
    /// Each stream's items whose facts a read left unread, which its next event window reads
    /// though no delivery names them, and the marked items this run's reads finished
    /// ([`RunMarks`]). Each read of an item marks it or finishes it ([`follow_items`]), and a
    /// stream whose read stores nothing gives back the marks it had before the read.
    pub(super) marks: RunMarks,
}

pub(super) enum RulesRead {
    Known(BranchRules),
    Unavailable,
    Incomplete(Wait),
    /// The rules are longer than the one page the read asks for ([`Completeness::Cut`]).
    Cut,
}

impl FactsRun<'_> {
    /// Saves the watch list for the next run, with where that run starts ([`Self::next_start`]),
    /// first forgetting each stream not in `streams` when the run knows every repository the app
    /// reads.
    pub(super) fn finish(mut self, streams: Option<&[String]>, dir: &Path) -> Result<()> {
        let next = self.next_start();
        self.watch.set_resume(next);
        if let Some(streams) = streams {
            self.watch.retain_streams(streams);
        }
        self.watch.save(dir)
    }

    /// Where the next run starts, with that repository's point: at the first repository after
    /// this run's start, in the order this run read them, that the budget left an item of
    /// unreached, else at the start when it left one there. The installed repositories are read
    /// before the public ones, so they come first. A start at a public repository does not put
    /// it before them: each run reads the installed ones first, wherever it starts, and a public
    /// one gets only the queries they leave ([`super::reading_order`]).
    pub(super) fn next_start(&self) -> Option<(String, u64)> {
        let start = |stream: &String| self.start.as_ref() == Some(stream);
        let unreached = self.reached.iter().filter(|(_, unreached)| *unreached);
        unreached
            .clone()
            .filter(|(stream, _)| !start(stream))
            .chain(unreached.filter(|(stream, _)| start(stream)))
            .find_map(|(stream, _)| Some((stream.clone(), *self.points.get(stream)?)))
    }
}

/// How many GraphQL fact queries the run may still send.
pub(super) struct FactsBudget(pub(super) u32);

impl FactsBudget {
    /// Spends one query, or answers `false` when none is left.
    pub(super) fn spend(&mut self) -> bool {
        let left = self.0 > 0;
        self.0 = self.0.saturating_sub(1);
        left
    }
}

/// What the facts of one repository's items made: the records, each item's facts, and the
/// warnings for the stream, each set of facts left unread among them.
#[derive(Default)]
pub(super) struct Followed {
    pub(super) records: Vec<Record>,
    pub(super) facts: BTreeMap<u64, ItemFacts>,
    pub(super) confirmed_parents: BTreeSet<u64>,
    pub(super) warnings: Vec<Warning>,
    pub(super) unread: Vec<Unread>,
    pub(super) requests: Vec<RequestLine>,
    /// Whether a spent budget or an unanswered query left an item's facts unread, so its
    /// stream stopped short and the watch list keeps the item for a later run.
    pub(super) held: bool,
}

#[derive(Clone, Copy, Default)]
pub(super) struct ItemReads<'a> {
    pub(super) active: &'a [u64],
    pub(super) parents: &'a [u64],
    /// Whether `active` is every item to read. An event window names the watched items its
    /// deliveries concern itself ([`super::watch::Watch::follows`]); a REST window reads the
    /// whole watch list too.
    pub(super) event_only: bool,
    /// Whether the rest of the watch list, the tail, is read after `active`, in the same
    /// queries, as for an event window of a public repository the event store serves. The
    /// tail goes on from the watch list's resume point, and what the budget leaves of it, as
    /// of `active`, waits on the watch list for a later run. When `active` alone would fill
    /// every query the budget has left, the last one is the tail's, so no delivery starves the
    /// watch list; with one query left, the first item of `active` shares it.
    pub(super) watch_tail: bool,
}

/// The items one read asks GitHub about, in the order its queries ask for them.
struct ReadPlan {
    /// Each item whose facts the read reads, the watch list's tail included.
    active: BTreeSet<u64>,
    /// Every item the queries ask about, parents included, in order.
    asked: Vec<u64>,
}

impl ItemReads<'_> {
    /// The read's items, `queries` being how many fact queries the budget has left and `resume`
    /// the repository's point ([`FactsRun::points`]).
    fn plan(self, stream: &str, watch: &Watch, resume: Option<u64>, queries: u32) -> ReadPlan {
        let mut active: BTreeSet<_> = self
            .active
            .iter()
            .copied()
            .chain(watch.items(stream).filter(|_| !self.event_only))
            .collect();
        let mut asked: Vec<_> = active
            .iter()
            .copied()
            .chain(self.parents.iter().copied())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        prioritize_resume(&mut asked, resume);
        let tail: BTreeSet<u64> = watch
            .items(stream)
            .filter(|number| self.watch_tail && !asked.contains(number))
            .collect();
        if !tail.is_empty() {
            let mut rest: Vec<_> = tail.iter().copied().collect();
            prioritize_resume(&mut rest, resume);
            let first = usize::try_from(queries.saturating_sub(1))
                .map_or(usize::MAX, |queries| {
                    queries.saturating_mul(ITEMS_PER_QUERY)
                })
                .max(1);
            let later = asked.split_off(first.min(asked.len()));
            asked.extend(rest);
            asked.extend(later);
            active.extend(&tail);
        }
        // The item at the point goes first, before the deliveries' items, so the head reads, which
        // go in this order, read its head and its pages of check contexts first: each run reads at
        // least the item that waited longest, and the point goes round.
        let at = resume.and_then(|number| asked.iter().position(|item| *item == number));
        if let Some(front) = at.and_then(|at| asked.get_mut(..=at)) {
            front.rotate_right(1);
        }
        ReadPlan { active, asked }
    }
}

/// Reads the facts of `numbers`, then of each item the watch list holds for the repository
/// that `numbers` leaves out, [`ITEMS_PER_QUERY`] a query, and the head of each pull request
/// that waits on the person alone as code owner. Each query costs one unit of the run's
/// budget; an item the budget does not reach, or whose query GitHub did not answer, stays on
/// the watch list for the next fetch, with a warning. The repository's point moves to the first
/// item, from the point on, that the budget did not reach ([`Left::resume`]), a pull request
/// whose head query it did not send, or whose head got none of its later pages of check
/// contexts, among them; the next read asks for that item first. Each item read becomes a
/// review-request record when its request needs the person, and an assigned record while it is
/// open and assigned to the person; it stays on the watch list while a review is pending from
/// the person, and leaves it otherwise, as an item GitHub no longer has does. An item the read
/// leaves a fact of unread is marked for the next read ([`RunMarks::mark`]), unless no later
/// read can read it ([`readable`]). A marked item it reads in full keeps its mark and its watch
/// entry until a later run knows the read's window was stored ([`RunMarks::read_in_full`]).
pub(super) fn follow_items<C: GithubApi + ?Sized>(
    repo: &Repo,
    scheme: &str,
    reads: ItemReads<'_>,
    facts: &mut FactsRun<'_>,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Followed {
    let stream = stream_id(repo);
    let rule: &SourceRule = facts.rule;
    let people = &rule.people;
    let person = people.person();
    let mut gaps = BTreeMap::new();
    let resume = facts.points.get(&stream).copied();
    let ReadPlan { active, asked } = reads.plan(&stream, &facts.watch, resume, facts.budget.0);
    let mut left = Left::default();
    let mut followed = Followed::default();
    for chunk in asked.chunks(ITEMS_PER_QUERY) {
        let active_count = || {
            chunk
                .iter()
                .filter(|number| active.contains(number))
                .count()
        };
        if reader.globally_stopped() {
            hold_chunk(facts, &stream, chunk, &active);
            let count = active_count();
            if count > 0 {
                *gaps.entry(UnreadReason::RestThrottled).or_default() += count;
            }
            continue;
        }
        let items = reader
            .graphql_items(&items_query(repo, chunk), &mut facts.budget)
            .and_then(|answer| parse_items(&answer, chunk));
        let mut items = match items {
            Ok(items) => items,
            Err(error) => {
                hold_chunk(facts, &stream, chunk, &active);
                left.chunk(chunk, &active, error.is::<FactBudgetExhausted>());
                continue;
            }
        };
        record_metadata_parents(chunk, &mut items, &active, &mut followed.confirmed_parents);
        read_branch_rules(repo, &mut items, facts, reader, &mut followed);
        let wanted: Vec<_> = items
            .iter()
            .flatten()
            .filter(|item| needs_head(item, person))
            .map(|item| item.number)
            .collect();
        let mut heads = wanted_heads(
            reader,
            repo,
            &wanted,
            &mut facts.budget,
            &mut gaps,
            &mut left,
        );
        reread_uncomputed_merge_states(reader, repo, &mut heads, &mut facts.budget);
        for (number, item) in chunk.iter().zip(items) {
            if !active.contains(number) {
                continue;
            }
            let Some(mut item) = item else {
                facts.watch.forget(&stream, *number);
                facts.marks.unmark(&stream, *number);
                continue;
            };
            warn_hidden_reviewers(&mut followed, &stream, scheme, repo, &item);
            item.read_head = heads.remove(number);
            read_head_statuses(repo, &mut item, reader);
            let found = kind(&item, item.read_head.as_ref(), people);
            let reason = unread_reason(&item, &found);
            if let Some(reason) = reason {
                left.item(&item, reason);
                *gaps.entry(reason).or_default() += 1;
            }
            request_lines(&stream, &item, &found, &mut followed.requests);
            followed.records.extend(item_records(
                &item, &found, repo, scheme, person, window_end,
            ));
            let watching = watched(&item, person);
            let unread = watching
                && (left.held.contains(number)
                    || reason.is_some_and(|reason| readable(&item, reason, reader)));
            let finished = if unread {
                facts.marks.mark(&stream, *number);
                false
            } else {
                facts.marks.read_in_full(&stream, *number, watching)
            };
            if watching || finished {
                facts.watch.keep_read(&stream, &item);
            } else {
                facts.watch.forget(&stream, *number);
            }
            followed.facts.insert(*number, item);
        }
    }
    followed.held = !left.held.is_empty();
    left.resume(facts, &stream);
    fact_warnings(&mut followed, &stream, gaps, left.unread, left.unanswered);
    followed
}

// The parent shares the item query, but not readiness, watch or record generation.
fn record_metadata_parents(
    chunk: &[u64],
    items: &mut [Option<ItemFacts>],
    active: &BTreeSet<u64>,
    confirmed: &mut BTreeSet<u64>,
) {
    for (number, item) in chunk.iter().zip(items) {
        if !active.contains(number) && item.take().is_some() {
            confirmed.insert(*number);
        }
    }
}

/// Resume only orders the reads: fresh items below it are still read or kept for the next run.
fn prioritize_resume(asked: &mut [u64], resume: Option<u64>) {
    if let Some(number) = resume {
        let split = asked.partition_point(|candidate| *candidate < number);
        asked.rotate_left(split);
    }
}

fn hold_chunk(facts: &mut FactsRun<'_>, stream: &str, chunk: &[u64], active: &BTreeSet<u64>) {
    for number in chunk.iter().filter(|number| active.contains(number)) {
        facts.watch.keep(stream, *number);
        facts.marks.mark(stream, *number);
    }
}

/// The items one read left unread: each whose facts a spent budget or an unanswered query left
/// for a later run, among them each the spent budget did not reach (`unreached`), and how many
/// of them the budget left (`unread`) or GitHub did not answer (`unanswered`). The budget did
/// not reach an item when it sent no item query of it, no head query of it, or none of the
/// later pages of its head's check contexts.
#[derive(Default)]
struct Left {
    held: BTreeSet<u64>,
    unreached: Vec<u64>,
    unread: usize,
    unanswered: usize,
}

impl Left {
    /// Notes the items of `chunk` the read names, whose query was not answered, or was not
    /// sent because the budget was spent (`unreached`).
    fn chunk(&mut self, chunk: &[u64], active: &BTreeSet<u64>, unreached: bool) {
        let named: Vec<u64> = chunk
            .iter()
            .copied()
            .filter(|number| active.contains(number))
            .collect();
        if unreached {
            self.unread += named.len();
            self.unreached.extend(&named);
        } else {
            self.unanswered += named.len();
        }
        self.held.extend(named);
    }

    /// Notes `item`, whose facts the read left unread for `reason`: one the REST budget left is
    /// held, and one whose head got none of its later pages of check contexts before the
    /// GraphQL budget ran out is one the budget did not reach. The head the budget ran out in
    /// after one of its pages is not, so the next run begins after it, not at it again.
    fn item(&mut self, item: &ItemFacts, reason: UnreadReason) {
        match reason {
            UnreadReason::RestBudget => {
                self.held.insert(item.number);
            }
            UnreadReason::GraphqlBudget
                if item
                    .read_head
                    .as_ref()
                    .is_some_and(|head| head.context_pages == 0) =>
            {
                self.unreached.push(item.number);
            }
            _ => {}
        }
    }

    /// Moves `stream`'s point to the first item the budget did not reach, counting from the
    /// point round the repository's item numbers, or drops it when the budget reached every
    /// item; and notes the repository in the order the run read it ([`FactsRun::next_start`]).
    fn resume(&self, facts: &mut FactsRun<'_>, stream: &str) {
        let from = facts.points.get(stream).copied().unwrap_or(0);
        let first = self
            .unreached
            .iter()
            .copied()
            .min_by_key(|number| (*number < from, *number));
        match first {
            Some(number) => facts.points.insert(stream.to_owned(), number),
            None => facts.points.remove(stream),
        };
        facts.reached.push((stream.to_owned(), first.is_some()));
    }
}

/// The heads of the pull requests `wanted`, each of which waits on the person alone as code
/// owner, with each head the budget or GitHub left unread noted in `left`, or in `gaps` when
/// the run was stopped before it could ask. A head query the spent budget did not send leaves
/// each of `wanted` unreached.
fn wanted_heads<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    wanted: &[u64],
    budget: &mut FactsBudget,
    gaps: &mut BTreeMap<UnreadReason, usize>,
    left: &mut Left,
) -> BTreeMap<u64, HeadFacts> {
    if wanted.is_empty() {
        return BTreeMap::new();
    }
    if reader.globally_stopped() {
        *gaps.entry(UnreadReason::RestThrottled).or_default() += wanted.len();
        return BTreeMap::new();
    }
    match read_heads(reader, repo, wanted, budget) {
        Ok(Some(heads)) => {
            left.unanswered += wanted.len().saturating_sub(heads.len());
            left.held
                .extend(wanted.iter().filter(|number| !heads.contains_key(*number)));
            heads
        }
        Ok(None) => {
            left.unanswered += wanted.len();
            left.held.extend(wanted);
            BTreeMap::new()
        }
        Err(FactBudgetExhausted) => {
            left.unread += wanted.len();
            left.unreached.extend(wanted);
            left.held.extend(wanted);
            BTreeMap::new()
        }
    }
}

/// How long the run waits before it asks again for a merge state GitHub had not worked out.
pub(super) const MERGE_STATE_PAUSE: Duration = Duration::from_secs(3);

/// Asks once more for a head whose merge state GitHub answered `UNKNOWN`. The first question
/// starts GitHub working it out, so a moment later it usually answers.
/// The second read costs one fact query and is skipped when the budget cannot pay for it.
fn reread_uncomputed_merge_states<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    heads: &mut BTreeMap<u64, HeadFacts>,
    budget: &mut FactsBudget,
) {
    let uncomputed: Vec<u64> = heads
        .iter()
        .filter(|(_, head)| head.merge_state == Some(MergeState::NotComputed))
        .map(|(number, _)| *number)
        .collect();
    if uncomputed.is_empty() || budget.0 == 0 || reader.globally_stopped() {
        return;
    }
    reader.sleep(MERGE_STATE_PAUSE);
    for (number, head) in read_heads(reader, repo, &uncomputed, budget)
        .ok()
        .flatten()
        .unwrap_or_default()
    {
        heads.insert(number, head);
    }
}

/// Reads what `item`'s head still needs for its rules: the required statuses its checks do
/// not report. A token without the check permissions sees no check, so it can tell neither
/// those nor a head with no check at all.
fn read_head_statuses<C: GithubApi + ?Sized>(
    repo: &Repo,
    item: &mut ItemFacts,
    reader: &mut Reader<'_, C>,
) {
    let (Some(head), Some(rules)) = (&mut item.read_head, &item.rules) else {
        return;
    };
    if !(head.complete || head.no_checks) || head.unread.is_some() {
        return;
    }
    if head.complete {
        head.unread = read_required_statuses(repo, head, rules, reader).err();
    }
    if reader.api.readiness_limited(reader.installation) {
        head.unread.get_or_insert(Wait::RequiredStatuses);
    }
}

/// Whether a later read can read the facts `reason` names of `item`. It cannot when a list
/// longer than the one page its read asks for, which every read asks for the same page of, is
/// the item's one gap: the item query's lists or the branch's rules ([`Completeness::Cut`]),
/// or the head's latest reviews ([`HeadFacts::cut`]), with no reason of the head's own; nor
/// for the required statuses of a token ctx minted itself without the check permissions,
/// which no read of that token reads. A token from the secret is never taken for one without
/// them, so an item whose statuses GitHub refuses it stays marked.
fn readable<C: GithubApi + ?Sized>(
    item: &ItemFacts,
    reason: UnreadReason,
    reader: &Reader<'_, C>,
) -> bool {
    // A cut item gets no head read (`needs_head`), so its reason is its cut's own.
    let cut = item
        .read_head
        .as_ref()
        .map_or(matches!(item.completeness, Completeness::Cut(_)), |head| {
            head.cut && head.unread.is_none() && reason == UnreadReason::IncompleteFacts
        });
    !cut && (reason != UnreadReason::UnreadRequiredStatuses
        || !reader.api.readiness_limited(reader.installation))
}

fn unread_reason(item: &ItemFacts, found: &Kind) -> Option<UnreadReason> {
    if let Some(reason) = item.read_head.as_ref().and_then(|head| head.unread) {
        return reason.unread();
    }
    if let Completeness::Incomplete(reason) | Completeness::Cut(reason) = item.completeness {
        return reason.unread();
    }
    match found {
        Kind::UnreadFacts => Some(UnreadReason::IncompleteFacts),
        Kind::NoRequestEvent => Some(UnreadReason::NoRequestEvent),
        // A head the run did not read is counted where its query was spent or unanswered.
        Kind::Waiting {
            why: Wait::NoHeadFacts,
            ..
        } if item.read_head.is_none() => None,
        Kind::Waiting { why, .. } => why.unread(),
        _ => None,
    }
}

fn fact_warnings(
    followed: &mut Followed,
    stream: &str,
    mut gaps: BTreeMap<UnreadReason, usize>,
    unread: usize,
    unanswered: usize,
) {
    if unread > 0 {
        *gaps.entry(UnreadReason::GraphqlBudget).or_default() += unread;
    }
    if unanswered > 0 {
        *gaps.entry(UnreadReason::UnansweredQuery).or_default() += unanswered;
    }
    for (reason, count) in gaps {
        let detail = match reason {
            UnreadReason::GraphqlBudget => "; the run's GraphQL fact budget ran out",
            UnreadReason::UnansweredQuery => "; GitHub's GraphQL API did not answer the facts",
            _ => "",
        };
        let gap = Unread::new(Some(stream), reason, Some(count));
        followed.warnings.push(Warning::new(gap.warning(detail)));
        followed.unread.push(gap);
    }
}

fn warn_hidden_reviewers(
    followed: &mut Followed,
    stream: &str,
    scheme: &str,
    repo: &Repo,
    item: &ItemFacts,
) {
    let hidden = item
        .requests
        .iter()
        .filter(|request| request.reviewer == Reviewer::Hidden)
        .count();
    if hidden > 0 {
        followed.warnings.push(Warning::about(
            format!("{scheme}:{}/{}#{}", repo.owner, repo.name, item.number),
            format!(
                concat!(
                    "{}#{}: GitHub returned {} pending review request(s) with a hidden ",
                    "reviewer"
                ),
                stream, item.number, hidden
            ),
        ));
    }
}

/// Reads the rules of each code-owner request's base branch, once a run for each repository
/// and branch. A branch whose ruleset holds a gate the source does not read is warned of then,
/// with its facts-unread line, once however many requests wait on it.
fn read_branch_rules<C: GithubApi + ?Sized>(
    repo: &Repo,
    items: &mut [Option<ItemFacts>],
    facts: &mut FactsRun<'_>,
    reader: &mut Reader<'_, C>,
    followed: &mut Followed,
) {
    let stream = stream_id(repo);
    let person = facts.rule.people.person();
    for item in items.iter_mut().flatten().filter(|item| item.is_pull) {
        if !item
            .requests
            .iter()
            .any(|request| request.as_code_owner && request.reviewer.is_user(person))
        {
            continue;
        }
        let Some(base) = item.base.as_deref() else {
            continue;
        };
        let rules = match facts.rules.entry((stream.clone(), base.to_owned())) {
            Entry::Occupied(read) => read.into_mut(),
            Entry::Vacant(unread) => {
                let read = branch_rules(repo, base, reader);
                if let RulesRead::Known(rules) = &read {
                    warn_unread_gates(followed, &stream, base, &rules.unseen_gates);
                }
                unread.insert(read)
            }
        };
        match rules {
            RulesRead::Known(rules) => {
                let mut combined = rules.clone();
                if let Some(classic) = &item.rules {
                    combined.code_owner |= classic.code_owner;
                    combined.contexts.extend(classic.contexts.iter().cloned());
                    combined.contexts.sort();
                    combined.contexts.dedup();
                }
                item.rules = Some(combined);
            }
            RulesRead::Incomplete(reason) => {
                item.completeness = Completeness::Incomplete(*reason);
            }
            // A gap the item query left marks the item still.
            RulesRead::Cut if item.completeness == Completeness::Complete => {
                item.completeness = Completeness::Cut(Wait::BranchRules);
            }
            RulesRead::Unavailable | RulesRead::Cut => {}
        }
    }
}

/// Warns that `base`'s ruleset holds `gates`, rule types the source does not read, so no
/// request on it can be judged ready; the facts-unread line beside it makes the check report
/// the branch unknown. The branch and its rules are GitHub's names, which can name what the
/// deployment excludes, so only the job log carries them.
fn warn_unread_gates(followed: &mut Followed, stream: &str, base: &str, gates: &BTreeSet<String>) {
    if gates.is_empty() {
        return;
    }
    let gap = Unread::new(Some(stream), UnreadReason::UnreadGate, None);
    followed.warnings.push(
        Warning::new(gap.warning(
            "; a base branch has ruleset rule(s) the source does not read, which the job log names",
        ))
        .with_detail(gap.warning(&format!(
            "; branch {base} has ruleset rule(s) the source does not read: {}",
            gates.iter().map(String::as_str).collect::<Vec<_>>().join(",")
        ))),
    );
    followed.unread.push(gap);
}

fn branch_rules<C: GithubApi + ?Sized>(
    repo: &Repo,
    branch: &str,
    reader: &mut Reader<'_, C>,
) -> RulesRead {
    let url = format!(
        "{}/repos/{}/{}/rules/branches/{}?per_page=100",
        api_base(),
        repo.owner,
        repo.name,
        crate::api::client::percent_encode(branch)
    );
    // Only GitHub's `404` says the branch has no rules endpoint; a read that failed — refused,
    // a server error, no answer — leaves the rules unread, and the request waits for them.
    let page = match reader.page(&url, 0, true) {
        Ok(Ok(page)) => page,
        Ok(Err(stop)) => return RulesRead::Incomplete(Wait::from(stop)),
        Err(_) => return RulesRead::Incomplete(Wait::BranchRules),
    };
    if page.kind == PageKind::Missing {
        return RulesRead::Unavailable;
    }
    if page.kind != PageKind::Items {
        return RulesRead::Incomplete(Wait::BranchRules);
    }
    if page.next.is_some() {
        return RulesRead::Cut;
    }
    let parse = || -> Option<BranchRules> {
        let mut rules = BranchRules {
            code_owner: false,
            contexts: Vec::new(),
            required_approvals: Some(0),
            unjudged_reviews: false,
            merge_blockers: false,
            unseen_gates: BTreeSet::new(),
        };
        for rule in page.items {
            match rule.get("type").and_then(Value::as_str)? {
                "pull_request" => {
                    rules.code_owner |= rule
                        .pointer("/parameters/require_code_owner_review")
                        .and_then(Value::as_bool)?;
                    // Of several rulesets on one branch, GitHub requires the largest count; a
                    // rule that does not say leaves the count unknown.
                    let count = rule
                        .pointer("/parameters/required_approving_review_count")
                        .and_then(Value::as_u64)
                        .and_then(|count| u32::try_from(count).ok());
                    rules.required_approvals = rules
                        .required_approvals
                        .zip(count)
                        .map(|(required, count)| required.max(count));
                    rules.unjudged_reviews |= unjudged_reviews(&rule);
                }
                "required_status_checks" => {
                    for status in rule
                        .pointer("/parameters/required_status_checks")
                        .and_then(Value::as_array)?
                    {
                        rules
                            .contexts
                            .push(status.get("context").and_then(Value::as_str)?.to_owned());
                    }
                }
                kind if NON_WAITING_RULES.contains(&kind) => {
                    rules.merge_blockers |= MERGE_BLOCKING_RULES.contains(&kind);
                }
                // `workflows`, `code_scanning`, `code_quality`, `code_coverage`,
                // `required_deployments`, `license_compliance_scanning`, and any type this
                // build does not know: it may block the merge until a result exists.
                kind => {
                    rules.unseen_gates.insert(kind.to_owned());
                }
            }
        }
        Some(rules)
    };
    parse().map_or(RulesRead::Incomplete(Wait::BranchRules), RulesRead::Known)
}

/// Whether a `pull_request` rule requires reviews the source does not judge: approvals from
/// listed reviewers (`required_reviewers` with an entry whose `minimum_approvals` is above 0,
/// or not a number), or resolved review threads (`required_review_thread_resolution` anything
/// but `false`).
fn unjudged_reviews(rule: &Value) -> bool {
    let reviewers = rule
        .pointer("/parameters/required_reviewers")
        .is_some_and(|reviewers| {
            reviewers
                .as_array()
                .map_or(!reviewers.is_null(), |reviewers| {
                    reviewers.iter().any(|reviewer| {
                        reviewer.get("minimum_approvals").and_then(Value::as_u64) != Some(0)
                    })
                })
        });
    let threads = rule
        .pointer("/parameters/required_review_thread_resolution")
        .is_some_and(|resolution| resolution != &Value::Bool(false));
    reviewers || threads
}

/// The ruleset rule types besides `pull_request` and `required_status_checks` that never wait
/// on a result for a pull request's head: they restrict pushes, names, files or history, or
/// change how the merge happens.
const NON_WAITING_RULES: [&str; 17] = [
    "creation",
    "update",
    "deletion",
    "required_linear_history",
    "required_signatures",
    "non_fast_forward",
    "commit_message_pattern",
    "commit_author_email_pattern",
    "committer_email_pattern",
    "branch_name_pattern",
    "tag_name_pattern",
    "file_path_restriction",
    "max_file_path_length",
    "file_extension_restriction",
    "max_file_size",
    "merge_queue",
    "copilot_code_review",
];

/// The rule types among [`NON_WAITING_RULES`] that can keep a pull request's merge state
/// `BLOCKED` for a reason that is neither a review nor a check: a base branch moved on under
/// an `update` restriction, an unsigned commit, or a merge queue the change has not entered.
const MERGE_BLOCKING_RULES: [&str; 3] = ["update", "required_signatures", "merge_queue"];

/// The heads and merge states of the pull requests `numbers`, by number, or `None` when GitHub
/// did not answer.
fn read_heads<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    numbers: &[u64],
    budget: &mut FactsBudget,
) -> Result<Option<BTreeMap<u64, HeadFacts>>, FactBudgetExhausted> {
    let mut answer = match reader.graphql_fact(&heads_query(repo, numbers), budget) {
        Ok(answer) => answer,
        Err(error) if error.is::<FactBudgetExhausted>() => return Err(FactBudgetExhausted),
        Err(_) => return Ok(None),
    };
    let mut unread = BTreeMap::new();
    let mut pages = BTreeMap::new();
    for (index, number) in numbers.iter().enumerate() {
        let Some(node) = answer.pointer_mut(&format!("/data/repository/i{index}")) else {
            continue;
        };
        let read = pages.entry(*number).or_default();
        if let Err(reason) = read_contexts(node, reader, repo, *number, budget, read) {
            unread.insert(*number, reason);
        }
    }
    let Ok(found) = parse_heads(&answer, numbers) else {
        return Ok(None);
    };
    Ok(Some(
        numbers
            .iter()
            .zip(found)
            .filter_map(|(number, head)| {
                let mut head = head?;
                head.unread = unread.remove(number);
                head.context_pages = pages.remove(number).unwrap_or_default();
                Some((*number, head))
            })
            .collect(),
    ))
}

/// Reads the later pages of the check contexts of `node`, the head of pull request `number`,
/// into it, and counts each page it reads in `pages`.
fn read_contexts<C: GithubApi + ?Sized>(
    node: &mut Value,
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    number: u64,
    budget: &mut FactsBudget,
    pages: &mut usize,
) -> Result<(), Wait> {
    let mut seen = BTreeSet::new();
    while node
        .pointer(CONTEXTS_PATH)
        .and_then(|c| c.pointer("/pageInfo/hasNextPage"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        let cursor = node
            .pointer(CONTEXTS_PATH)
            .and_then(|c| c.pointer("/pageInfo/endCursor"))
            .and_then(Value::as_str)
            .filter(|cursor| !cursor.is_empty())
            .ok_or(Wait::IncompleteFacts)?
            .to_owned();
        if !seen.insert(cursor.clone()) {
            return Err(Wait::IncompleteFacts);
        }
        if reader.globally_stopped() {
            return Err(Wait::RestThrottled);
        }
        let page = reader
            .graphql_fact(&contexts_query(repo, number, &cursor), budget)
            .map_err(|error| {
                if error.is::<FactBudgetExhausted>() {
                    Wait::GraphqlBudget
                } else {
                    Wait::IncompleteFacts
                }
            })?;
        append_contexts(node, &page).map_err(|_| Wait::IncompleteFacts)?;
        *pages += 1;
    }
    Ok(())
}

fn read_required_statuses<C: GithubApi + ?Sized>(
    repo: &Repo,
    head: &mut HeadFacts,
    rules: &BranchRules,
    reader: &mut Reader<'_, C>,
) -> Result<(), Wait> {
    let missing: Vec<&String> = rules
        .contexts
        .iter()
        .filter(|name| !head.required.iter().any(|check| check.name == **name))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut url = Some(format!(
        "{}/repos/{}/{}/commits/{}/status?per_page=100",
        api_base(),
        repo.owner,
        repo.name,
        head.head
    ));
    let mut statuses = BTreeMap::new();
    let mut count = 0_u64;
    let mut expected = None;
    let mut seen = BTreeSet::new();
    while let Some(current) = url {
        if !seen.insert(current.clone()) {
            return Err(Wait::RequiredStatuses);
        }
        let page = reader
            .page(&current, 0, true)
            .map_err(|_| Wait::RequiredStatuses)?
            .map_err(Wait::from)?;
        if page.kind != PageKind::Items
            || !page.combined_status
            || page.total.is_none()
            || expected.is_some_and(|total| Some(total) != page.total)
        {
            return Err(Wait::RequiredStatuses);
        }
        expected = page.total;
        count += u64::try_from(page.items.len()).map_err(|_| Wait::RequiredStatuses)?;
        for status in page.items {
            let name = status
                .get("context")
                .and_then(Value::as_str)
                .ok_or(Wait::RequiredStatuses)?;
            let check = commit_status(&status, name)?;
            statuses.entry(name.to_owned()).or_insert(check);
        }
        url = page.next;
    }
    if expected != Some(count) {
        return Err(Wait::RequiredStatuses);
    }
    for name in missing {
        head.required
            .push(statuses.remove(name).unwrap_or_else(|| RequiredCheck {
                name: name.clone(),
                state: CheckState::Pending,
                completed: None,
            }));
    }
    Ok(())
}

fn commit_status(status: &Value, name: &str) -> Result<RequiredCheck, Wait> {
    let state = status
        .get("state")
        .and_then(Value::as_str)
        .and_then(CheckState::from_commit_status)
        .ok_or(Wait::RequiredStatuses)?;
    let completed = status
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    if state.completed() && completed.is_none() {
        return Err(Wait::RequiredStatuses);
    }
    Ok(RequiredCheck {
        name: name.to_owned(),
        state,
        completed,
    })
}

/// The records one item's facts make: its review request, when it needs the person, and its
/// newest assignment to the person.
fn item_records(
    item: &ItemFacts,
    found: &Kind,
    repo: &Repo,
    scheme: &str,
    person: &str,
    window_end: DateTime<Utc>,
) -> Vec<Record> {
    let assignment = item
        .assign_events
        .iter()
        .filter(|event| event.assignee.eq_ignore_ascii_case(person))
        .max_by_key(|event| event.at);
    [
        Some(review_request_built(
            item, found, repo, scheme, person, window_end,
        )),
        assignment.map(|event| assigned_built(item, event, repo, scheme, person, window_end)),
    ]
    .into_iter()
    .flatten()
    .filter_map(|built| match built {
        Built::Record(record) => Some(*record),
        Built::Held | Built::Skip => None,
    })
    .collect()
}

/// Puts what GitHub says of each pull request's review into the `raw` of the feed's own record
/// of it: whether it is a draft, its head, its review decision, and its pending requests.
pub(super) fn merge_facts(
    records: &mut [Record],
    repo: &Repo,
    scheme: &str,
    facts: &BTreeMap<u64, ItemFacts>,
) {
    for (number, item) in facts {
        let pointer = format!("{scheme}:{}/{}#{number}", repo.owner, repo.name);
        let Some(fields) = records
            .iter_mut()
            .find(|record| {
                record.pointer == pointer && record.label.as_deref() == Some("pull_request")
            })
            .and_then(|record| record.raw.as_object_mut())
        else {
            continue;
        };
        let added = raw::write(&PullFactsRaw {
            draft: item.draft,
            head: item.head.clone(),
            review_decision: item
                .review_decision
                .as_ref()
                .map(|decision| decision.as_str().to_owned()),
            classic_protection: item.classic_protection,
            review_requests: item
                .requests
                .iter()
                .map(super::pulls::PendingRequest::raw)
                .collect(),
        });
        if let Value::Object(added) = added {
            fields.extend(added);
        }
    }
}

/// The lines of each pending review request of an item whose facts were read: the person's,
/// with the verdict on it, and each team's, which never needs the person.
fn request_lines(stream: &str, item: &ItemFacts, found: &Kind, lines: &mut Vec<RequestLine>) {
    let name = format!("{stream}#{}", item.number);
    let person = match found {
        Kind::None => None,
        Kind::ByName(_) => Some((RequestVerdict::ByName, Why::ByName)),
        Kind::Ready { .. } => Some((RequestVerdict::Ready, Why::Ready)),
        Kind::UnreadFacts => Some((RequestVerdict::Waiting, Why::Waiting(Wait::IncompleteFacts))),
        Kind::Waiting {
            why: Wait::UnreadGate,
            ..
        } => Some((
            RequestVerdict::Waiting,
            Why::UnreadGate(Gates(
                item.rules
                    .iter()
                    .flat_map(|rules| rules.unseen_gates.iter().cloned())
                    .collect(),
            )),
        )),
        Kind::Waiting { why, .. } => Some((RequestVerdict::Waiting, Why::Waiting(*why))),
        Kind::NoRequestEvent => Some((RequestVerdict::Waiting, Why::NoRequestEvent)),
        Kind::NotEligible(_) => Some((RequestVerdict::NotEligible, Why::AgentRequest)),
    };
    if let Some((verdict, why)) = person {
        lines.push(RequestLine {
            item: name.clone(),
            to: RequestTo::Person,
            verdict,
            why,
            checks: item
                .read_head
                .as_ref()
                .into_iter()
                .flat_map(|head| &head.required)
                .filter(|check| check.state == CheckState::Pending)
                .map(|check| check.name.clone())
                .collect(),
        });
    }
    for request in &item.requests {
        if matches!(request.reviewer, Reviewer::Team(_)) {
            lines.push(RequestLine {
                item: name.clone(),
                to: RequestTo::Team,
                verdict: RequestVerdict::NotEligible,
                why: Why::Team,
                checks: Vec::new(),
            });
        }
    }
}
