//! GitHub repository collection and request governance.

use std::borrow::Borrow;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::api::client::{transient, Gateway, RetryRun};
use crate::api::github::{
    api_base, is_gone, Listing, Page, PageKind, Repo, RepositoryRead, RetryRead, Throttled,
    Unauthorized,
};
use crate::exclude::Exclusion;
use crate::record::Record;
use crate::source::Warning;

use super::bus::{changes, Event as Delivery};
use super::comments::{self, Comments, Kind as CommentKind};
use super::cursor_state::{is_sha, rfc3339, FeedKey, Position, Reading};
use super::events::{RequestLine, RestCounts, Unread, UnreadReason};
use super::facts::{follow_items, merge_facts, Facts, FactsBudget, Followed};
use super::pulls::Wait;
use super::records::{
    comment_built, comment_time, commit_built, commit_time, commits_url, compare_url, head_url,
    issue_built, issue_comments_since_url, issue_comments_url, issues_url, item_time,
    pull_review_comments_since_url, pull_review_comments_url, pull_reviews_url, review_built,
    review_comment_built, stream_id, Built, PAGE_SIZE,
};
use super::{FetchRequest, GithubApi};

/// One stream's records, warnings, and the cursor that follows them.
pub(super) struct Collected {
    pub(super) records: Vec<Record>,
    /// The pointers of its history: the text of an item opened more than [`HISTORY_MARGIN`]
    /// before the time it is read from, and each review submitted more than that before then.
    /// The fetch keeps such a record only where a window delivered its message before, or as
    /// context beside a new message of the same item ([`crate::source::SourceOutcome::history`]).
    pub(super) history: BTreeSet<String>,
    pub(super) warnings: Vec<Warning>,
    /// The facts the stream's reads left unread, each one a warning too.
    pub(super) unread: Vec<Unread>,
    /// What became of each pending review request the stream's fact reads found.
    pub(super) requests: Vec<RequestLine>,
    pub(super) held: usize,
    /// Whether a spent budget or unanswered query left a watched item's facts for a later
    /// run ([`super::facts::Followed::held`]).
    pub(super) facts_left: bool,
    pub(super) cursor: String,
    /// The issue `cursor` resumes after in its second, which a pattern names, so the cursor does
    /// not: the source's state keeps it beside the cursor ([`super::cursor_state::Skip`]).
    pub(super) skip: Option<u64>,
    /// Why the stream stopped before it read everything it planned, when it did.
    pub(super) stop: Option<Stop>,
    pub(super) comment_coverage: CommentCoverage,
}

impl Collected {
    /// A stream with nothing read yet, which `cursor` follows.
    pub(super) const fn new(cursor: String) -> Self {
        Self {
            records: Vec::new(),
            history: BTreeSet::new(),
            warnings: Vec::new(),
            unread: Vec::new(),
            requests: Vec::new(),
            held: 0,
            facts_left: false,
            cursor,
            skip: None,
            stop: None,
            comment_coverage: CommentCoverage::NotRead,
        }
    }

    /// Ends the read of `stream`: while its item facts cannot be read, it holds the cursor it
    /// was given (`held`); under the rule (`ruled`), a stream that stopped leaves unread the
    /// facts of every item it did not list, however many those are.
    fn finish(mut self, held: Option<&Given>, ruled: bool, stream: &str) -> Self {
        if let Some(given) = held {
            given.cursor.clone_into(&mut self.cursor);
            self.skip = given.skip;
        }
        if let Some(reason) = self
            .stop
            .filter(|_| ruled)
            .and_then(|stop| Wait::from(stop).unread())
        {
            self.unread.push(Unread::new(Some(stream), reason, None));
        }
        self
    }
}

/// Reads one repository's stream. A part of it the deployment excludes whole — every issue
/// and pull request with their follow-ups (`<scheme>:<owner>/<repo>#…`), or every commit
/// (`<scheme>:<owner>/<repo>@…`), under the source's configured scheme — is not read at all:
/// the fetch would drop all of it, and a repository whose agents commit thousands of times an
/// hour would spend the run's budget on it. Under the eligibility rule (`facts`) no commit is
/// read either, since the rule drops every one, and the facts of each issue listed are read
/// ([`follow_items`]); while they cannot be ([`Facts::Held`]), the stream holds its given cursor.
pub(super) fn collect_repo<C: GithubApi + ?Sized>(
    repo: &Repo,
    window: RepoWindow<'_>,
    kept: Option<u64>,
    facts: &mut Facts<'_>,
    reader: &mut Reader<'_, C>,
    parents: Option<&mut super::cursor_state::CommentParents>,
) -> Result<Collected> {
    let RepoWindow {
        request,
        exclusion,
        comment_mode,
    } = window;
    let stream = stream_id(repo);
    let scheme = request.source.scheme.as_str();
    let window_end = request.window_end;
    let repository = format!("{}/{}", repo.owner, repo.name);
    let names_excluded = |number| excludes_issue(exclusion, scheme, &repository, number);
    let given = Given::read(request, &stream, kept, names_excluded)?;
    let position = &given.position;
    let mut collected = Collected::new(rfc3339(window_end));
    let ruled = !matches!(facts, Facts::Off);
    let held = matches!(facts, Facts::Held).then_some(&given);

    // Watched requests may need a REST rules read even while the feed is busy.
    let watching = facts
        .run()
        .is_some_and(|facts| facts.watch.items(&stream).next().is_some());
    let (mut listed, mut feed_stop) = read_feed(repo, &window, position, watching, reader)?;
    let bulk = match prepare_comments(reader, repo, &window, position, feed_stop, &mut collected)? {
        Ok(prepared) => prepared,
        Err(stop) => {
            return Ok(stopped(
                collected,
                &given,
                None,
                position.reading.clone(),
                stop,
                &stream,
            )
            .finish(held, ruled, &stream));
        }
    };
    if comment_mode.is_quiet() && matches!(collected.comment_coverage, CommentCoverage::Held(_)) {
        let item_window = RepoWindow {
            comment_mode: CommentMode::Item,
            ..window
        };
        (listed, feed_stop) = read_feed(repo, &item_window, position, watching, reader)?;
    }
    let (issues, relisted) = finishable(listed, position, feed_stop.is_some());
    for item in &issues {
        let built = issue_built(item, repo, scheme, window_end);
        push_item(&mut collected, built, item, position.stored);
    }

    let (stop, finished) = FollowBatch {
        repo,
        request,
        position,
        issues: &issues,
        watching,
    }
    .finish(&bulk, feed_stop, reader, facts, parents, &mut collected)?;
    collected.warnings.extend(
        relisted_warning(issues.get(..finished).unwrap_or_default(), &relisted).map(Warning::new),
    );
    if let Some(stop) = stop {
        // The feed resumes after the last issue the run finished. An issue changed after the
        // window end is not in this window, so the position never passes one.
        let finished = issues.get(..finished).unwrap_or_default();
        let resume = Resume::after(finished, window_end, names_excluded);
        let collected = stopped(
            collected,
            &given,
            resume,
            position.reading.clone(),
            stop,
            &stream,
        );
        return Ok(collected.finish(held, ruled, &stream));
    }

    Ok(
        finish_commits(collected, &given, repo, &window, &stream, reader)?
            .finish(held, ruled, &stream),
    )
}

#[derive(Clone, Copy)]
pub(super) struct RepoWindow<'a> {
    pub(super) request: &'a FetchRequest,
    pub(super) exclusion: &'a Exclusion,
    pub(super) comment_mode: CommentMode<'a>,
}

/// A partial recovery never certifies the delivery window. The next run tries it from the
/// same cursor; unlike an issue feed there is no partial REST position to publish. Under the
/// eligibility rule the facts read are those of the watched items the deliveries concern, and
/// of each item whose facts an earlier read left unread ([`super::marks::RunMarks::unread`]).
/// With `whole_watch`, as for a public repository the store serves, the same read goes on to
/// the rest of the watch list, as a REST window reads it, in the queries the deliveries' items
/// leave room in, and one kept for it when they would fill the budget
/// ([`super::facts::ItemReads::watch_tail`]); a marked item, which waits on the watch list, is
/// read there, after the deliveries' items, but for the one at the repository's point, which is
/// read first ([`super::facts::FactsRun::points`]). A window, as a REST window, keeps its records
/// when the fact budget, an unanswered query or a page cut short leaves an item's facts
/// unread: the item is marked, and the next event window reads it. A window whose records are
/// dropped gives the watch list and the marks back what they held before the read, as a
/// stream the rate limit stops does: the next run reads the window again, but not an item this
/// read finished and let go, which no delivery of the window may name.
pub(super) fn collect_events<C: GithubApi + ?Sized>(
    projection: changes::Projection<'_>,
    events: &[&Delivery],
    cursor: &str,
    facts: &mut Facts<'_>,
    reader: &mut Reader<'_, C>,
    whole_watch: bool,
) -> Result<(Collected, Option<String>)> {
    let mut collected = Collected::new(cursor.to_owned());
    let mut projected = changes::Projected::default();
    for event in events {
        projection.apply(event, &mut projected, &mut |lookup| {
            let (items, stop) = recover_event(lookup, reader)?;
            collected.stop = stop;
            Ok(items)
        })?;
        if collected.stop.is_some() {
            return Ok((collected, None));
        }
    }
    let head = projected.head.take();
    collected.held = usize::from(projected.held);
    let stream = stream_id(projection.repo);
    let watched = super::watched_items(facts, &stream);
    let mut numbers = std::mem::take(&mut projected.numbers);
    if let Some(facts) = facts.run() {
        // A watched item the window does not name is read when a delivery concerns it: a
        // check of its head, a rule of its repository, or a code-owner change on its base.
        numbers.extend(facts.watch.follows(&stream, &projected.signals));
        if !whole_watch {
            numbers.extend(facts.marks.unread(&stream));
        }
    }
    let numbers: Vec<_> = numbers.into_iter().collect();
    collected.history = projected.history();
    collected.records = projected.records().into_values().collect();
    if let Some(facts) = facts.run().filter(|facts| {
        !numbers.is_empty() || (whole_watch && facts.watch.items(&stream).next().is_some())
    }) {
        let scheme = &projection.window.request.source.scheme;
        let followed = follow_items(
            projection.repo,
            scheme,
            super::facts::ItemReads {
                active: &numbers,
                parents: &[],
                event_only: true,
                watch_tail: whole_watch,
            },
            facts,
            projection.window.request.window_end,
            reader,
        );
        collected.add_facts(projection.repo, scheme, followed);
    }
    if collected.held > 0 || matches!(facts, Facts::Held) {
        collected.records.clear();
        super::restore_watched(facts, &stream, &watched);
    }
    Ok((collected, head))
}

