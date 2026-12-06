//! GitHub repository collection and request governance.

use std::borrow::Cow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::api::github::{api_base, retry_after, Page, PageKind, Repo, Unauthorized};
use crate::exclude::Exclusion;
use crate::record::Record;

use super::cursor_state::{is_sha, rfc3339, FeedKey, Position, Reading};
use super::events::{Unread, UnreadReason};
use super::pulls::{
    append_contexts, contexts_query, heads_query, items_query, kind, needs_head, parse_heads,
    parse_items, watched, BranchRules, Completeness, HeadFacts, ItemFacts, Kind, RequiredCheck,
    Reviewer, Wait, CONTEXTS_PATH, ITEMS_PER_QUERY,
};
use super::records::{
    assigned_built, comment_built, comment_time, commit_built, commit_time, commits_url,
    compare_url, head_url, issue_built, issue_comments_url, issues_url, item_time,
    pull_review_comments_url, pull_reviews_url, review_built, review_comment_built,
    review_request_built, stream_id, Built, PAGE_SIZE,
};
use super::watch::Watch;
use super::{FetchRequest, GithubApi, SourceRule};

/// One stream's records, warnings, and the cursor that follows them.
pub(super) struct Collected {
    pub(super) records: Vec<Record>,
    pub(super) warnings: Vec<String>,
    /// The facts the stream's reads left unread, each one a warning too.
    pub(super) unread: Vec<Unread>,
    pub(super) held: usize,
    pub(super) cursor: String,
    /// Why the stream stopped before it read everything it planned, when it did.
    pub(super) stop: Option<Stop>,
}

impl Collected {
    /// A stream with nothing read yet, which `cursor` follows.
    pub(super) const fn new(cursor: String) -> Self {
        Self {
            records: Vec::new(),
            warnings: Vec::new(),
            unread: Vec::new(),
            held: 0,
            cursor,
            stop: None,
        }
    }

    /// Ends the read of `stream`: while its item facts cannot be read, it holds `held`, the
    /// cursor it was given; under the rule (`ruled`), a stream that stopped leaves unread the
    /// facts of every item it did not list, however many those are.
    fn finish(mut self, held: Option<&str>, ruled: bool, stream: &str) -> Self {
        if let Some(cursor) = held {
            cursor.clone_into(&mut self.cursor);
        }
        if let Some(stop) = self.stop.filter(|_| ruled) {
            self.unread
                .push(Unread::new(Some(stream), stop.into(), None));
        }
        self
    }
}

/// Reads one repository's stream. A part of it the deployment excludes whole — every issue
/// and pull request with their follow-ups (`github:<owner>/<repo>#…`), or every commit
/// (`github:<owner>/<repo>@…`) — is not read at all: the fetch would drop all of it, and a
/// repository whose agents commit thousands of times an hour would spend the run's budget on
/// it. Under the eligibility rule (`facts`) no commit is read either, since the rule drops
/// every one, and the facts of each issue listed are read ([`follow_items`]); while they
/// cannot be ([`Facts::Held`]), the stream holds the cursor it was given.
pub(super) fn collect_repo<C: GithubApi + ?Sized>(
    installation: u64,
    repo: &Repo,
    request: &FetchRequest,
    exclusion: &Exclusion,
    facts: &mut Facts<'_>,
    governor: &mut Governor,
    api: &C,
) -> Result<Collected> {
    let stream = stream_id(repo);
    let window_end = request.window_end;
    let input_cursor = request.cursors.get(&stream).map(String::as_str);
    let position = Position::read(input_cursor, window_end, request.backfill_hours)?;
    let base = api_base();
    let mut collected = Collected::new(rfc3339(window_end));
    let ruled = !matches!(facts, Facts::Off);
    let held = matches!(facts, Facts::Held).then(|| given_cursor(input_cursor, &position));
    let mut reader = Reader {
        api,
        installation,
        governor,
    };

    // Phase one: the issues feed carries both issues and pull requests, the oldest change first.
    // It stops early when the budget is no more than its open issues' own follow-ups will cost,
    // so a feed longer than the budget still leaves the run issues it can finish. GitHub pages
    // it by key (see `issues_url`), so following its next link skips nothing that changes
    // meanwhile.
    let reserve = |items: &[Value]| feed_reserve(items, &position);
    let (listed, feed_stop) = if exclusion.covers(&format!("{stream}#")) {
        (Vec::new(), None)
    } else {
        reader.drain(
            issues_url(&base, repo, &rfc3339(position.resume)),
            &reserve,
            Paging::Forward,
        )?
    };
    let issues = finishable(listed, &position, feed_stop.is_some());
    for item in &issues {
        push_built(&mut collected, issue_built(item, repo, window_end));
    }

    // Phase two: each issue's comments, reviews and review comments, one issue after another
    // in the order `finishable` gives, so a run that stops has finished a prefix of it. They
    // are read from where the stream is stored through: an issue the last run did not finish
    // can have comments anywhere after it.
    let mut finished = 0_usize;
    let mut stop = feed_stop;
    if matches!(feed_stop, None | Some(Stop::Truncated)) {
        for item in &issues {
            let halt = follow_issue(
                item,
                repo,
                position.stored,
                window_end,
                &mut reader,
                &mut collected,
            )?;
            if halt.is_some() {
                stop = halt;
                break;
            }
            finished += 1;
        }
    }
    // Under the eligibility rule, the facts of each issue listed, and of each the watch list
    // holds, become review-request and assigned records.
    if let Facts::Read(facts) = facts {
        let numbers: Vec<u64> = issues
            .iter()
            .filter_map(|item| item.get("number").and_then(Value::as_u64))
            .collect();
        let followed = follow_items(repo, &numbers, facts, window_end, &mut reader);
        merge_facts(&mut collected.records, &stream, &followed.facts);
        collected.records.extend(followed.records);
        collected.warnings.extend(followed.warnings);
        collected.unread.extend(followed.unread);
    }
    if let Some(stop) = stop {
        // The feed resumes after the last issue the run finished. An issue changed after the
        // window end is not in this window, so the position never passes one.
        let resume = issues
            .iter()
            .take(finished)
            .filter_map(feed_key)
            .rfind(|(time, _)| *time <= window_end)
            .map(|(time, number)| (time, Some(number)));
        let collected = stopped(
            collected,
            &position,
            resume,
            position.reading.clone(),
            input_cursor,
            stop,
            &stream,
        );
        return Ok(collected.finish(held.as_deref(), ruled, &stream));
    }

    // Phase three: the default branch's commits, once every issue is stored.
    let held_before_commits = collected.held;
    let commits = if exclusion.covers(&format!("{stream}@")) {
        Commits::default()
    } else {
        read_commits(&base, repo, &position, window_end, &mut reader)?
    };
    for item in &commits.items {
        push_built(&mut collected, commit_built(item, repo, window_end));
    }
    let collected = after_commits(
        collected,
        &position,
        commits,
        held_before_commits,
        input_cursor,
        &stream,
        window_end,
    );
    Ok(collected.finish(held.as_deref(), ruled, &stream))
}