fn recover_event<C: GithubApi + ?Sized>(
    lookup: changes::Lookup,
    reader: &mut Reader<'_, C>,
) -> Result<(Vec<Value>, Option<Stop>)> {
    let mut next = Some(lookup.url);
    let mut items = Vec::new();
    let mut minimum = lookup.minimum;
    while let Some(url) = next {
        let page = match reader.page(&url, 0, true) {
            Ok(Ok(page)) => page,
            Ok(Err(stop)) => return Ok((Vec::new(), Some(stop))),
            // GitHub answers 410 for a deleted issue and 404 for another missing object.
            Err(error) if lookup.kind == changes::LookupKind::Object && is_gone(&error) => break,
            Err(error) => return Err(error),
        };
        match page.kind {
            PageKind::Missing if lookup.kind == changes::LookupKind::Object => break,
            PageKind::Items => {}
            _ => bail!("GitHub could not recover a webhook's named object"),
        }
        if let Some(total) = page.total.and_then(|total| usize::try_from(total).ok()) {
            minimum = minimum.max(total);
        }
        items.extend(page.items);
        next = page.next;
    }
    anyhow::ensure!(
        items.len() >= minimum,
        "GitHub returned an incomplete push comparison"
    );
    Ok((items, None))
}

fn finish_commits<C: GithubApi + ?Sized>(
    mut collected: Collected,
    given: &Given,
    repo: &Repo,
    window: &RepoWindow<'_>,
    stream: &str,
    reader: &mut Reader<'_, C>,
) -> Result<Collected> {
    let scheme = &window.request.source.scheme;
    let end = window.request.window_end;
    let held = collected.held;
    let commits = if let CommentMode::Repository {
        unchanged: Some(head),
    } = window.comment_mode
    {
        Commits {
            head: head.clone(),
            ..Commits::default()
        }
    } else if window
        .exclusion
        .covers(&format!("{scheme}:{}/{}@", repo.owner, repo.name))
    {
        Commits::default()
    } else {
        read_commits(&api_base(), repo, &given.position, end, reader)?
    };
    for item in &commits.items {
        push_built(&mut collected, commit_built(item, repo, scheme, end));
    }
    Ok(after_commits(collected, given, commits, held, stream, end))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CommentMode<'a> {
    Item,
    Repository {
        unchanged: Option<&'a Option<String>>,
    },
}

enum CommentSource {
    Item,
    Repository(Comments),
}

impl CommentMode<'_> {
    fn is_quiet(self) -> bool {
        matches!(self, Self::Repository { unchanged: Some(_) })
    }
}

#[derive(Clone, Copy)]
pub(super) enum CommentCoverage {
    NotRead,
    Complete,
    Held(comments::Hold),
}

impl Collected {
    fn add_facts(&mut self, repo: &Repo, scheme: &str, followed: Followed) {
        merge_facts(&mut self.records, repo, scheme, &followed.facts);
        self.records.extend(followed.records);
        self.warnings.extend(followed.warnings);
        self.unread.extend(followed.unread);
        self.requests.extend(followed.requests);
        self.facts_left = followed.held;
    }
}

fn prepare_comments<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    window: &RepoWindow<'_>,
    position: &Position,
    feed_stop: Option<Stop>,
    collected: &mut Collected,
) -> Result<Result<CommentSource, Stop>> {
    let scheme = &window.request.source.scheme;
    if window.comment_mode == CommentMode::Item
        || window
            .exclusion
            .covers(&format!("{scheme}:{}/{}#", repo.owner, repo.name))
        || !matches!(feed_stop, None | Some(Stop::Truncated { .. }))
    {
        return Ok(Ok(CommentSource::Item));
    }
    let result = comments::read(
        reader,
        repo,
        position.stored,
        window.request.window_end,
        scheme,
        window.exclusion,
    )?;
    let (held, stop) = match result {
        comments::Read::Complete(read) => {
            collected.comment_coverage = CommentCoverage::Complete;
            collected.held += read.held();
            return Ok(Ok(CommentSource::Repository(read)));
        }
        comments::Read::Fallback(held) => {
            collected.comment_coverage = CommentCoverage::Held(held);
            return Ok(Ok(CommentSource::Item));
        }
        comments::Read::Stopped(held, stop) => (held, stop),
    };
    collected.comment_coverage = CommentCoverage::Held(held);
    Ok(Err(stop))
}

fn read_parents<C: GithubApi + ?Sized>(
    repo: &Repo,
    checked: &BTreeSet<u64>,
    comments: &Comments,
    reader: &mut Reader<'_, C>,
) -> Result<(Vec<u64>, Option<Stop>)> {
    let base = api_base();
    let mut extra = Vec::new();
    for number in comments
        .items
        .keys()
        .filter(|number| !checked.contains(number))
    {
        let url = format!("{base}/repos/{}/{}/issues/{number}", repo.owner, repo.name);
        let page = match reader.page(&url, 0, true)? {
            Ok(page) => page,
            Err(stop) => return Ok((extra, Some(stop))),
        };
        let mut items = page.items.into_iter();
        let Some(parent) = items.next() else {
            return Ok((extra, Some(Stop::CommentCoverage)));
        };
        if page.kind != PageKind::Items
            || items.next().is_some()
            || page.next.is_some()
            || feed_key(&parent).is_none_or(|(_, found)| found != *number)
        {
            return Ok((extra, Some(Stop::CommentCoverage)));
        }
        reader.capture(repo, super::capture::Part::Parent, None, &parent);
        extra.push(*number);
    }
    Ok((extra, None))
}

fn publish_batched_comments(
    number: u64,
    rows: &[(CommentKind, Value)],
    repo: &Repo,
    scheme: &str,
    end: DateTime<Utc>,
    collected: &mut Collected,
) {
    for (kind, row) in rows {
        let built = match kind {
            CommentKind::Issue => comment_built(row, repo, scheme, number, end),
            CommentKind::Inline => review_comment_built(row, repo, scheme, number, end),
        };
        push_built(collected, built);
    }
}

fn read_feed<C: GithubApi + ?Sized>(
    repo: &Repo,
    window: &RepoWindow<'_>,
    position: &Position,
    watching: bool,
    reader: &mut Reader<'_, C>,
) -> Result<(Vec<Value>, Option<Stop>)> {
    let scheme = &window.request.source.scheme;
    if window.comment_mode.is_quiet()
        || window
            .exclusion
            .covers(&format!("{scheme}:{}/{}#", repo.owner, repo.name))
    {
        return Ok((Vec::new(), None));
    }
    let watch_reserve = u32::from(watching && reader.repository_limited());
    let repository_comments = window.comment_mode != CommentMode::Item;
    // The keyset feed can stop early to leave room for follow-ups without skipping an item
    // that edits itself while the pages are read. See `finishable` for the last second.
    let reserve =
        |items: &[Value]| feed_reserve(items, position, repository_comments).max(watch_reserve);
    let feed = issues_url(&api_base(), repo, &rfc3339(position.resume));
    reader
        .drain(feed, &reserve, Paging::Forward)
        .inspect(|(rows, _)| {
            for item in rows {
                reader.capture(repo, super::capture::Part::Feed, None, item);
            }
        })
}

struct FollowBatch<'a> {
    repo: &'a Repo,
    request: &'a FetchRequest,
    position: &'a Position,
    issues: &'a [Value],
    watching: bool,
}

impl FollowBatch<'_> {
    fn finish<C: GithubApi + ?Sized>(
        &self,
        source: &CommentSource,
        feed_stop: Option<Stop>,
        reader: &mut Reader<'_, C>,
        facts: &mut Facts<'_>,
        parents: Option<&mut super::cursor_state::CommentParents>,
        collected: &mut Collected,
    ) -> Result<(Option<Stop>, usize)> {
        let facts_first = matches!(source, CommentSource::Item)
            && reader.repository_limited()
            && (self.watching
                || reader
                    .repository_budget
                    .is_some_and(|left| follow_up_cost(self.issues) >= left));
        let early = facts_first
            .then(|| self.facts(&[], facts, reader))
            .flatten();
        let (mut stop, finished) = self.read(source, feed_stop, reader, collected)?;
        let (CommentSource::Repository(comments), Some(parents)) = (source, parents) else {
            if let Some(followed) = early.or_else(|| self.facts(&[], facts, reader)) {
                collected.add_facts(self.repo, &self.request.source.scheme, followed);
            }
            return Ok((stop, finished));
        };
        parents.start(self.position.stored);
        let finished_parents: BTreeSet<_> = self
            .issues
            .get(..finished)
            .unwrap_or_default()
            .iter()
            .filter_map(|item| item.get("number").and_then(Value::as_u64))
            .collect();
        let parents = &mut parents.checked;
        parents.extend(&finished_parents);
        // A cut-off feed may still list these parents next run. Spend the budget on
        // the prefix's reviews before looking up anything that might be in the tail.
        let (extra, parent_stop) = if stop.is_none() {
            read_parents(self.repo, parents, comments, reader)?
        } else {
            (Vec::new(), None)
        };
        if let Some(followed) = self.facts(&extra, facts, reader) {
            parents.extend(extra.iter().copied().filter(|n| {
                followed.confirmed_parents.contains(n) || followed.facts.contains_key(n)
            }));
            collected.add_facts(self.repo, &self.request.source.scheme, followed);
        } else if matches!(facts, Facts::Off) {
            parents.extend(extra.iter().copied());
        }
        if let Some(reason) = parent_stop.or_else(|| {
            extra
                .iter()
                .any(|number| !parents.contains(number))
                .then_some(Stop::CommentCoverage)
        }) {
            collected.comment_coverage =
                CommentCoverage::Held(comments::Hold::at(self.position.stored));
            stop.get_or_insert(reason);
        }
        for (number, rows) in &comments.items {
            if parents.contains(number) && !finished_parents.contains(number) {
                publish_batched_comments(
                    *number,
                    rows,
                    self.repo,
                    &self.request.source.scheme,
                    self.request.window_end,
                    collected,
                );
            }
        }
        Ok((stop, finished))
    }

    fn facts<C: GithubApi + ?Sized>(
        &self,
        parents: &[u64],
        facts: &mut Facts<'_>,
        reader: &mut Reader<'_, C>,
    ) -> Option<Followed> {
        read_listed_facts(self.repo, self.request, self.issues, parents, facts, reader)
    }

    fn read<C: GithubApi + ?Sized>(
        &self,
        source: &CommentSource,
        mut stop: Option<Stop>,
        reader: &mut Reader<'_, C>,
        collected: &mut Collected,
    ) -> Result<(Option<Stop>, usize)> {
        let mut finished = 0;
        // Finish a prefix of the main issue feed in its original order.
        if matches!(stop, None | Some(Stop::Truncated { .. })) {
            for item in self.issues {
                let halt = follow_issue(
                    self.repo,
                    self.request,
                    item,
                    self.position.stored,
                    reader,
                    collected,
                    source,
                )?;
                if halt.is_some() {
                    stop = halt;
                    break;
                }
                finished += 1;
            }
        }
        if matches!(collected.comment_coverage, CommentCoverage::Held(_)) {
            stop.get_or_insert(Stop::CommentCoverage);
            finished = 0;
        }
        Ok((stop, finished))
    }
}

fn read_listed_facts<C: GithubApi + ?Sized>(
    repo: &Repo,
    request: &FetchRequest,
    issues: &[Value],
    parents: &[u64],
    facts: &mut Facts<'_>,
    reader: &mut Reader<'_, C>,
) -> Option<Followed> {
    let facts = facts.run()?;
    let numbers: Vec<_> = issues
        .iter()
        .filter_map(|item| item.get("number").and_then(Value::as_u64))
        .collect();
    Some(follow_items(
        repo,
        &request.source.scheme,
        super::facts::ItemReads {
            active: &numbers,
            parents,
            event_only: false,
            watch_tail: false,
        },
        facts,
        request.window_end,
        reader,
    ))
}

/// What a run needs to hold a stream it stopped reading ([`held_after_limit`]): its request, the
/// patterns that name what it excludes, and whether the eligibility rule is on.
pub(super) struct Hold<'a> {
    pub(super) request: &'a FetchRequest,
    pub(super) exclusion: &'a Exclusion,
    pub(super) ruled: bool,
}

/// Holds an unfinished stream after the run has stopped all GitHub reads. No partial records
/// escape: in particular an item whose facts were not read must not be stored without them. The
/// cursor it holds is the one it was given as a run holds it ([`Given::read`]), with `kept`.
pub(super) fn held_after_limit(
    hold: &Hold<'_>,
    repo: &Repo,
    kept: Option<u64>,
    reason: UnreadReason,
    previous: Option<Collected>,
) -> Result<Collected> {
    held_stream_after_limit(hold, &stream_id(repo), kept, reason, previous)
}

/// Holds `stream`, a repository's, as [`held_after_limit`] holds a repository's stream.
pub(super) fn held_stream_after_limit(
    hold: &Hold<'_>,
    stream: &str,
    kept: Option<u64>,
    reason: UnreadReason,
    previous: Option<Collected>,
) -> Result<Collected> {
    let repository = stream.strip_prefix("github:").unwrap_or(stream);
    let scheme = hold.request.source.scheme.as_str();
    let given = Given::read(hold.request, stream, kept, |number| {
        excludes_issue(hold.exclusion, scheme, repository, number)
    })?;
    let mut collected = Collected::new(given.cursor);
    collected.skip = given.skip;
    if let Some(previous) = previous {
        collected.unread = previous.unread;
        collected.comment_coverage = previous.comment_coverage;
    }
    if hold.ruled {
        let unread = Unread::new(Some(stream), reason, None);
        if !collected.unread.contains(&unread) {
            collected.unread.push(unread);
        }
    }
    collected.stop = Some(Stop::Throttled);
    collected
        .warnings
        .push(Stop::Throttled.warning(stream, None).into());
    Ok(collected)
}

/// Ends a stream once its commits are read, or the run stopped in them.
fn after_commits(
    mut collected: Collected,
    given: &Given,
    commits: Commits,
    held_before_commits: usize,
    stream: &str,
    window_end: DateTime<Utc>,
) -> Collected {
    let position = &given.position;
    collected.warnings.extend(commits.warning.map(Warning::new));
    if let Some(stop) = commits.stop {
        // Every issue changed by the window end is stored, so the feed resumes there. The
        // commits go on from the page `reading` names, or are read again from the head the
        // stream holds when the run read no page of them.
        let resume = Some(Resume {
            time: window_end,
            after: None,
            named: None,
            passed: 0,
        });
        return stopped(collected, given, resume, commits.reading, stop, stream);
    }
    // A commit dated after the window end is held, and its head is not taken as stored, so the
    // next run compares from the head before it and reads it again.
    let head = if collected.held > held_before_commits {
        position.head.clone()
    } else {
        commits.head
    };
    if collected.held > 0 {
        collected.warnings.push(Warning::new(format!(
            "{} item(s) in {stream} changed after the window ended; the next fetch carries them",
            collected.held
        )));
    }
    collected.cursor = Position {
        resume: window_end,
        after: None,
        past: 0,
        stored: window_end,
        head,
        reading: None,
        rewound: false,
    }
    .cursor();
    collected
}

fn feed_key(item: &Value) -> Option<FeedKey> {
    let number = item.get("number").and_then(Value::as_u64)?;
    Some((item_time(item, "updated_at")?, number))
}

/// What the issues listed so far still cost in follow-ups, counting only those the run may
/// finish, each once ([`open_issues`]), and nothing while those all share one second.
///
/// The feed stops listing once the budget left is no more than this. While every open issue
/// listed changed in the same second, that second may go on in the next page, and the run
/// could finish none of it (see `finishable`), so the feed lists on until a later second or
/// the end of the listing appears. An issue the feed listed twice is one issue, in the second
/// of its newest copy, as the run finishes it.
fn feed_reserve(items: &[Value], position: &Position, repository_comments: bool) -> u32 {
    let (open, _) = open_issues(items, position);
    let first = open.iter().map(|((time, _), _)| *time).min();
    let last = open.iter().map(|((time, _), _)| *time).max();
    if first == last {
        return 0;
    }
    if repository_comments {
        let reviews = open
            .iter()
            .filter(|(_, item)| item.get("pull_request").is_some())
            .count();
        return 2_u32.saturating_add(u32::try_from(reviews).unwrap_or(u32::MAX));
    }
    follow_up_cost(open.into_iter().map(|(_, item)| item))
}

/// The listed issues the run has still to finish, each once, with its newest copy's key, by
/// number, and the numbers of those the feed listed more than once.
///
/// GitHub's feed lists an issue again when the issue changes while the run reads the feed: it
/// pages by key, so the changed issue moves to the end. The run follows it once, at the place
/// its newest copy's key gives it, so the reserve the feed keeps ([`feed_reserve`]) and the
/// issues the run finishes ([`finishable`]) both count it once, there. An issue an earlier run
/// finished (up to the cursor's position) is left out.
fn open_issues<T: Borrow<Value>>(
    items: impl IntoIterator<Item = T>,
    position: &Position,
) -> (Vec<(FeedKey, T)>, BTreeSet<u64>) {
    let mut newest: BTreeMap<u64, (FeedKey, T)> = BTreeMap::new();
    let mut relisted = BTreeSet::new();
    for item in items {
        let Some(key) = feed_key(item.borrow()).filter(|key| position.open(*key)) else {
            continue;
        };
        match newest.entry(key.1) {
            Entry::Vacant(slot) => {
                slot.insert((key, item));
            }
            Entry::Occupied(mut slot) => {
                relisted.insert(key.1);
                if key > slot.get().0 {
                    slot.insert((key, item));
                }
            }
        }
    }
    (newest.into_values().collect(), relisted)
}