/// What the run does about item facts under the eligibility rule.
pub(super) enum Facts<'a> {
    /// The rule is off: no fact is read and no watch list is kept.
    Off,
    /// The watch list cannot be read: no fact is read, the list stays as it is, and each
    /// stream read holds the cursor it was given, so the items it lists are listed again, and
    /// their facts read, once the list can be read.
    Held,
    Read(FactsRun<'a>),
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
/// the rule, the fact queries left, and the watch list.
pub(super) struct FactsRun<'a> {
    pub(super) rule: &'a SourceRule,
    pub(super) budget: FactsBudget,
    pub(super) watch: Watch,
    pub(super) first_unread: Option<(String, u64)>,
    pub(super) rules: BTreeMap<(String, String), RulesRead>,
}

pub(super) enum RulesRead {
    Known(BranchRules),
    Unavailable,
    Incomplete(Wait),
}

impl FactsRun<'_> {
    /// Saves the watch list for the next run, first forgetting each stream not in `streams`
    /// when the run knows every repository the app reads.
    pub(super) fn finish(mut self, streams: Option<&[String]>, dir: &Path) -> Result<()> {
        self.watch.set_resume(self.first_unread);
        if let Some(streams) = streams {
            self.watch.retain_streams(streams);
        }
        self.watch.save(dir)
    }
}

/// How many GraphQL fact queries the run may still send.
pub(super) struct FactsBudget(pub(super) u32);

impl FactsBudget {
    /// Spends one query, or answers `false` when none is left.
    fn spend(&mut self) -> bool {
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
    pub(super) warnings: Vec<String>,
    pub(super) unread: Vec<Unread>,
}

/// Reads the facts of `numbers`, then of each item the watch list holds for the repository
/// that `numbers` leaves out, [`ITEMS_PER_QUERY`] a query, and the head of each pull request
/// that waits on the person alone as code owner. Each query costs one unit of the run's
/// budget; an item the budget does not reach, or whose query GitHub did not answer, stays on
/// the watch list for the next fetch, with a warning. Each item read becomes a review-request
/// record when its request needs the person, and an assigned record while it is open and
/// assigned to the person; it stays on the watch list while a review is pending from the
/// person, and leaves it otherwise, as an item GitHub no longer has does.
pub(super) fn follow_items<C: GithubApi + ?Sized>(
    repo: &Repo,
    numbers: &[u64],
    facts: &mut FactsRun<'_>,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Followed {
    let installation = reader.installation;
    let api = reader.api;
    let stream = stream_id(repo);
    let rule: &SourceRule = facts.rule;
    let people = &rule.people;
    let person = people.person();
    let mut gaps = BTreeMap::new();
    let mut asked: Vec<u64> = numbers
        .iter()
        .copied()
        .chain(facts.watch.items(&stream))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    // The resume point only orders the reads: the run starts there and goes round, so an item
    // listed fresh below it is read too, or kept for the next run when the budget runs out.
    if let Some((resume_stream, number)) = facts.watch.resume() {
        if resume_stream == stream {
            let split = asked.partition_point(|candidate| *candidate < number);
            asked.rotate_left(split);
        }
    }
    let mut followed = Followed::default();
    let mut unread = 0_usize;
    let mut unanswered = 0_usize;
    for chunk in asked.chunks(ITEMS_PER_QUERY) {
        if !facts.budget.spend() {
            if let Some(number) = chunk.first() {
                facts
                    .first_unread
                    .get_or_insert_with(|| (stream.clone(), *number));
            }
            for number in chunk {
                facts.watch.keep(&stream, *number);
            }
            unread += chunk.len();
            continue;
        }
        let Ok(mut items) = api
            .graphql(installation, &items_query(repo, chunk))
            .and_then(|answer| parse_items(&answer, chunk))
        else {
            for number in chunk {
                facts.watch.keep(&stream, *number);
            }
            unanswered += chunk.len();
            continue;
        };
        read_branch_rules(repo, &mut items, facts, reader);
        let wanted: Vec<u64> = items
            .iter()
            .flatten()
            .filter(|item| needs_head(item, person))
            .map(|item| item.number)
            .collect();
        let mut heads = if wanted.is_empty() {
            BTreeMap::new()
        } else if !facts.budget.spend() {
            unread += wanted.len();
            BTreeMap::new()
        } else if let Some(heads) = read_heads(installation, repo, &wanted, api, &mut facts.budget)
        {
            unanswered += wanted.len().saturating_sub(heads.len());
            heads
        } else {
            unanswered += wanted.len();
            BTreeMap::new()
        };
        for (number, item) in chunk.iter().zip(items) {
            let Some(mut item) = item else {
                facts.watch.forget(&stream, *number);
                continue;
            };
            warn_hidden_reviewers(&mut followed, &stream, &item);
            item.read_head = heads.remove(number);
            read_head_statuses(repo, &mut item, reader);
            let found = kind(&item, item.read_head.as_ref(), people);
            if let Some(reason) = unread_reason(&item, &found) {
                *gaps.entry(reason).or_default() += 1;
            }
            log_requests(&stream, &item, &found);
            followed
                .records
                .extend(item_records(&item, &found, repo, person, window_end));
            if watched(&item, person) {
                facts.watch.keep(&stream, *number);
            } else {
                facts.watch.forget(&stream, *number);
            }
            followed.facts.insert(*number, item);
        }
    }
    fact_warnings(&mut followed, &stream, gaps, unread, unanswered);
    followed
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

fn unread_reason(item: &ItemFacts, found: &Kind) -> Option<UnreadReason> {
    if let Some(reason) = item.read_head.as_ref().and_then(|head| head.unread) {
        return reason.unread();
    }
    if let Completeness::Incomplete(reason) = item.completeness {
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
        followed.warnings.push(gap.warning(detail));
        followed.unread.push(gap);
    }
}

fn warn_hidden_reviewers(followed: &mut Followed, stream: &str, item: &ItemFacts) {
    let hidden = item
        .requests
        .iter()
        .filter(|request| request.reviewer == Reviewer::Hidden)
        .count();
    if hidden > 0 {
        followed.warnings.push(format!(
            "{stream}#{}: GitHub returned {hidden} pending review request(s) with a hidden reviewer",
            item.number
        ));
    }
}

fn read_branch_rules<C: GithubApi + ?Sized>(
    repo: &Repo,
    items: &mut [Option<ItemFacts>],
    facts: &mut FactsRun<'_>,
    reader: &mut Reader<'_, C>,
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
        let rules = facts
            .rules
            .entry((stream.clone(), base.to_owned()))
            .or_insert_with(|| branch_rules(repo, base, reader));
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
            RulesRead::Unavailable => {}
            RulesRead::Incomplete(reason) => {
                item.completeness = Completeness::Incomplete(*reason);
            }
        }
    }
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
        Ok(Err(stop)) => return RulesRead::Incomplete(rest_wait(stop)),
        Err(_) => return RulesRead::Incomplete(Wait::BranchRules),
    };
    if page.kind == PageKind::Missing {
        return RulesRead::Unavailable;
    }
    if page.kind != PageKind::Items || page.next.is_some() {
        return RulesRead::Incomplete(Wait::BranchRules);
    }
    let parse = || -> Option<BranchRules> {
        let mut rules = BranchRules {
            code_owner: false,
            contexts: Vec::new(),
        };
        for rule in page.items {
            match rule.get("type").and_then(Value::as_str)? {
                "pull_request" => {
                    rules.code_owner |= rule
                        .pointer("/parameters/require_code_owner_review")
                        .and_then(Value::as_bool)?;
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
                _ => {}
            }
        }
        Some(rules)
    };
    parse().map_or(RulesRead::Incomplete(Wait::BranchRules), RulesRead::Known)
}