/// The listed issues this run may finish, in the order it finishes them, each once, and the
/// numbers of the issues the feed listed more than once ([`open_issues`]).
///
/// When the listing stopped early, it drops the issues of the last second the listing reached,
/// which may go on in a page not read. The rest is ordered by `updated_at` and then by number,
/// the order a position names, so a run that stops can say exactly which issues it finished.
/// GitHub's own order within a second is not documented (on 2026-10-28 it was by descending
/// id), and nothing here relies on it: every issue of a second the run finishes from is listed
/// before the run sorts them.
fn finishable(
    listed: Vec<Value>,
    position: &Position,
    cut_short: bool,
) -> (Vec<Value>, BTreeSet<u64>) {
    let (mut open, relisted) = open_issues(listed, position);
    if cut_short {
        if let Some(last) = open.iter().map(|((time, _), _)| *time).max() {
            open.retain(|((time, _), _)| *time < last);
        }
    }
    open.sort_by_key(|(key, _)| *key);
    (open.into_iter().map(|(_, item)| item).collect(), relisted)
}

/// The warning about the issues the feed listed again, when the run followed any: of the
/// `finished` issues, those whose numbers `relisted` holds, each once. One the run leaves to
/// the next, with the last second a feed cut short reached or past the budget, is followed then,
/// and is warned of only if the feed lists it twice again.
fn relisted_warning(finished: &[Value], relisted: &BTreeSet<u64>) -> Option<String> {
    let followed = finished
        .iter()
        .filter_map(|item| item.get("number").and_then(Value::as_u64))
        .filter(|number| relisted.contains(number))
        .count();
    (followed > 0).then(|| {
        format!(
            "{followed} issue(s) the feed listed again, because they changed while the run read \
             it, were each followed once"
        )
    })
}

/// The cursor a stream was given, as a run reads it: the position the run starts from, the
/// cursor it holds when it moves the stream on in nothing, the issue that cursor names in its
/// position's second (`named`) and how many it passed past it (`past`), and the one it resumes
/// after unnamed ([`Collected::skip`]). A cursor reaches the window, so the one a run holds names
/// no issue a pattern excludes.
pub(super) struct Given {
    position: Position,
    pub(super) cursor: String,
    named: Option<u64>,
    past: u64,
    pub(super) skip: Option<u64>,
}

impl Given {
    /// The cursor `request` gives `stream`, with `kept`, the issue the source's state keeps
    /// beside that cursor ([`super::cursor_state::State::skip`]): the run resumes after it. A
    /// cursor written before a pattern named the issue it resumes after is held without that
    /// issue (`names_excluded`), which is then kept beside it instead ([`unnamed`]).
    pub(super) fn read(
        request: &FetchRequest,
        stream: &str,
        kept: Option<u64>,
        names_excluded: impl Fn(u64) -> bool,
    ) -> Result<Self> {
        let cursor = request.cursors.get(stream).map(String::as_str);
        let mut position = Position::read(cursor, request.window_end, request.backfill_hours)?;
        let mut given = given_cursor(cursor, &position);
        let mut named = position.after;
        let mut past = position.past;
        let mut skip = kept.filter(|kept| position.after.is_none_or(|after| *kept > after));
        if let Some(held) = unnamed(&position, names_excluded) {
            given = held.cursor();
            named = None;
            past = held.past;
            skip = skip.max(position.after);
        }
        if skip.is_some() {
            position.after = skip;
        }
        Ok(Self {
            position,
            cursor: given,
            named,
            past,
            skip,
        })
    }
}

/// `position` as a cursor may name it, when the issue it resumes after is one a pattern names
/// (`names_excluded`): from that issue's second, the issue counted among those it passed.
fn unnamed(position: &Position, names_excluded: impl Fn(u64) -> bool) -> Option<Position> {
    position.after.filter(|after| names_excluded(*after))?;
    Some(Position {
        after: None,
        past: position.past + 1,
        ..position.clone()
    })
}

/// `cursor`, as a window may hold it: without the issue it resumes after when a pattern names
/// that issue (`names_excluded`), as a run holds it ([`Given::read`]); any other cursor this
/// build reads as it is. A cursor this build cannot read is held by no window: what it names
/// cannot be told, and it can name an issue a pattern names.
pub(super) fn cursor_in_window(
    cursor: &str,
    names_excluded: impl Fn(u64) -> bool,
) -> Option<String> {
    let position = Position::read(Some(cursor), Utc::now(), 0).ok()?;
    Some(unnamed(&position, names_excluded).map_or_else(|| cursor.to_owned(), |held| held.cursor()))
}

/// Where a stopped stream's feed resumes: after issue `after`, which changed at `time`, or at
/// `time` when `after` is none. Its cursor says `named`: `after`, or when a pattern names that
/// issue, the last issue the run finished in that second that no pattern names, if any; `passed`
/// counts the issues of that second the run finished after `named`, or from the second's start,
/// each of which a pattern names.
#[derive(Clone, Copy)]
struct Resume {
    time: DateTime<Utc>,
    after: Option<u64>,
    named: Option<u64>,
    passed: u64,
}

impl Resume {
    /// Where the feed resumes after `finished`, the issues the run finished in order, of which
    /// it passes none changed after `window_end`: such an issue is not in this window.
    fn after(
        finished: &[Value],
        window_end: DateTime<Utc>,
        names_excluded: impl Fn(u64) -> bool,
    ) -> Option<Self> {
        let mut keys = finished
            .iter()
            .filter_map(feed_key)
            .filter(|(time, _)| *time <= window_end);
        let (time, after) = keys.next_back()?;
        let mut named = None;
        let mut passed = 0;
        for (at, number) in std::iter::once((time, after)).chain(keys.rev()) {
            if at != time {
                break;
            }
            if !names_excluded(number) {
                named = Some(number);
                break;
            }
            passed += 1;
        }
        Some(Self {
            time,
            after: Some(after),
            named,
            passed,
        })
    }
}

/// Whether a pattern of `exclusion` names issue or pull request `number` of `repository`,
/// `owner/name`, under the source's `scheme`.
pub(super) fn excludes_issue(
    exclusion: &Exclusion,
    scheme: &str,
    repository: &str,
    number: u64,
) -> bool {
    exclusion.matches(&format!("{scheme}:{repository}#{number}"))
}

/// Ends a stream that stopped. It keeps what it fetched, and its cursor names where the feed
/// resumes, with the time the stream is stored through, the head it holds and the commit
/// listing it is part way through, when that moves the stream on; otherwise it holds the
/// cursor the run was given. A cursor reaches the window, so one that resumes after an issue a
/// pattern names says the last issue of that second it may name ([`Resume`]), and leaves the
/// rest to the source's state ([`Collected::skip`]).
fn stopped(
    mut collected: Collected,
    given: &Given,
    resume: Option<Resume>,
    reading: Option<Reading>,
    stop: Stop,
    stream: &str,
) -> Collected {
    let position = &given.position;
    // A rewound stream stays rewound until its history listing ends: once a run is in the
    // comparison, that listing is over.
    let rewound = position.rewound && reading.as_ref().is_none_or(|reading| !reading.comparison);
    let next = resume
        .map(|resume| {
            let next = Position {
                resume: resume.time,
                after: resume.after,
                past: 0,
                stored: position.stored,
                head: position.head.clone(),
                reading,
                rewound,
            };
            (resume, next)
        })
        .filter(|(_, next)| {
            (next.resume, next.after) > (position.resume, position.after)
                || next.reading != position.reading
        });
    if let Some((resume, next)) = next {
        // A run that finished no issue of that second it may name keeps the one its cursor named
        // there, if any, and counts the issues it passed past it on top of those the cursor
        // counted, so the cursor it writes is never the one it was given.
        let (named, past) = match resume.named {
            Some(named) => (Some(named), resume.passed),
            None if resume.after.is_some() && position.resume == resume.time => {
                (given.named, given.past + resume.passed)
            }
            None => (None, resume.passed),
        };
        let named = Position {
            after: named,
            past,
            ..next
        };
        collected.cursor = named.cursor();
        collected.skip = resume.after.filter(|_| past > 0);
        collected
            .warnings
            .push(stop.warning(stream, Some(&named.describe())).into());
    } else {
        given.cursor.clone_into(&mut collected.cursor);
        collected.skip = given.skip;
        collected.warnings.push(stop.warning(stream, None).into());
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
/// A rewound stream ([`Position::rewound`]) lists the head's history since the stored time, the
/// rewind's, whatever head it holds, and then the comparison from the head it held
/// (`and_compare`), so neither the gap the rewind reads again nor a merged branch's older
/// commits is left out.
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
            if position.rewound && !reading.comparison {
                return and_compare(base, repo, position, commits, window_end, reader);
            }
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
    if !position.rewound {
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
            if let Some(commits) = read_comparison(base, repo, position, &from, window_end, reader)?
            {
                return Ok(commits);
            }
        }
    }
    let from = Reading {
        target: head,
        pages: 0,
        comparison: false,
    };
    let history =
        read_history(base, repo, position, &from, window_end, reader)?.with_context(|| {
            format!(
                "GitHub has no history for {}, which it just named as the head of {}",
                from.target, repo.default_branch
            )
        })?;
    if position.rewound {
        return and_compare(base, repo, position, history, window_end, reader);
    }
    Ok(history)
}