/// The heads of the pull requests `numbers`, by number, or `None` when GitHub did not answer.
fn read_heads<C: GithubApi + ?Sized>(
    installation: u64,
    repo: &Repo,
    numbers: &[u64],
    api: &C,
    budget: &mut FactsBudget,
) -> Option<BTreeMap<u64, HeadFacts>> {
    let mut answer = api
        .graphql(installation, &heads_query(repo, numbers))
        .ok()?;
    let mut unread = BTreeMap::new();
    for (index, number) in numbers.iter().enumerate() {
        let Some(node) = answer.pointer_mut(&format!("/data/repository/i{index}")) else {
            continue;
        };
        if let Err(reason) = read_contexts(node, installation, repo, *number, api, budget) {
            unread.insert(*number, reason);
        }
    }
    let found = parse_heads(&answer, numbers).ok()?;
    Some(
        numbers
            .iter()
            .zip(found)
            .filter_map(|(number, head)| {
                let mut head = head?;
                head.unread = unread.remove(number);
                Some((*number, head))
            })
            .collect(),
    )
}

fn read_contexts<C: GithubApi + ?Sized>(
    node: &mut Value,
    installation: u64,
    repo: &Repo,
    number: u64,
    api: &C,
    budget: &mut FactsBudget,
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
        if !budget.spend() {
            return Err(Wait::GraphqlBudget);
        }
        let page = api
            .graphql(installation, &contexts_query(repo, number, &cursor))
            .map_err(|_| Wait::IncompleteFacts)?;
        append_contexts(node, &page).map_err(|_| Wait::IncompleteFacts)?;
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
            .map_err(rest_wait)?;
        if page.kind != PageKind::Items
            || page.status_state.is_none()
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
                status: "PENDING".to_owned(),
                conclusion: None,
                completed: None,
            }));
    }
    Ok(())
}

fn commit_status(status: &Value, name: &str) -> Result<RequiredCheck, Wait> {
    let (state, conclusion) = match status.get("state").and_then(Value::as_str) {
        Some("pending") => ("PENDING", None),
        Some("success") => ("COMPLETED", Some("SUCCESS")),
        Some("failure" | "error") => ("COMPLETED", Some("FAILURE")),
        _ => return Err(Wait::RequiredStatuses),
    };
    let completed = status
        .get("updated_at")
        .and_then(Value::as_str)
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    if state == "COMPLETED" && completed.is_none() {
        return Err(Wait::RequiredStatuses);
    }
    Ok(RequiredCheck {
        name: name.to_owned(),
        status: state.to_owned(),
        conclusion: conclusion.map(str::to_owned),
        completed,
    })
}

const fn rest_wait(stop: Stop) -> Wait {
    match stop {
        Stop::Budget | Stop::Truncated => Wait::RestBudget,
        Stop::RateLimit => Wait::RestRateLimit,
        Stop::Throttled => Wait::RestThrottled,
    }
}

/// The records one item's facts make: its review request, when it needs the person, and its
/// newest assignment to the person.
fn item_records(
    item: &ItemFacts,
    found: &Kind,
    repo: &Repo,
    person: &str,
    window_end: DateTime<Utc>,
) -> Vec<Record> {
    let assignment = item
        .assign_events
        .iter()
        .filter(|event| event.assignee.eq_ignore_ascii_case(person))
        .max_by_key(|event| event.at);
    [
        Some(review_request_built(item, found, repo, person, window_end)),
        assignment.map(|event| assigned_built(item, event, repo, person, window_end)),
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
fn merge_facts(records: &mut [Record], stream: &str, facts: &BTreeMap<u64, ItemFacts>) {
    for (number, item) in facts {
        let pointer = format!("{stream}#{number}");
        let Some(fields) = records
            .iter_mut()
            .find(|record| {
                record.pointer == pointer && record.label.as_deref() == Some("pull_request")
            })
            .and_then(|record| record.raw.as_object_mut())
        else {
            continue;
        };
        let requests: Vec<Value> = item
            .requests
            .iter()
            .map(super::pulls::PendingRequest::raw)
            .collect();
        fields.insert("draft".to_owned(), Value::Bool(item.draft));
        fields.insert("head".to_owned(), json!(item.head));
        fields.insert("review_decision".to_owned(), json!(item.review_decision));
        fields.insert(
            "classic_protection".to_owned(),
            json!(item.classic_protection),
        );
        fields.insert("review_requests".to_owned(), Value::Array(requests));
    }
}

/// Logs each pending review request of an item whose facts were read: the person's, with the
/// verdict on it, and each team's, which never needs the person.
fn log_requests(stream: &str, item: &ItemFacts, found: &Kind) {
    let name = format!("{stream}#{}", item.number);
    let person = match found {
        Kind::None => None,
        Kind::ByName(_) => Some((RequestVerdict::ByName, "by-name")),
        Kind::Ready { .. } => Some((RequestVerdict::Ready, "ready")),
        Kind::UnreadFacts => Some((RequestVerdict::Waiting, "incomplete-facts")),
        Kind::Waiting { why, .. } => Some((RequestVerdict::Waiting, why.name())),
        Kind::NoRequestEvent => Some((RequestVerdict::Waiting, "no-request-event")),
        Kind::NotEligible(_) => Some((RequestVerdict::NotEligible, "agent-request")),
    };
    if let Some((verdict, why)) = person {
        log_review_request(&RequestLine {
            item: Cow::Borrowed(&name),
            to: RequestTo::Person,
            verdict,
            why: Cow::Borrowed(why),
            checks: item
                .read_head
                .as_ref()
                .into_iter()
                .flat_map(|head| &head.required)
                .filter(|check| check.status == "PENDING")
                .map(|check| Cow::Borrowed(check.name.as_str()))
                .collect(),
        });
    }
    for request in &item.requests {
        if matches!(request.reviewer, Reviewer::Team(_)) {
            log_review_request(&RequestLine {
                item: Cow::Borrowed(&name),
                to: RequestTo::Team,
                verdict: RequestVerdict::NotEligible,
                why: Cow::Borrowed("team"),
                checks: Vec::new(),
            });
        }
    }
}

/// Whom a pending review request asks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestTo {
    Person,
    Team,
}

/// What became of a pending review request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequestVerdict {
    /// A record: a person asked the person by name.
    ByName,
    /// A record: a code-owner request on a change ready for the person's review.
    Ready,
    /// No record yet: the request may need the person later.
    Waiting,
    /// No record: the request never needs the person.
    NotEligible,
}