/// Ends a rewound stream's history listing ([`Position::rewound`]): once it has read to its end,
/// with the comparison of the head the stream held with the listing's target, so a commit the
/// target has that the held head lacks is read whatever its date, such as one of a branch merged
/// since the last fetch and dated before the rewind's time. A commit both listings name is read
/// once. A comparison GitHub cannot make (`404`) leaves the history alone, as it does a stream
/// that was not rewound; one the budget stops goes on in the next run from the page `reading`
/// names, comparing from the held head.
fn and_compare<C: GithubApi + ?Sized>(
    base: &str,
    repo: &Repo,
    position: &Position,
    history: Commits,
    window_end: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<Commits> {
    if history.stop.is_some() {
        return Ok(history);
    }
    let Some(target) = history.head.clone() else {
        return Ok(history);
    };
    if position.head.as_deref().is_none_or(|held| held == target) {
        return Ok(history);
    }
    let from = Reading {
        target,
        pages: 0,
        comparison: true,
    };
    let Some(compared) = read_comparison(base, repo, position, &from, window_end, reader)? else {
        return Ok(history);
    };
    let sha = |item: &Value| item.get("sha").and_then(Value::as_str).map(str::to_owned);
    let mut seen: BTreeSet<String> = history.items.iter().filter_map(sha).collect();
    let mut items = history.items;
    items.extend(
        compared
            .items
            .into_iter()
            .filter(|item| sha(item).is_none_or(|sha| seen.insert(sha))),
    );
    Ok(Commits {
        items,
        warning: compared.warning.or(history.warning),
        ..compared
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

/// No fact query was sent because its budget was exhausted.
#[derive(Debug)]
pub(super) struct FactBudgetExhausted;

impl std::fmt::Display for FactBudgetExhausted {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the GraphQL fact budget ran out")
    }
}

impl std::error::Error for FactBudgetExhausted {}

/// What one stream reads GitHub with: the client and installation, and the run's governor.
pub(super) struct Reader<'r, C: ?Sized> {
    pub(super) api: &'r C,
    pub(super) installation: u64,
    governor: &'r mut Governor,
    repository_budget: Option<u32>,
    /// Whether each request is charged to the run's budget as well ([`Reader::for_discovery`]).
    charges_run: bool,
    pub(super) rest_counts: RestCounts,
    pub(super) graphql_items: u32,
}

impl<'r, C: GithubApi + ?Sized> Reader<'r, C> {
    pub(super) fn capture(
        &self,
        repo: &Repo,
        part: super::capture::Part,
        parent: Option<u64>,
        item: &Value,
    ) {
        self.api.capture(repo, part, parent, item);
    }

    pub(super) fn remaining_run_budget(&self) -> u32 {
        self.governor.budget
    }

    pub(super) fn new(api: &'r C, installation: u64, governor: &'r mut Governor) -> Self {
        Self {
            api,
            installation,
            governor,
            repository_budget: None,
            charges_run: true,
            rest_counts: RestCounts::default(),
            graphql_items: 0,
        }
    }

    /// A fetch collects one repository per reader, including its feed, follow-ups and REST facts.
    pub(super) fn for_repository(
        api: &'r C,
        installation: u64,
        governor: &'r mut Governor,
        budget: u32,
    ) -> Self {
        Self {
            repository_budget: Some(budget),
            ..Self::new(api, installation, governor)
        }
    }

    /// A reader that finds what a run reads before it reads anything: its requests count
    /// against `budget` alone, not the run's budget, which the repositories the run lists spend
    /// first, and share the run's rate floor and secondary-limit state.
    pub(super) fn for_discovery(
        api: &'r C,
        installation: u64,
        governor: &'r mut Governor,
        budget: u32,
    ) -> Self {
        Self {
            charges_run: false,
            ..Self::for_repository(api, installation, governor, budget)
        }
    }

    /// What is left of the reader's own budget, when it has one.
    pub(super) const fn repository_budget(&self) -> Option<u32> {
        self.repository_budget
    }

    fn repository_limited(&self) -> bool {
        self.repository_budget
            .is_some_and(|left| left < self.governor.budget)
    }

    fn rest_blocked(&self) -> Option<Stop> {
        self.governor
            .blocked(self.installation)
            .filter(|stop| self.charges_run || !matches!(stop, Stop::Budget))
            .or_else(|| (self.repository_budget == Some(0)).then_some(Stop::RepositoryBudget))
    }

    pub(super) fn globally_stopped(&self) -> bool {
        self.stop_reason().is_some()
    }

    pub(super) fn stop_reason(&self) -> Option<UnreadReason> {
        match self.governor.limit() {
            Limited::Stopped(reason) => Some(reason),
            Limited::None | Limited::Paused => None,
        }
    }

    /// Sleeps `wait` with the governor's sleep.
    pub(super) fn sleep(&mut self, wait: Duration) {
        (self.governor.sleep)(wait);
    }

    /// Discovery is outside the REST budget, but shares the run-wide secondary-limit state.
    fn discovery<T>(
        &mut self,
        mut call: impl FnMut(&C, u64, &mut Governor, bool) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut retried = false;
        loop {
            if self.globally_stopped() {
                return Ok(None);
            }
            match call(self.api, self.installation, self.governor, retried) {
                Ok(value) => return Ok(Some(value)),
                Err(error) => {
                    let Some(refusal) = error.downcast_ref::<Throttled>() else {
                        return Err(error);
                    };
                    if !self
                        .governor
                        .discovery_pause(self.installation, refusal, retried)
                    {
                        return Ok(None);
                    }
                    retried = true;
                }
            }
        }
    }

    pub(super) fn repositories(&mut self) -> Result<Option<Listing>> {
        Ok(self
            .discovery(|api, installation, governor, _| {
                api.repositories(installation, &mut |refusal, retried| {
                    governor.discovery_pause(installation, refusal, retried)
                })
            })?
            .flatten())
    }

    /// Reads repository `owner/name` outside every budget, as discovery reads each repository
    /// `public_repositories` names before the run's hello.
    pub(super) fn repository(&mut self, owner: &str, name: &str) -> Result<RepositoryRead> {
        // An unpaid read checks no budget, so it never stops for one.
        Ok(self
            .read_repository(owner, name, false)?
            .unwrap_or_else(|stop| RepositoryRead::Unanswered(stop.count_reason().to_owned())))
    }

    /// Reads repository `owner/name` as [`Reader::repository`] does, and pays for each attempt
    /// it sends as [`Reader::page`] does: from the reader's own budget, from the run's when the
    /// reader charges it, and counted as `repository`. The outside reader reads a repository
    /// for each the person's items are in, which anyone who names the person adds to, so its
    /// limit must cover those reads. Returns the stop when a budget is spent, the rate limit blocks
    /// the read, or GitHub refuses it to protect its rate limit: a limit kept the run from
    /// reading the repository, which says nothing of whether GitHub answers on it.
    pub(super) fn paid_repository(
        &mut self,
        owner: &str,
        name: &str,
    ) -> Result<Result<RepositoryRead, Stop>> {
        self.read_repository(owner, name, true)
    }

    /// Reads repository `owner/name`, retrying a transient failure, and waiting out once a
    /// refusal that protects GitHub's rate limit; a lasting gateway failure reads as no answer, and
    /// so does a refusal it does not wait out unless the read is `paid`, which pays for each
    /// attempt it sends and stops for that refusal.
    fn read_repository(
        &mut self,
        owner: &str,
        name: &str,
        paid: bool,
    ) -> Result<Result<RepositoryRead, Stop>> {
        let refused = || {
            RepositoryRead::Unanswered(
                "GitHub refused the read to protect its rate limit".to_owned(),
            )
        };
        let mut retry = RetryRead::default();
        let mut retried = false;
        loop {
            if self.globally_stopped() {
                return Ok(if paid {
                    Err(Stop::Throttled)
                } else {
                    Ok(refused())
                });
            }
            if let Some(stop) = self.rest_blocked().filter(|_| paid) {
                return Ok(Err(stop));
            }
            let answer = self
                .api
                .repository(self.installation, owner, name, retry.deadline());
            if paid && !crate::api::client::expired_before_send(&answer) {
                if self.charges_run {
                    self.governor.charge();
                }
                if let Some(left) = &mut self.repository_budget {
                    *left = left.saturating_sub(1);
                }
                self.rest_counts.count_repository();
            }
            let error = match answer {
                Ok(read) => return Ok(Ok(read)),
                Err(error) => error,
            };
            if let Some(refusal) = error.downcast_ref::<Throttled>() {
                if !self
                    .governor
                    .discovery_pause(self.installation, refusal, retried)
                {
                    return Ok(if paid {
                        Err(Stop::Throttled)
                    } else {
                        Ok(refused())
                    });
                }
                retried = true;
                retry.restart_deadline();
                continue;
            }
            match retry.again(self.api.transient_retries(), error, true) {
                Ok(_) => {}
                Err(error) if error.is::<Gateway>() => {
                    return Ok(Ok(RepositoryRead::Unanswered(error.to_string())));
                }
                Err(error) => return Err(error),
            }
        }
    }

    /// Sends a pre-pass query under the run's shared secondary-limit state.
    pub(super) fn graphql(&mut self, request: &Value) -> Result<Value> {
        self.graphql_retry(request, None, false, false)
    }

    /// Sends the query before the hello as [`Self::graphql`] does, with the transport's three
    /// tries after answers lost in transit and a second send after the rate limit the governor
    /// waits out, as any read has, but with tries of its own: the answers it loses do not spend
    /// the tries the run's later reads have, so each read after it has the tries it has before
    /// the change. The rate limit it waits out is the run's one wait, as the one the pre-pass
    /// query of the same repositories waits out before the change. A refused token ends it: the
    /// token secret is not read again for it and it is not sent again. It takes at most four
    /// sends, since a second rate limit in a run stops the run.
    pub(super) fn graphql_before_hello(&mut self, request: &Value) -> Result<Value> {
        self.graphql_retry(request, None, false, true)
    }

    /// Charges each fact query immediately before sending it.
    pub(super) fn graphql_fact(
        &mut self,
        request: &Value,
        budget: &mut FactsBudget,
    ) -> Result<Value> {
        self.graphql_retry(request, Some(budget), false, false)
    }

    pub(super) fn graphql_items(
        &mut self,
        request: &Value,
        budget: &mut FactsBudget,
    ) -> Result<Value> {
        self.graphql_retry(request, Some(budget), true, false)
    }

    /// Sends `request`, as [`Self::graphql`], [`Self::graphql_before_hello`], a fact query
    /// (`budget`) or an item query (`item_query`) sends it. A pre-pass query GitHub refuses with
    /// its GraphQL rate limit spent (remaining 0), or answers with the error a spent limit gives
    /// ([`rate_limited`]), ends the pre-pass's queries with the installation's token: the run
    /// sends no later one, since GitHub refuses each until the limit resets.
    fn graphql_retry(
        &mut self,
        request: &Value,
        mut budget: Option<&mut FactsBudget>,
        item_query: bool,
        before_hello: bool,
    ) -> Result<Value> {
        let prepass = budget.is_none() && !item_query;
        let own = RetryRun::new();
        if before_hello && self.api.transient_retries().exhausted() {
            own.exhaust();
        }
        let api = self.api;
        let tries = if before_hello {
            &own
        } else {
            api.transient_retries()
        };
        let mut retried = false;
        let mut read_again = false;
        let mut retry = RetryRead::default();
        loop {
            if self.globally_stopped() {
                bail!("GitHub reads stopped after a secondary rate limit");
            }
            if prepass && self.governor.graphql_spent.contains(&self.installation) {
                bail!(
                    "GitHub's GraphQL rate limit for installation {} is spent (remaining 0); the run sends it no more pre-pass queries",
                    self.installation
                );
            }
            if budget.as_ref().is_some_and(|budget| budget.0 == 0) {
                return Err(anyhow::Error::new(FactBudgetExhausted));
            }
            let answer = self
                .api
                .graphql(self.installation, request, retry.deadline());
            if !crate::api::client::expired_before_send(&answer) {
                if let Some(budget) = budget.as_deref_mut() {
                    let _ = budget.spend();
                }
                self.graphql_items += u32::from(item_query);
            }
            match answer {
                Ok(answer) => {
                    if prepass && rate_limited(&answer) {
                        self.governor.graphql_spent.insert(self.installation);
                    }
                    return Ok(answer);
                }
                Err(error) if error.downcast_ref::<Unauthorized>().is_some() => {
                    if before_hello {
                        return Err(error);
                    }
                    if read_again {
                        return Err(error.context("GitHub refused the newest token too, after the token secret was read again"));
                    }
                    if budget.as_ref().is_some_and(|budget| budget.0 == 0) {
                        return Err(error.context(FactBudgetExhausted));
                    }
                    self.api
                        .read_tokens_again()
                        .with_context(|| format!("{error:#}"))?;
                    read_again = true;
                    retry.restart_deadline();
                }
                Err(error) => {
                    let Some(refusal) = error.downcast_ref::<Throttled>() else {
                        let allowed = budget.as_ref().is_none_or(|budget| budget.0 > 0);
                        if retry.again(tries, error, allowed)? {
                            continue;
                        }
                        return Err(anyhow::Error::new(FactBudgetExhausted));
                    };
                    if prepass && refusal.remaining == Some(0) {
                        self.governor.graphql_spent.insert(self.installation);
                    }
                    if refusal.remaining != Some(0)
                        && budget.as_ref().is_some_and(|budget| budget.0 == 0)
                    {
                        self.governor.refused_without_retry(
                            refusal,
                            UnreadReason::RestThrottled,
                            "the run has no budget to retry",
                        );
                        return Err(error.context(FactBudgetExhausted));
                    }
                    if !self
                        .governor
                        .pause(refusal, retried, UnreadReason::RestThrottled)
                    {
                        return Err(error);
                    }
                    retried = true;
                    retry.restart_deadline();
                }
            }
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
        match self.page(&first, 0, false)? {
            Ok(opening) => self.backward_after(first, opening),
            Err(stop) => Ok((Vec::new(), Some(stop))),
        }
    }

    /// [`Reader::backward`], for a listing whose first page may answer `404`, which comes back
    /// as `None`.
    pub(super) fn backward_unless_missing(
        &mut self,
        first: String,
    ) -> Result<Option<(Vec<Value>, Option<Stop>)>> {
        match self.page(&first, 0, true)? {
            Ok(opening) if opening.kind == PageKind::Missing => Ok(None),
            Ok(opening) => self.backward_after(first, opening).map(Some),
            Err(stop) => Ok(Some((Vec::new(), Some(stop)))),
        }
    }

    /// The rest of a listing read backward ([`Reader::backward`]) once its page 1, `opening`, is
    /// read.
    fn backward_after(
        &mut self,
        first: String,
        opening: Page,
    ) -> Result<(Vec<Value>, Option<Stop>)> {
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
    /// Each sent attempt counts against both budgets, including transient retries and a
    /// retry after reloading an unauthorized token. If a budget prevents a retry, the
    /// stream keeps its finished prefix and defers the request.
    pub(super) fn page(
        &mut self,
        url: &str,
        needed: u32,
        missing_ok: bool,
    ) -> Result<Result<Page, Stop>> {
        if let Some(stop) = self.rest_blocked() {
            return Ok(Err(stop));
        }
        if needed > 0 {
            if self.governor.budget <= needed {
                return Ok(Err(Stop::Truncated { repository: false }));
            }
            if self.repository_budget.is_some_and(|left| left <= needed) {
                return Ok(Err(Stop::Truncated { repository: true }));
            }
        }
        let mut retry = RetryRead::default();
        let mut read_again = false;
        let mut retried = false;
        let page = loop {
            let refusal = match self.paid_page(url, retry.deadline()) {
                Ok(page) => {
                    if let PageKind::Throttled(refusal) = page.kind {
                        self.governor.observe_rate(
                            self.installation,
                            refusal.resource.as_deref().unwrap_or(REST_RESOURCE),
                            refusal.remaining,
                        );
                        refusal
                    } else {
                        self.governor.observe(self.installation, &page);
                        break page;
                    }
                }
                Err(error) if error.downcast_ref::<Throttled>().is_some() => {
                    let refusal = error.downcast::<Throttled>()?;
                    self.governor
                        .observe_rate(self.installation, REST_RESOURCE, refusal.remaining);
                    refusal
                }
                Err(error) if self.governor.budget == 0 && transient(&error).is_none() => {
                    return Err(error);
                }
                Err(error) if !read_again && error.is::<Unauthorized>() => {
                    if self.repository_budget == Some(0) {
                        return Ok(Err(Stop::RepositoryBudget));
                    }
                    self.api
                        .read_tokens_again()
                        .with_context(|| format!("{error:#}"))?;
                    read_again = true;
                    retry.restart_deadline();
                    continue;
                }
                Err(error) if read_again && error.downcast_ref::<Unauthorized>().is_some() => {
                    return Err(error.context("GitHub refused the newest token too, after the token secret was read again"));
                }
                Err(error) => {
                    let stop = self.rest_blocked();
                    retry.again(self.api.transient_retries(), error, stop.is_none())?;
                    if let Some(stop) = stop {
                        return Ok(Err(stop));
                    }
                    continue;
                }
            };

            if refusal.remaining != Some(0) {
                if let Some(stop) = self.rest_blocked() {
                    if matches!(stop, Stop::RepositoryBudget) {
                        let waited =
                            self.governor
                                .pause(&refusal, retried, UnreadReason::RestThrottled);
                        return Ok(Err(if waited { stop } else { Stop::Throttled }));
                    }
                    let why = match stop {
                        Stop::RateLimit => "GitHub's remaining rate limit is low",
                        _ => "the run has no budget to retry",
                    };
                    self.governor
                        .refused_without_retry(&refusal, UnreadReason::RestThrottled, why);
                    return Ok(Err(stop));
                }
            }
            if !self
                .governor
                .pause(&refusal, retried, UnreadReason::RestThrottled)
            {
                return Ok(Err(Stop::Throttled));
            }
            retried = true;
            retry.restart_deadline();
        };
        match page.kind {
            PageKind::Throttled(_) => Ok(Err(Stop::Throttled)),
            PageKind::Missing if !missing_ok => Err(RepositoryReadMissing(url.to_owned()).into()),
            PageKind::DiffUnavailable if !missing_ok => {
                bail!("GitHub answered 422, it cannot generate the comparison's diff, to GET {url}")
            }
            PageKind::Items | PageKind::Missing | PageKind::DiffUnavailable => Ok(Ok(page)),
        }
    }

    fn paid_page(&mut self, url: &str, deadline: std::time::Instant) -> Result<Page> {
        let answer = self.api.get(self.installation, url, deadline);
        if !crate::api::client::expired_before_send(&answer) {
            if self.charges_run {
                self.governor.charge();
            }
            if let Some(left) = &mut self.repository_budget {
                *left = left.saturating_sub(1);
                self.rest_counts.charge(url);
            }
        }
        answer
    }
}

/// A 404 from a repository read whose caller does not accept a missing resource.
#[derive(Debug)]
pub(super) struct RepositoryReadMissing(String);

impl fmt::Display for RepositoryReadMissing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GitHub answered 404 Not Found, to GET {}", self.0)
    }
}

impl std::error::Error for RepositoryReadMissing {}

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

/// Reads `item`, an issue or pull request no feed of this run lists, as [`follow_issue`] reads
/// one the feed lists: its comments changed at or after `since`, and for a pull request its
/// reviews and the review comments changed since then, each listing read whole or from a single
/// filtered page. Returns why it stopped, when it did not finish them.
pub(super) fn follow_item<C: GithubApi + ?Sized>(
    repo: &Repo,
    request: &FetchRequest,
    item: &Value,
    since: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
    collected: &mut Collected,
) -> Result<Option<Stop>> {
    follow_issue(
        repo,
        request,
        item,
        since,
        reader,
        collected,
        &CommentSource::Item,
    )
}

/// Reads one issue's comments and, for a pull request, its reviews and review comments.
/// Returns why it stopped, when it did not finish them.
///
/// Comment listings use a single filtered page when possible, and otherwise the whole listing.
/// Only comments changed at or after `stored` become records. Reviews are listed whole: one
/// submitted more than [`HISTORY_MARGIN`] before `stored` is named as history
/// ([`Collected::history`]).
fn follow_issue<C: GithubApi + ?Sized>(
    repo: &Repo,
    request: &FetchRequest,
    item: &Value,
    stored: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
    collected: &mut Collected,
    source: &CommentSource,
) -> Result<Option<Stop>> {
    let scheme = &request.source.scheme;
    let window_end = request.window_end;
    let Some(number) = item.get("number").and_then(Value::as_u64) else {
        return Ok(None);
    };
    let base = api_base();
    let pull = item.get("pull_request").is_some();
    for kind in [
        FollowKind::IssueComment(number),
        FollowKind::Review(number),
        FollowKind::ReviewComment(number),
    ] {
        if !pull && !matches!(kind, FollowKind::IssueComment(_)) {
            break;
        }
        if let CommentSource::Repository(comments) = source {
            let class = match kind {
                FollowKind::IssueComment(_) => Some(CommentKind::Issue),
                FollowKind::ReviewComment(_) => Some(CommentKind::Inline),
                FollowKind::Review(_) => None,
            };
            if let Some(class) = class {
                for (_, item) in comments
                    .items
                    .get(&number)
                    .into_iter()
                    .flatten()
                    .filter(|(kind, _)| *kind == class)
                {
                    push_built(collected, kind.build(item, repo, scheme, window_end));
                }
                continue;
            }
        }
        let (url, paging) = match kind {
            FollowKind::IssueComment(_) => {
                (issue_comments_url(&base, repo, number), Paging::Backward)
            }
            FollowKind::Review(_) => (pull_reviews_url(&base, repo, number), Paging::Forward),
            FollowKind::ReviewComment(_) => (
                pull_review_comments_url(&base, repo, number),
                Paging::Backward,
            ),
        };
        let step = FollowUp {
            url,
            kind,
            paging,
            base: &base,
            repo,
        };
        let (items, halted) = read_follow_up(&step, stored, reader)?;
        if matches!(source, CommentSource::Item)
            && items.iter().any(|item| !of_item(item, repo, number))
        {
            return Err(anyhow::Error::new(Moved));
        }
        for item in items
            .iter()
            .filter(|item| !step.kind.stored_before(item, stored))
        {
            let built = step.kind.build(item, repo, scheme, window_end);
            // Reviews are listed whole, so one can have been submitted long before `stored`.
            if let Built::Record(record) = &built {
                if is_history(record.ts, stored) {
                    collected.history.insert(record.pointer.clone());
                }
            }
            push_built(collected, built);
        }
        if halted.is_some() {
            return Ok(halted);
        }
    }
    Ok(None)
}

/// A listing of an item's comments or reviews answered one of another item: GitHub follows an
/// item that moved, or a repository renamed, to where it is now, which can be a private
/// repository, so nothing of the item may be stored. The caller reads the item again on the next
/// run, whose own read of it decides whether it is gone.
#[derive(Debug)]
pub(super) struct Moved;

impl fmt::Display for Moved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("GitHub answered a comment or review of another item")
    }
}