impl RequestTo {
    /// The name a log line spells it with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Team => "team",
        }
    }
}

impl RequestVerdict {
    /// The name a log line spells it with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ByName => "by-name",
            Self::Ready => "ready",
            Self::Waiting => "waiting",
            Self::NotEligible => "not-eligible",
        }
    }
}

/// What became of one pending review request, as the source logs it to standard error
/// ([`log_review_request`]) and `ctx eligible --check` reads it back: the item
/// (`github:<owner>/<repo>#<n>`), whom the review is asked of, the verdict and its reason. It
/// never names a person, a team, a title or any text.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct RequestLine<'a> {
    pub item: Cow<'a, str>,
    pub to: RequestTo,
    pub verdict: RequestVerdict,
    pub why: Cow<'a, str>,
    #[serde(default)]
    pub checks: Vec<Cow<'a, str>>,
}

#[cfg(test)]
thread_local! {
    /// The review-request lines this test thread wrote, beside standard error.
    pub(super) static LOGGED_REQUESTS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Logs `line` to standard error as one JSON object, `{"event":"review-request", …}` and then
/// its fields. It is the record of the requests the source does not store.
pub(super) fn log_review_request(line: &RequestLine<'_>) {
    // Named in full, so a field added to the line is a field this has to write.
    let RequestLine {
        item,
        to,
        verdict,
        why,
        checks,
    } = line;
    let mut line = json!({
        "event": "review-request",
        "item": item,
        "to": to,
        "verdict": verdict,
        "why": why,
    });
    if !checks.is_empty() {
        if let Some(fields) = line.as_object_mut() {
            fields.insert("checks".to_owned(), json!(checks));
        }
    }
    let line = line.to_string();
    eprintln!("{line}");
    #[cfg(test)]
    LOGGED_REQUESTS.with(|logged| logged.borrow_mut().push(line));
}

/// Ends a stream once its commits are read, or the run stopped in them.
fn after_commits(
    mut collected: Collected,
    position: &Position,
    commits: Commits,
    held_before_commits: usize,
    input_cursor: Option<&str>,
    stream: &str,
    window_end: DateTime<Utc>,
) -> Collected {
    collected.warnings.extend(commits.warning);
    if let Some(stop) = commits.stop {
        // Every issue changed by the window end is stored, so the feed resumes there. The
        // commits go on from the page `reading` names, or are read again from the head the
        // stream holds when the run read no page of them.
        let resume = Some((window_end, None));
        return stopped(
            collected,
            position,
            resume,
            commits.reading,
            input_cursor,
            stop,
            stream,
        );
    }
    // A commit dated after the window end is held, and its head is not taken as stored, so the
    // next run compares from the head before it and reads it again.
    let head = if collected.held > held_before_commits {
        position.head.clone()
    } else {
        commits.head
    };
    if collected.held > 0 {
        collected.warnings.push(format!(
            "{} item(s) in {stream} changed after the window ended; the next fetch carries them",
            collected.held
        ));
    }
    collected.cursor = Position {
        resume: window_end,
        after: None,
        stored: window_end,
        head,
        reading: None,
    }
    .cursor();
    collected
}

fn feed_key(item: &Value) -> Option<FeedKey> {
    let number = item.get("number").and_then(Value::as_u64)?;
    Some((item_time(item, "updated_at")?, number))
}

/// What the issues listed so far still cost in follow-ups, counting only those the run may
/// finish, and nothing while those all share one second.
///
/// The feed stops listing once the budget left is no more than this. While every open issue
/// listed changed in the same second, that second may go on in the next page, and the run
/// could finish none of it (see `finishable`), so the feed lists on until a later second or
/// the end of the listing appears.
fn feed_reserve(items: &[Value], position: &Position) -> u32 {
    let open: Vec<(FeedKey, &Value)> = items
        .iter()
        .filter_map(|item| feed_key(item).map(|key| (key, item)))
        .filter(|(key, _)| position.open(*key))
        .collect();
    let first = open.iter().map(|((time, _), _)| *time).min();
    let last = open.iter().map(|((time, _), _)| *time).max();
    if first == last {
        return 0;
    }
    follow_up_cost(open.into_iter().map(|(_, item)| item))
}

/// The listed issues this run may finish, in the order it finishes them.
///
/// It drops the issues an earlier run finished (up to the cursor's position) and, when the
/// listing stopped early, the issues of the last second it reached, which may go on in a page
/// not read. The rest is ordered by `updated_at` and then by number, the order a position names,
/// so a run that stops can say exactly which issues it finished. GitHub's own order within a
/// second is not documented (on 2026-10-28 it was by descending id), and nothing here relies on
/// it: every issue of a second the run finishes from is listed before the run sorts them.
fn finishable(listed: Vec<Value>, position: &Position, cut_short: bool) -> Vec<Value> {
    let mut open: Vec<(FeedKey, Value)> = listed
        .into_iter()
        .filter_map(|item| feed_key(&item).map(|key| (key, item)))
        .filter(|(key, _)| position.open(*key))
        .collect();
    if cut_short {
        if let Some(last) = open.iter().map(|((time, _), _)| *time).max() {
            open.retain(|((time, _), _)| *time < last);
        }
    }
    open.sort_by_key(|(key, _)| *key);
    open.into_iter().map(|(_, item)| item).collect()
}

/// Ends a stream that stopped. It keeps what it fetched, and its cursor names where the feed
/// resumes, with the time the stream is stored through, the head it holds and the commit
/// listing it is part way through, when that moves the stream on; otherwise it holds the
/// cursor the run was given.
fn stopped(
    mut collected: Collected,
    position: &Position,
    resume: Option<(DateTime<Utc>, Option<u64>)>,
    reading: Option<Reading>,
    input_cursor: Option<&str>,
    stop: Stop,
    stream: &str,
) -> Collected {
    let next = resume
        .map(|(time, after)| Position {
            resume: time,
            after,
            stored: position.stored,
            head: position.head.clone(),
            reading,
        })
        .filter(|next| {
            (next.resume, next.after) > (position.resume, position.after)
                || next.reading != position.reading
        });
    if let Some(next) = next {
        collected.cursor = next.cursor();
        collected
            .warnings
            .push(stop.warning(stream, Some(&next.describe())));
    } else {
        collected.cursor = given_cursor(input_cursor, position);
        collected.warnings.push(stop.warning(stream, None));
    }
    collected.stop = Some(stop);
    collected
}

/// The cursor a stream holds: the one the run was given, or for a stream read the first time,
/// the time it reads from.
fn given_cursor(input_cursor: Option<&str>, position: &Position) -> String {
    input_cursor.map_or_else(|| rfc3339(position.stored), str::to_owned)
}

/// What the commits phase read: the commits, the head they belong to, why it stopped, where
/// the next run goes on in a listing it stopped in, and what the stream's owner should know
/// about it.
#[derive(Default)]
struct Commits {
    items: Vec<Value>,
    head: Option<String>,
    stop: Option<Stop>,
    reading: Option<Reading>,
    warning: Option<String>,
}

/// Reads the default branch's commits the stream does not hold yet.
///
/// It reads the branch head first (`commits?sha=<branch>&per_page=1`, whose first item is the
/// head: probed 2026-10-28 on `cli/cli`, it matched `branches/trunk`), and every later request
/// names that commit rather than the branch. One commit's history cannot change, so a push or a
/// force push while the run reads moves nothing under it, and no page can skip a commit.
///
/// When the cursor names the head the last run stored, a different head is read as
/// `compare/<stored head>...<head>`: every commit the branch has now that the stored head's
/// history lacks, oldest first, whatever its date. That is how a force push is caught and
/// re-read: the stored head is then no longer an ancestor, GitHub answers `status: diverged`,
/// and the comparison lists the new history from the merge base, including rewritten commits
/// dated before the stored time, which a listing by time would never reach. It also catches
/// commits that arrive with an older date, such as a merged pull request's own commits. A
/// comparison is paged by page number (probed 2026-10-28: `compare/9be5608…93d24ce?per_page=2`
/// answered `rel="next"` and `rel="last"`, oldest commit first) over two fixed commits, so
/// following its next link skips nothing. GitHub may still list fewer commits than the
/// answer's `total_commits` (`PyGithub` documents a cap of 10,000 for a paged comparison), and
/// then the rest is read as the head's history since the stored time (see `short_comparison`).
///
/// With no stored head — a first read, or a cursor an earlier build wrote — or when GitHub
/// cannot compare (`404`: the two share no history, or the stored head is gone), it lists the
/// head's history since the stored time (`read_history`). A comparison whose diff GitHub cannot
/// generate (`422`) is read the same way, with a warning (see `read_without_comparison`).
///
/// A listing longer than the run's budget goes on in the next run. The cursor names the
/// listing and how many pages of it the run read (`reading`), and the next run reads the same
/// listing over the same commits from the page after, rather than the new head's from its top:
/// listed from a moving head, the first pages would hold the same commits run after run, and a
/// backlog longer than one run's budget would never be read past them. When the listing ends,
/// its target is stored as the head, and the next run compares that with the branch's head.
fn read_commits<C: GithubApi + ?Sized>(
    base: &str,
    repo: &Repo,
    position: &Position,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<Commits> {
    if let Some(reading) = &position.reading {
        let resumed = if reading.comparison {
            read_comparison(base, repo, position, reading, window_end, reader)?
        } else {
            read_history(base, repo, position, reading, window_end, reader)?
        };
        if let Some(commits) = resumed {
            return Ok(commits);
        }
    }
    let opening = match reader.page(&head_url(base, repo), 0, false)? {
        Ok(page) => page,
        Err(stop) => {
            return Ok(Commits {
                stop: Some(stop),
                ..Commits::default()
            })
        }
    };
    let Some(head) = opening
        .items
        .first()
        .and_then(|item| item.get("sha"))
        .and_then(Value::as_str)
        .map(str::to_owned)
    else {
        // An empty repository (`409`) or an empty branch has no commit to read.
        return Ok(Commits::default());
    };
    if !is_sha(&head) {
        bail!("GitHub named {head} as the head of {}", repo.default_branch);
    }
    if position.head.as_deref() == Some(head.as_str()) {
        return Ok(Commits {
            head: Some(head),
            ..Commits::default()
        });
    }
    if position.head.is_some() {
        let from = Reading {
            target: head.clone(),
            pages: 0,
            comparison: true,
        };
        if let Some(commits) = read_comparison(base, repo, position, &from, window_end, reader)? {
            return Ok(commits);
        }
    }
    let from = Reading {
        target: head,
        pages: 0,
        comparison: false,
    };
    read_history(base, repo, position, &from, window_end, reader)?.with_context(|| {
        format!(
            "GitHub has no history for {}, which it just named as the head of {}",
            from.target, repo.default_branch
        )
    })
}

/// How many of `pages`, from the first, hold no commit dated after the window end: such a
/// commit is held for a later window, so a stopped listing reads its page again.
fn clean_pages(pages: &[Vec<Value>], window_end: DateTime<Utc>) -> u32 {
    let clean = pages
        .iter()
        .take_while(|page| {
            !page
                .iter()
                .any(|item| commit_time(item).is_some_and(|time| time > window_end))
        })
        .count();
    u32::try_from(clean).unwrap_or(u32::MAX)
}

/// Reads `from.target`'s history since the stored time, newest first, from the page after
/// `from.pages`, or `None` when GitHub no longer has that commit (`404`).
///
/// A run the budget stops names the pages it read in `reading`, up to the first page that held
/// a commit dated after the window end. A run that reads to the end stores the target as the
/// head.
fn read_history<C: GithubApi + ?Sized>(
    base: &str,
    repo: &Repo,
    position: &Position,
    from: &Reading,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<Option<Commits>> {
    let url = commits_url(base, repo, &from.target, &rfc3339(position.stored));
    let listing = reader.numbered(&url, from.pages + 1)?;
    if listing.missing {
        return Ok(None);
    }
    let reading = listing.stop.map(|_| Reading {
        target: from.target.clone(),
        pages: from.pages + clean_pages(&listing.pages, window_end),
        comparison: false,
    });
    Ok(Some(Commits {
        items: listing.pages.into_iter().flatten().collect(),
        head: Some(from.target.clone()),
        stop: listing.stop,
        reading,
        warning: None,
    }))
}

/// Reads the comparison of the stored head with `from.target`, oldest first, from the page
/// after `from.pages`, or `None` when there is no stored head or GitHub cannot compare the two
/// (`404`). A run the budget stops names the pages it read, as `read_history` does. A
/// comparison GitHub lists fewer commits of than its `total_commits` ends in
/// `short_comparison`, and one whose diff GitHub cannot generate in
/// `read_without_comparison`; the pages earlier runs read were full ones.
fn read_comparison<C: GithubApi + ?Sized>(
    base: &str,
    repo: &Repo,
    position: &Position,
    from: &Reading,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<Option<Commits>> {
    let Some(stored) = position.head.as_deref() else {
        return Ok(None);
    };
    let listing = reader.numbered(
        &compare_url(base, repo, stored, &from.target),
        from.pages + 1,
    )?;
    if listing.missing {
        return Ok(None);
    }
    if listing.diff_unavailable {
        return read_without_comparison(base, repo, position, &from.target, window_end, reader);
    }
    let pages = from.pages + clean_pages(&listing.pages, window_end);
    let total = listing.total;
    let stop = listing.stop;
    let items: Vec<Value> = listing.pages.into_iter().flatten().collect();
    if stop.is_some() {
        return Ok(Some(Commits {
            items,
            head: Some(from.target.clone()),
            stop,
            reading: Some(Reading {
                target: from.target.clone(),
                pages,
                comparison: true,
            }),
            warning: None,
        }));
    }
    let earlier = u64::from(from.pages).saturating_mul(PAGE_SIZE);
    let listed = earlier.saturating_add(u64::try_from(items.len()).unwrap_or(u64::MAX));
    if let Some(total) = total.filter(|total| *total > listed) {
        let since = reader.numbered(
            &commits_url(base, repo, &from.target, &rfc3339(position.stored)),
            1,
        )?;
        return Ok(Some(short_comparison(
            Comparison {
                listed: items,
                earlier,
                total,
                head: from.target.clone(),
            },
            since,
            position,
            repo,
        )));
    }
    Ok(Some(Commits {
        items,
        head: Some(from.target.clone()),
        ..Commits::default()
    }))
}

/// Reads `target`'s history since the stored time, as `read_history` does, for a comparison
/// whose diff GitHub cannot generate. GitHub then lists none of the comparison's commits, on any
/// page, and answers the same way on every later request; a comparison from a later head is only
/// larger. So comparing again would hold the stream on the stored head, failing, run after run,
/// while its issues and pull requests wait behind it too. The listing by time cannot reach a
/// commit of that range dated at or before the stored time, such as one of a branch merged in,
/// or a merge pushed after it was made. The stream stores `target` all the same, and a warning
/// names the range it could not compare.
fn read_without_comparison<C: GithubApi + ?Sized>(
    base: &str,
    repo: &Repo,
    position: &Position,
    target: &str,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<Option<Commits>> {
    let from = Reading {
        target: target.to_owned(),
        pages: 0,
        comparison: false,
    };
    let Some(mut commits) = read_history(base, repo, position, &from, window_end, reader)? else {
        return Ok(None);
    };
    commits.warning = Some(format!(
        "{}: GitHub could not generate the comparison of {} with {target} (its diff is too large), so the stream read {target}'s history since {} instead: a commit of that range dated at or before then, such as one of a merged branch, is not read",
        stream_id(repo),
        position.head.as_deref().unwrap_or("the stored head"),
        rfc3339(position.stored)
    ));
    Ok(Some(commits))
}

/// A comparison that listed fewer commits than its `total_commits`: what this run listed, and
/// how many earlier runs listed.
struct Comparison {
    listed: Vec<Value>,
    earlier: u64,
    total: u64,
    head: String,
}

/// Ends a comparison GitHub cut short, with `since`, the head's history since the stored time.
///
/// The comparison's commits are the ones the head has that the stored head lacks. Each commit
/// of `since` dated after the stored time is one of them: the stored head's history holds no
/// commit dated after the stored time, because a run that read one held it and kept the head
/// before it. So when the commits the comparison listed and those of `since` add up to its
/// `total_commits`, every commit is read and the head is stored. Otherwise some commit the
/// comparison left out is dated at or before the stored time, where `since` does not reach,
/// and the stream keeps the head it was given, with a warning: the next run compares from it
/// again rather than from a head past commits never read. That holds until GitHub lists the
/// whole comparison; each run still stores every commit it reads. A `since` listing the budget
/// stops is read again by the next run, from the comparison: a resumed history listing could
/// end without the commits the comparison left out and store a head past them.
fn short_comparison(
    comparison: Comparison,
    since: Numbered,
    position: &Position,
    repo: &Repo,
) -> Commits {
    let Comparison {
        listed,
        earlier,
        total,
        head,
    } = comparison;
    let compared = earlier.saturating_add(u64::try_from(listed.len()).unwrap_or(u64::MAX));
    let mut seen: BTreeSet<String> = listed
        .iter()
        .filter_map(|item| item.get("sha").and_then(Value::as_str).map(str::to_owned))
        .collect();
    let mut covered = compared;
    let mut items = listed;
    let stop = since.stop;
    for item in since.pages.into_iter().flatten() {
        let Some(sha) = item.get("sha").and_then(Value::as_str) else {
            continue;
        };
        if !seen.insert(sha.to_owned()) {
            continue;
        }
        if commit_time(&item).is_some_and(|time| time > position.stored) {
            covered = covered.saturating_add(1);
        }
        items.push(item);
    }
    if stop.is_some() || covered >= total {
        return Commits {
            items,
            head: Some(head),
            stop,
            reading: None,
            warning: None,
        };
    }
    let stored_head = position.head.as_deref().unwrap_or("the stored head");
    Commits {
        items,
        head: position.head.clone(),
        stop: None,
        reading: None,
        warning: Some(format!(
            "{}: GitHub listed {compared} of the {total} commits between {stored_head} and {head}, and those left out are older than {}, so the stream keeps {stored_head} and the next fetch compares from it again",
            stream_id(repo),
            rfc3339(position.stored)
        )),
    }
}

/// What one stream reads GitHub with: the client and installation, and the run's governor.
pub(super) struct Reader<'r, C: ?Sized> {
    api: &'r C,
    installation: u64,
    governor: &'r mut Governor,
}

impl<'r, C: GithubApi + ?Sized> Reader<'r, C> {
    pub(super) const fn new(api: &'r C, installation: u64, governor: &'r mut Governor) -> Self {
        Self {
            api,
            installation,
            governor,
        }
    }

    fn drain(
        &mut self,
        first: String,
        reserve: &dyn Fn(&[Value]) -> u32,
        paging: Paging,
    ) -> Result<(Vec<Value>, Option<Stop>)> {
        match paging {
            Paging::Forward => self.forward(first, reserve),
            Paging::Backward => self.backward(first),
        }
    }

    /// Follows `Link: rel="next"` from `first`. Before each page it stops when the budget left
    /// is no more than `reserve` says the items gathered so far still need.
    fn forward(
        &mut self,
        first: String,
        reserve: &dyn Fn(&[Value]) -> u32,
    ) -> Result<(Vec<Value>, Option<Stop>)> {
        let mut items = Vec::new();
        let mut url = Some(first);
        while let Some(current) = url {
            let page = match self.page(&current, reserve(&items), false)? {
                Ok(page) => page,
                Err(stop) => return Ok((items, Some(stop))),
            };
            items.extend(page.items);
            url = page.next;
        }
        Ok((items, None))
    }

    /// Reads a listing in ascending id order that GitHub pages by page number: page 1, which
    /// names the last page, then the last page down to page 2, then page 1 again.
    ///
    /// The listing must hold every item, not only those a filter such as `since` keeps: an edit
    /// can bring an item into a filtered listing at its id's place, which moves every later item
    /// one place on, so the last item of a page not yet read moves onto a page already read.
    /// Unfiltered, an edit moves no item, and a new item lands at the end. A deletion moves every
    /// later item one place back, so the first item of a page not yet read can move onto a page
    /// already read. Read from the last page down, an item can only move to a page that is read
    /// after it moved: an item on page `p` or earlier when page `p` is read is on a page before
    /// `p` unless it is read then, and so on down to page 1, which is read last. Every item that
    /// was there when page 1 was first read is therefore read. One created since was created
    /// after the run began, so after its window end, and the next run, which lists from the time
    /// it stores, reads it. Each item comes back once, the copy changed last, in id order.
    fn backward(&mut self, first: String) -> Result<(Vec<Value>, Option<Stop>)> {
        let opening = match self.page(&first, 0, false)? {
            Ok(page) => page,
            Err(stop) => return Ok((Vec::new(), Some(stop))),
        };
        let mut items = opening.items;
        if opening.next.is_none() {
            return Ok((items, None));
        }
        let last = opening.last.with_context(|| {
            format!("GitHub named a next page of {first} but no last page, so the listing cannot be read from its end")
        })?;
        let count = page_number(&last).with_context(|| {
            format!("GitHub's last page of {first} names no page number: {last}")
        })?;
        let mut urls: Vec<String> = (2..=count)
            .rev()
            .map(|number| with_page(&last, number))
            .collect();
        urls.push(first);
        for url in urls {
            match self.page(&url, 0, false)? {
                Ok(page) => items.extend(page.items),
                Err(stop) => return Ok((unique_by_id(items), Some(stop))),
            }
        }
        Ok((unique_by_id(items), None))
    }

    /// Reads a listing GitHub pages by number, `url`'s pages from `from` on, each page's items
    /// apart. It follows `Link: rel="next"` to the end, or until the run must stop; a `404`
    /// ends it as missing, and a comparison whose diff GitHub cannot generate as that.
    fn numbered(&mut self, url: &str, from: u32) -> Result<Numbered> {
        let mut numbered = Numbered::default();
        let mut next = Some(at_page(url, from));
        while let Some(current) = next {
            match self.page(&current, 0, true)? {
                Err(stop) => {
                    numbered.stop = Some(stop);
                    break;
                }
                Ok(page) if page.kind == PageKind::Missing => {
                    numbered.missing = true;
                    break;
                }
                Ok(page) if page.kind == PageKind::DiffUnavailable => {
                    numbered.diff_unavailable = true;
                    break;
                }
                Ok(page) => {
                    numbered.total = numbered.total.or(page.total);
                    numbered.pages.push(page.items);
                    next = page.next;
                }
            }
        }
        Ok(numbered)
    }

    /// Reads one page, unless the run must stop first: the budget or the rate limit is spent,
    /// or the budget left is no more than `needed`. A page GitHub refused stops the listing. A
    /// `404`, and a comparison whose diff GitHub cannot generate, is an error unless
    /// `missing_ok`, when the caller gets that page.
    ///
    /// Each try is charged to the budget before it is sent, answered or not, since GitHub may
    /// have counted it. A try that got no answer is sent again ([`retry_after`]) while the
    /// budget has a request left; when it has none, the read fails with that try's error. A try
    /// GitHub refused with a token from the token secret ([`Unauthorized`]) is sent once more,
    /// after the secret is read again, on the same terms.
    fn page(&mut self, url: &str, needed: u32, missing_ok: bool) -> Result<Result<Page, Stop>> {
        if let Some(stop) = self.governor.blocked(self.installation) {
            return Ok(Err(stop));
        }
        if needed > 0 && self.governor.budget <= needed {
            return Ok(Err(Stop::Truncated));
        }
        let mut attempt = 1;
        let mut read_again = false;
        let page = loop {
            self.governor.charge();
            match self.api.get(self.installation, url) {
                Ok(page) => break page,
                Err(error) if self.governor.budget == 0 => return Err(error),
                Err(error) if !read_again && error.downcast_ref::<Unauthorized>().is_some() => {
                    self.api
                        .read_tokens_again()
                        .with_context(|| format!("{error:#}"))?;
                    read_again = true;
                    continue;
                }
                Err(error) if read_again && error.downcast_ref::<Unauthorized>().is_some() => {
                    return Err(error.context(
                        "GitHub refused the newest token too, after the token secret was read again",
                    ));
                }
                Err(error) => retry_after(error, attempt)?,
            }
            attempt += 1;
        };
        self.governor.observe(self.installation, &page);
        match page.kind {
            // GitHub refused the pace, so the rest of this listing waits for the next fetch.
            PageKind::Throttled => Ok(Err(Stop::Throttled)),
            PageKind::Missing if !missing_ok => {
                bail!("GitHub answered 404 Not Found, to GET {url}")
            }
            PageKind::DiffUnavailable if !missing_ok => {
                bail!("GitHub answered 422, it cannot generate the comparison's diff, to GET {url}")
            }
            PageKind::Items | PageKind::Missing | PageKind::DiffUnavailable => Ok(Ok(page)),
        }
    }
}

/// How a listing's pages are followed, which decides whether an item can slip between two
/// page requests while GitHub changes the listing.
#[derive(Clone, Copy)]
pub(super) enum Paging {
    /// Follow `Link: rel="next"`: right for a listing that GitHub pages by key, or that only
    /// grows at its end or moves items to later pages.
    Forward,
    /// Read the last page first, down to page 1 ([`Reader::backward`]): right for a listing in
    /// ascending id order, paged by page number, from which an item can be deleted.
    Backward,
}

/// The `page` number a listing URL names.
fn page_number(url: &str) -> Option<u32> {
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .find_map(|param| param.strip_prefix("page="))?
        .parse()
        .ok()
}

/// What [`Reader::numbered`] read: each page's items, in page order, and why it ended early.
#[derive(Default)]
struct Numbered {
    pages: Vec<Vec<Value>>,
    /// A comparison's `total_commits`, from the first page read.
    total: Option<u64>,
    stop: Option<Stop>,
    /// GitHub answered `404`: the commit the listing names is gone.
    missing: bool,
    /// GitHub answered `422`: it cannot generate the comparison's diff, so it lists none of the
    /// comparison's commits.
    diff_unavailable: bool,
}

/// `url` asking for page `number`: its own `page` set to it, or one added. Page 1 is `url` as
/// it is, the way the first request of a listing names it.
fn at_page(url: &str, number: u32) -> String {
    if number <= 1 {
        return url.to_owned();
    }
    if page_number(url).is_some() {
        return with_page(url, number);
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}page={number}")
}

/// `url` with its `page` number set to `number`.
fn with_page(url: &str, number: u32) -> String {
    let Some((path, query)) = url.split_once('?') else {
        return url.to_owned();
    };
    let params: Vec<String> = query
        .split('&')
        .map(|param| {
            if param.starts_with("page=") {
                format!("page={number}")
            } else {
                param.to_owned()
            }
        })
        .collect();
    format!("{path}?{}", params.join("&"))
}

/// Each item once, by id: the copy changed last, in id order. An item without an id becomes no
/// record, so it is dropped.
fn unique_by_id(items: Vec<Value>) -> Vec<Value> {
    let mut by_id: BTreeMap<u64, Value> = BTreeMap::new();
    for item in items {
        let Some(id) = item.get("id").and_then(Value::as_u64) else {
            continue;
        };
        match by_id.entry(id) {
            Entry::Vacant(slot) => {
                slot.insert(item);
            }
            Entry::Occupied(mut slot) => {
                if comment_time(&item) >= comment_time(slot.get()) {
                    slot.insert(item);
                }
            }
        }
    }
    by_id.into_values().collect()
}

/// Reads one issue's comments and, for a pull request, its reviews and review comments.
/// Returns why it stopped, when it did not finish them.
///
/// The comment listings are read whole (see `issue_comments_url`), and only the comments
/// changed at or after `stored`, the time the stream is stored through, become records: an
/// earlier run stored the others.
fn follow_issue<C: GithubApi + ?Sized>(
    item: &Value,
    repo: &Repo,
    stored: DateTime<Utc>,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
    collected: &mut Collected,
) -> Result<Option<Stop>> {
    let Some(number) = item.get("number").and_then(Value::as_u64) else {
        return Ok(None);
    };
    let base = api_base();
    let mut steps = vec![FollowUp {
        url: issue_comments_url(&base, repo, number),
        kind: FollowKind::IssueComment(number),
        paging: Paging::Backward,
    }];
    if item.get("pull_request").is_some() {
        steps.push(FollowUp {
            url: pull_reviews_url(&base, repo, number),
            kind: FollowKind::Review(number),
            paging: Paging::Forward,
        });
        steps.push(FollowUp {
            url: pull_review_comments_url(&base, repo, number),
            kind: FollowKind::ReviewComment(number),
            paging: Paging::Backward,
        });
    }
    for step in steps {
        let (items, stop) = reader.drain(step.url, &no_reserve, step.paging)?;
        for item in items
            .iter()
            .filter(|item| !step.kind.stored_before(item, stored))
        {
            push_built(collected, step.kind.build(item, repo, window_end));
        }
        if stop.is_some() {
            return Ok(stop);
        }
    }
    Ok(None)
}

fn push_built(collected: &mut Collected, built: Built) {
    match built {
        Built::Record(record) => collected.records.push(*record),
        Built::Held => collected.held += 1,
        Built::Skip => {}
    }
}

/// One follow-up listing an issue needs after the issues feed.
struct FollowUp {
    url: String,
    kind: FollowKind,
    paging: Paging,
}

/// The kind of a follow-up listing, which decides how its items become records.
enum FollowKind {
    IssueComment(u64),
    Review(u64),
    ReviewComment(u64),
}

impl FollowKind {
    fn build(&self, item: &Value, repo: &Repo, window_end: DateTime<Utc>) -> Built {
        match self {
            Self::IssueComment(number) => comment_built(item, repo, *number, window_end),
            Self::Review(number) => review_built(item, repo, *number, window_end),
            Self::ReviewComment(number) => review_comment_built(item, repo, *number, window_end),
        }
    }

    /// Whether `item` is a comment last changed before `stored`, which an earlier run stored.
    /// Reviews are listed whole and kept as they are.
    fn stored_before(&self, item: &Value, stored: DateTime<Utc>) -> bool {
        match self {
            Self::IssueComment(_) | Self::ReviewComment(_) => {
                comment_time(item).is_some_and(|time| time < stored)
            }
            Self::Review(_) => false,
        }
    }
}

/// The fewest requests the follow-ups of `issues` cost: one comments listing per issue, and
/// a reviews and a review comments listing more per pull request.
fn follow_up_cost<'a>(issues: impl IntoIterator<Item = &'a Value>) -> u32 {
    issues.into_iter().fold(0_u32, |cost, issue| {
        let each = if issue.get("pull_request").is_some() {
            3
        } else {
            1
        };
        cost.saturating_add(each)
    })
}

/// A listing whose items need no further requests.
const fn no_reserve(_items: &[Value]) -> u32 {
    0
}

/// Why a stream stopped before it finished.
#[derive(Clone, Copy)]
pub(super) enum Stop {
    Budget,
    /// The issues feed stopped while the budget could still pay for its issues' follow-ups.
    Truncated,
    RateLimit,
    Throttled,
}

impl Stop {
    /// Says why `stream` stopped, and where the next fetch continues: from `resume` when the
    /// run moved the feed on, or from the cursor it was given otherwise.
    fn warning(self, stream: &str, resume: Option<&str>) -> String {
        let why = match self {
            Self::Budget => "the run's request budget ran out",
            Self::Truncated => "the run's request budget does not cover the rest of its issues",
            Self::RateLimit => "GitHub's remaining rate limit is low",
            Self::Throttled => "GitHub refused the request to protect its rate limit",
        };
        resume.map_or_else(
            || format!("{stream}: {why}; its cursor is held for the next fetch"),
            |resume| format!("{stream}: {why}; the next fetch continues from {resume}"),
        )
    }

    /// Whether the run's own request budget stopped the stream, rather than its
    /// installation's rate limit or GitHub's throttle.
    pub(super) const fn spent_the_budget(self) -> bool {
        matches!(self, Self::Budget | Self::Truncated)
    }
}

/// The rate-limit resource GitHub counts a REST request against, and names when an answer
/// carries no `X-RateLimit-Resource`.
const REST_RESOURCE: &str = "core";

/// Tracks the run's request budget and the remaining rate limit GitHub reports for each
/// installation and resource.
///
/// GitHub keeps a rate limit per installation token's installation, and within it one per
/// resource (`X-RateLimit-Resource`): `core` for the REST listings, `graphql` for the pre-pass.
/// So a low count on one installation holds only that installation's repositories, and a
/// count of one resource never holds requests of another. Every request a [`Reader`] sends is
/// a REST request, so it is held by its installation's `core` count. The pre-pass's GraphQL
/// answers are not read here.
///
/// GitHub's answers for one installation do not always come from one counter: in one observed
/// run, within one minute and with one token, one repository's `/issues` answered `remaining 14407,
/// reset 03:15:34Z` and the next request, to its commits, `remaining 13790, reset 03:47:48Z`;
/// another installation's repository showed the same with 11,521 and 10,484. A count under the
/// floor is still a count GitHub keeps, so it holds that installation for the rest of the run.
pub(super) struct Governor {
    budget: u32,
    floor: u32,
    remaining: BTreeMap<u64, BTreeMap<String, u32>>,
}

impl Governor {
    pub(super) const fn new(budget: u32, floor: u32) -> Self {
        Self {
            budget,
            floor,
            remaining: BTreeMap::new(),
        }
    }

    /// Why the next REST request for `installation` must not be sent, or `None` when it may.
    fn blocked(&self, installation: u64) -> Option<Stop> {
        if self.budget == 0 {
            return Some(Stop::Budget);
        }
        match self
            .remaining
            .get(&installation)
            .and_then(|resources| resources.get(REST_RESOURCE))
        {
            Some(remaining) if *remaining < self.floor => Some(Stop::RateLimit),
            _ => None,
        }
    }

    /// Charges one request against the budget.
    fn charge(&mut self) {
        self.budget = self.budget.saturating_sub(1);
    }

    /// Learns the rate limit of the installation and resource a page was counted against.
    fn observe(&mut self, installation: u64, page: &Page) {
        if let Some(remaining) = page.rate_remaining {
            let resource = page.rate_resource.as_deref().unwrap_or(REST_RESOURCE);
            let resources = self.remaining.entry(installation).or_default();
            match resources.get_mut(resource) {
                Some(count) => *count = remaining,
                None => {
                    resources.insert(resource.to_owned(), remaining);
                }
            }
        }
    }
}