impl std::error::Error for Moved {}

/// Whether `object`, a comment or review GitHub listed for item `number` of `repo`, says it is
/// one of that item: its `url`, `issue_url` and `pull_request_url`, those it has, name `repo`,
/// and the last two name `number`.
fn of_item(object: &Value, repo: &Repo, number: u64) -> bool {
    let place = format!("/repos/{}/{}/", repo.owner, repo.name).to_ascii_lowercase();
    let end = format!("/{number}");
    ["url", "issue_url", "pull_request_url"]
        .iter()
        .all(|field| {
            object
                .get(*field)
                .and_then(Value::as_str)
                .is_none_or(|address| {
                    let address = address.to_ascii_lowercase();
                    address.contains(&place) && (*field == "url" || address.ends_with(&end))
                })
        })
}

/// Reads changed comments when they fit in one answer. A paged filtered listing is discarded,
/// then the whole listing is read backward; reviews are always read whole forward.
fn read_follow_up<C: GithubApi + ?Sized>(
    step: &FollowUp<'_>,
    stored: DateTime<Utc>,
    reader: &mut Reader<'_, C>,
) -> Result<(Vec<Value>, Option<Stop>)> {
    let since = stored
        .checked_sub_signed(chrono::Duration::seconds(1))
        .context("comment cursor cannot be moved back one second")?;
    let since = rfc3339(since);
    let url = match &step.kind {
        FollowKind::IssueComment(number) => {
            issue_comments_since_url(step.base, step.repo, *number, &since)
        }
        FollowKind::ReviewComment(number) => {
            pull_review_comments_since_url(step.base, step.repo, *number, &since)
        }
        FollowKind::Review(_) => return reader.drain(step.url.clone(), &no_reserve, step.paging),
    };
    match reader.page(&url, 0, false)? {
        Ok(page) if page.next.is_none() => Ok((page.items, None)),
        Ok(_) => reader.drain(step.url.clone(), &no_reserve, Paging::Backward),
        Err(reason) => Ok((Vec::new(), Some(reason))),
    }
}

/// How long before the time an item is read from a message must have been written to be
/// history. A run that reads an item changed after the window end holds the item's text for a
/// later window, yet moves the item's read point, or its repository's cursor, to the window end,
/// so a text or review written shortly before that point can be one no window delivered. A day
/// covers a text held for one window or a few; one held until its opening is further than that
/// from the next read point, after an outage or by a change in every gap, is history.
pub(super) const HISTORY_MARGIN: chrono::Duration = chrono::Duration::days(1);

/// Whether a message written at `written`, of an item read from `since`, is history: written
/// more than [`HISTORY_MARGIN`] before then.
pub(super) fn is_history(written: DateTime<Utc>, since: DateTime<Utc>) -> bool {
    written
        .checked_add_signed(HISTORY_MARGIN)
        .is_some_and(|margin_end| margin_end < since)
}

/// Pushes `built`, the record of `item`, an issue or pull request read from `since`, and names it
/// as history when the item was opened more than [`HISTORY_MARGIN`] before then: a deleted
/// branch or a new label moves its `updated_at` as an edit of its text does, so its text cannot
/// be told new.
pub(super) fn push_item(
    collected: &mut Collected,
    built: Built,
    item: &Value,
    since: DateTime<Utc>,
) {
    if let Built::Record(record) = &built {
        if item_time(item, "created_at").is_some_and(|opened| is_history(opened, since)) {
            collected.history.insert(record.pointer.clone());
        }
    }
    push_built(collected, built);
}

/// Keeps what one item became in `collected`: its record, or one more item held past the
/// window end for a later window.
pub(super) fn push_built(collected: &mut Collected, built: Built) {
    match built {
        Built::Record(record) => collected.records.push(*record),
        Built::Held => collected.held += 1,
        Built::Skip => {}
    }
}

/// One follow-up listing an issue needs after the issues feed.
struct FollowUp<'a> {
    url: String,
    kind: FollowKind,
    paging: Paging,
    base: &'a str,
    repo: &'a Repo,
}

/// The kind of a follow-up listing, which decides how its items become records.
enum FollowKind {
    IssueComment(u64),
    Review(u64),
    ReviewComment(u64),
}

impl FollowKind {
    fn build(&self, item: &Value, repo: &Repo, scheme: &str, window_end: DateTime<Utc>) -> Built {
        match self {
            Self::IssueComment(number) => comment_built(item, repo, scheme, *number, window_end),
            Self::Review(number) => review_built(item, repo, scheme, *number, window_end),
            Self::ReviewComment(number) => {
                review_comment_built(item, repo, scheme, *number, window_end)
            }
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
    RepositoryBudget,
    /// The issues feed stopped while the budget could still pay for its issues' follow-ups.
    Truncated {
        repository: bool,
    },
    RateLimit,
    Throttled,
    CommentCoverage,
    CommentScanLimit {
        repository: bool,
        requests: u32,
        single_second: bool,
    },
}

/// What a request waits on when a stream's stop leaves its facts unread.
impl From<Stop> for Wait {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Budget | Stop::RepositoryBudget | Stop::Truncated { .. } => Self::RestBudget,
            Stop::RateLimit => Self::RestRateLimit,
            Stop::Throttled => Self::RestThrottled,
            Stop::CommentCoverage => Self::CommentCoverage,
            Stop::CommentScanLimit { .. } => Self::CommentScanLimit,
        }
    }
}

impl Stop {
    pub(super) const fn count_reason(self) -> &'static str {
        match self {
            Self::Budget | Self::Truncated { repository: false } => "run-budget",
            Self::RepositoryBudget | Self::Truncated { repository: true } => "repository-budget",
            Self::RateLimit => "rest-rate-limit",
            Self::Throttled => "rest-throttled",
            Self::CommentCoverage => "comment-coverage",
            Self::CommentScanLimit { .. } => "comment-scan-limit",
        }
    }

    /// Says why `stream` stopped, and where the next fetch continues: from `resume` when the
    /// run moved the feed on, or from the cursor it was given otherwise.
    fn warning(self, stream: &str, resume: Option<&str>) -> String {
        let why = match self {
            Self::Budget => "the run's request budget ran out",
            Self::RepositoryBudget => "the repository's request budget ran out",
            Self::Truncated { repository: false } => {
                "the run's request budget does not cover the rest of its issues"
            }
            Self::Truncated { repository: true } => {
                "the repository's request budget does not cover the rest of its issues"
            }
            Self::RateLimit => "GitHub's remaining rate limit is low",
            Self::Throttled => "GitHub refused the request to protect its rate limit",
            Self::CommentCoverage => {
                "repository-comment-coverage-incomplete: GitHub did not establish comment coverage"
            }
            Self::CommentScanLimit {
                repository,
                requests,
                single_second,
            } => {
                let budget = if repository { "repository" } else { "run" };
                let scope = if single_second {
                    " while checking one comment second; if this second cannot fit, it stays held"
                } else {
                    ""
                };
                return format!("{stream}: comment-scan-limit: the {budget} budget ran out after {requests} paid comment requests{scope}; its cursor is held for the next fetch");
            }
        };
        resume.map_or_else(
            || format!("{stream}: {why}; its cursor is held for the next fetch"),
            |resume| format!("{stream}: {why}; the next fetch continues from {resume}"),
        )
    }

    /// Whether the whole-run budget stopped the stream, so the next run rotates to it.
    pub(super) const fn spent_the_budget(self) -> bool {
        matches!(
            self,
            Self::Budget
                | Self::Truncated { repository: false }
                | Self::CommentScanLimit {
                    repository: false,
                    ..
                }
        )
    }
}

/// The rate-limit resource GitHub counts a REST request against, and names when an answer
/// carries no `X-RateLimit-Resource`.
const REST_RESOURCE: &str = "core";

pub(super) const SECONDARY_WAIT: Duration = Duration::from_secs(60);
pub(super) const MAX_WAIT: Duration = Duration::from_secs(60);

/// The wait for a secondary limit, unless it is a spent primary limit or too long for a run.
pub(super) fn secondary_wait(
    retry_after: Option<Duration>,
    remaining: Option<u32>,
) -> Option<Duration> {
    if remaining == Some(0) {
        return None;
    }
    let wait = retry_after.unwrap_or(SECONDARY_WAIT);
    (wait <= MAX_WAIT).then_some(wait)
}

/// Whether a GraphQL answer says the installation's GraphQL rate limit is spent. GitHub answers
/// a query past that limit with a `200` that carries an error of type `RATE_LIMITED`, beside
/// `x-ratelimit-remaining: 0` (GitHub's "Rate limits and query limits for the GraphQL API",
/// "Exceeding the rate limit"). The client reads such a `200` as an answer and keeps only its
/// body; a `200` that names a secondary rate limit it reads as a refusal instead.
fn rate_limited(answer: &Value) -> bool {
    answer
        .get("errors")
        .and_then(Value::as_array)
        .is_some_and(|errors| {
            errors
                .iter()
                .any(|error| error.get("type").and_then(Value::as_str) == Some("RATE_LIMITED"))
        })
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Limited {
    #[default]
    None,
    Paused,
    Stopped(UnreadReason),
}

/// The secondary-limit state carried by all GitHub operations of one fetch.
#[derive(Default)]
pub(crate) struct RunLimit {
    limited: Limited,
}

impl RunLimit {
    pub(crate) fn stopped(&self) -> bool {
        matches!(self.limited, Limited::Stopped(_))
    }

    pub(super) fn govern<T>(
        &mut self,
        budget: u32,
        floor: u32,
        run: impl FnOnce(&mut Governor) -> Result<T>,
    ) -> Result<T> {
        let mut governor = Governor::new(budget, floor);
        governor.limited = std::mem::take(&mut self.limited);
        let result = run(&mut governor);
        self.limited = governor.limited;
        result
    }
}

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
    limited: Limited,
    /// The installations whose GraphQL rate limit a pre-pass query found spent (remaining 0):
    /// the run sends no later pre-pass query with their tokens ([`Reader::graphql`]).
    graphql_spent: BTreeSet<u64>,
    /// Sleeps out the run's rate-limit waits and its merge-state pause: `std::thread::sleep` in
    /// a run. A test's governor records them instead, so the test reads which were taken without
    /// a clock. This does not include pauses for transient read failures.
    sleep: Box<dyn FnMut(Duration)>,
}

impl Governor {
    pub(super) fn new(budget: u32, floor: u32) -> Self {
        Self::with_sleep(budget, floor, std::thread::sleep)
    }

    /// A governor that sleeps each wait with `sleep`.
    pub(super) fn with_sleep(
        budget: u32,
        floor: u32,
        sleep: impl FnMut(Duration) + 'static,
    ) -> Self {
        Self {
            budget,
            floor,
            remaining: BTreeMap::new(),
            limited: Limited::None,
            graphql_spent: BTreeSet::new(),
            sleep: Box::new(sleep),
        }
    }

    fn limit(&self) -> Limited {
        self.limited
    }

    fn set_limit(&mut self, limited: Limited) {
        self.limited = limited;
    }

    /// Why the next REST request for `installation` must not be sent, or `None` when it may.
    fn blocked(&self, installation: u64) -> Option<Stop> {
        if matches!(self.limit(), Limited::Stopped(_)) {
            return Some(Stop::Throttled);
        }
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

    fn discovery_pause(&mut self, installation: u64, refusal: &Throttled, retried: bool) -> bool {
        if refusal.remaining == Some(0) {
            self.observe_rate(installation, REST_RESOURCE, refusal.remaining);
        }
        self.pause(refusal, retried, UnreadReason::RestThrottled)
    }

    /// Records a secondary refusal that cannot be retried, without sleeping.
    fn refused_without_retry(&mut self, refusal: &Throttled, reason: UnreadReason, why: &str) {
        if self.limit() == Limited::None
            && secondary_wait(refusal.retry_after, refusal.remaining).is_some()
        {
            let retry = refusal.retry_after.map_or_else(
                || "none".to_owned(),
                |value| format!("{} s", value.as_secs()),
            );
            eprintln!("github: GitHub limited the request rate without a retry ({}, retry-after {}); {why}", refusal.status, retry);
            self.set_limit(Limited::Paused);
        } else {
            self.pause(refusal, false, reason);
        }
    }

    /// Handles a rate refusal; returns true only when the refused request may be retried.
    fn pause(&mut self, refusal: &Throttled, retried: bool, reason: UnreadReason) -> bool {
        if refusal.remaining == Some(0) && !retried {
            eprintln!("github: GitHub limited the request rate: the installation's budget is spent ({}, remaining 0); the source sends this installation no request until the budget resets", refusal.status);
            return false;
        }
        let wait = secondary_wait(refusal.retry_after, refusal.remaining);
        let retry = refusal.retry_after.map_or_else(
            || "none".to_owned(),
            |value| format!("{} s", value.as_secs()),
        );
        if self.limit() == Limited::None {
            if let Some(wait) = wait {
                let until = chrono::Utc::now()
                    + chrono::TimeDelta::seconds(i64::try_from(wait.as_secs()).unwrap_or(60));
                eprintln!("github: GitHub limited the request rate ({}, retry-after {}); the source waits until {}Z before sending another request", refusal.status, retry, until.format("%H:%M:%S"));
                self.set_limit(Limited::Paused);
                (self.sleep)(wait);
                return true;
            }
        }
        if !matches!(self.limit(), Limited::Stopped(_)) {
            let why = if wait.is_none() && refusal.remaining != Some(0) {
                "over the 60 s a run waits"
            } else {
                "again"
            };
            eprintln!("github: GitHub limited the request rate {why} ({}, retry-after {}); the run sends no more GitHub requests, and each stream it did not finish holds its cursor", refusal.status, retry);
            self.set_limit(Limited::Stopped(reason));
        }
        false
    }

    /// Charges one request against the budget.
    fn charge(&mut self) {
        self.budget = self.budget.saturating_sub(1);
    }

    /// Learns the rate limit of the installation and resource a page was counted against.
    fn observe(&mut self, installation: u64, page: &Page) {
        self.observe_rate(
            installation,
            page.rate_resource.as_deref().unwrap_or(REST_RESOURCE),
            page.rate_remaining,
        );
    }

    fn observe_rate(&mut self, installation: u64, resource: &str, remaining: Option<u32>) {
        if let Some(remaining) = remaining {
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
