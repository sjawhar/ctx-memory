//! Repository-wide comment reads use time boundaries, not mutable page offsets.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use serde_json::Value;

use crate::api::github::{api_base, PageKind, Repo};
use crate::exclude::Exclusion;

use super::collect::{Reader, Stop};
use super::cursor_state::rfc3339;
use super::records::{item_time, PAGE_SIZE};
use super::GithubApi;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Kind {
    Issue,
    Inline,
}

impl Kind {
    const fn path(self) -> &'static str {
        match self {
            Self::Issue => "issues",
            Self::Inline => "pulls",
        }
    }

    const fn parent_field(self) -> &'static str {
        match self {
            Self::Issue => "issue_url",
            Self::Inline => "pull_request_url",
        }
    }
}

#[derive(Default)]
pub(super) struct Comments {
    pub(super) items: BTreeMap<u64, Vec<(Kind, Value)>>,
    late: BTreeSet<(Kind, u64)>,
}

pub(super) enum Read {
    Complete(Comments),
    Stopped(Hold, Stop),
    Fallback(Hold),
}

#[derive(Clone, Copy)]
pub(super) struct Hold {
    pub(super) second: DateTime<Utc>,
    pub(super) fallback_count: Option<usize>,
}

impl Hold {
    pub(super) const fn at(second: DateTime<Utc>) -> Self {
        Self {
            second,
            fallback_count: None,
        }
    }
}

pub(super) fn read<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    stored: DateTime<Utc>,
    end: DateTime<Utc>,
    scheme: &str,
    exclusion: &Exclusion,
) -> Result<Read> {
    let base = api_base();
    let repository = format!("{}/{}", repo.owner, repo.name);
    let path = format!("{base}/repos/{repository}");
    let numeric_path = format!("{base}/repositories/{}", repo.id);
    let mut found = Comments::default();
    let start = reader.remaining_run_budget();
    for kind in [Kind::Issue, Kind::Inline] {
        let endpoint = format!("{}/{}/comments", path, kind.path());
        let mut lower = stored;
        let mut continuation = false;
        loop {
            let Some(url) = url(&endpoint, lower) else {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            };
            let page = match read_page(reader, &url, lower, kind, &path, &numeric_path)? {
                Ok(page) => page,
                Err(stop) => return Ok(scan_stopped(reader, start, lower, stop, false)),
            };
            if continuation && page.rows.is_empty() {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            }
            let Some(boundary) = page.boundary(end) else {
                found.add(
                    page.rows.into_iter().filter(|row| row.time >= lower),
                    kind,
                    &repository,
                    scheme,
                    exclusion,
                    end,
                );
                break;
            };
            let second = lower.trunc_subsecs(0);
            if boundary > second {
                // Rows in the last second are not proved by this page. Read that second again
                // from its beginning, even when the old last row was edited or deleted.
                found.add(
                    page.rows
                        .into_iter()
                        .take_while(|row| row.time < boundary)
                        .filter(|row| row.time >= lower),
                    kind,
                    &repository,
                    scheme,
                    exclusion,
                    end,
                );
                lower = boundary;
                continuation = true;
                continue;
            }
            let Some(after) = second.checked_add_signed(TimeDelta::seconds(1)) else {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            };
            // Until the second ends, a new comment can enter it between the two passes.
            if after > Utc::now() {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            }
            let count = page.rows.len();
            let rows = match verify_second(reader, &url, second, kind, &path, &numeric_path) {
                Ok(Ok(Some(rows))) => rows,
                Ok(Ok(None) | Err(Stop::CommentCoverage)) => {
                    return Ok(Read::Fallback(Hold {
                        second,
                        fallback_count: Some(count),
                    }));
                }
                Ok(Err(stop)) => return Ok(scan_stopped(reader, start, lower, stop, true)),
                Err(error) => return Err(error),
            };
            found.add(
                rows.into_values()
                    .filter(|row| row.time >= lower && row.time < after),
                kind,
                &repository,
                scheme,
                exclusion,
                end,
            );
            if after > end {
                break;
            }
            lower = after;
            continuation = false;
        }
    }
    found.keep_latest();
    found.capture(reader, repo);
    Ok(Read::Complete(found))
}

fn scan_stopped<C: GithubApi + ?Sized>(
    reader: &Reader<'_, C>,
    start: u32,
    lower: DateTime<Utc>,
    stop: Stop,
    single_second: bool,
) -> Read {
    let stop = match stop {
        Stop::Budget | Stop::RepositoryBudget => Stop::CommentScanLimit {
            repository: matches!(stop, Stop::RepositoryBudget),
            requests: start - reader.remaining_run_budget(),
            single_second,
        },
        other => other,
    };
    Read::Stopped(Hold::at(lower), stop)
}

impl Comments {
    fn capture<C: GithubApi + ?Sized>(&self, reader: &Reader<'_, C>, repo: &Repo) {
        use super::capture::Part;
        for (&number, rows) in &self.items {
            for (kind, item) in rows {
                let part = match kind {
                    Kind::Issue => Part::Discussion,
                    Kind::Inline => Part::Inline,
                };
                reader.capture(repo, part, Some(number), item);
            }
        }
    }

    fn keep_latest(&mut self) {
        for rows in self.items.values_mut() {
            let key = |(kind, row): &(Kind, Value)| (*kind, row.get("id").and_then(Value::as_u64));
            rows.retain(|row| {
                let (kind, id) = key(row);
                id.is_some_and(|id| !self.late.contains(&(kind, id)))
            });
            rows.sort_unstable_by(|left, right| {
                key(left).cmp(&key(right)).then_with(|| {
                    item_time(&right.1, "updated_at").cmp(&item_time(&left.1, "updated_at"))
                })
            });
            rows.dedup_by_key(|row| key(row));
        }
        self.items.retain(|_, rows| !rows.is_empty());
    }

    pub(super) fn held(&self) -> usize {
        self.late.len()
    }

    fn add(
        &mut self,
        rows: impl IntoIterator<Item = Row>,
        kind: Kind,
        repository: &str,
        scheme: &str,
        exclusion: &Exclusion,
        end: DateTime<Utc>,
    ) {
        for row in rows {
            if super::collect::excludes_issue(exclusion, scheme, repository, row.parent) {
                continue;
            }
            if row.time > end {
                self.late.insert((kind, row.id));
            } else {
                self.items
                    .entry(row.parent)
                    .or_default()
                    .push((kind, row.value));
            }
        }
    }
}

struct Row {
    id: u64,
    parent: u64,
    time: DateTime<Utc>,
    value: Value,
}

struct CommentPage {
    rows: Vec<Row>,
    next: Option<String>,
}

impl CommentPage {
    fn boundary(&self, end: DateTime<Utc>) -> Option<DateTime<Utc>> {
        let last = self.rows.last()?.time;
        (self.next.is_some() && last <= end).then_some(last.trunc_subsecs(0))
    }
}

fn url(endpoint: &str, lower: DateTime<Utc>) -> Option<String> {
    let since = lower.checked_sub_signed(TimeDelta::seconds(1))?;
    let since = crate::api::client::percent_encode(&rfc3339(since));
    Some(format!(
        "{endpoint}?sort=updated&direction=asc&since={since}&per_page={PAGE_SIZE}"
    ))
}

fn read_page<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    url: &str,
    lower: DateTime<Utc>,
    kind: Kind,
    path: &str,
    numeric_path: &str,
) -> Result<Result<CommentPage, Stop>> {
    let page = match reader.page(url, 0, true) {
        Ok(Ok(page)) if page.kind == PageKind::Items && !page.incomplete_listing => page,
        Ok(Err(stop)) => return Ok(Err(stop)),
        Ok(Ok(_)) => return Ok(Err(Stop::CommentCoverage)),
        Err(error) => return Err(error),
    };
    let Some(earliest) = lower
        .trunc_subsecs(0)
        .checked_sub_signed(TimeDelta::seconds(1))
    else {
        return Ok(Err(Stop::CommentCoverage));
    };
    let mut rows = Vec::with_capacity(page.items.len());
    let mut previous = None;
    for value in page.items {
        let reference = value.get(kind.parent_field()).and_then(Value::as_str);
        let parent = reference.and_then(|reference| {
            let tail = reference
                .strip_prefix(path)
                .or_else(|| reference.strip_prefix(numeric_path))?;
            let (collection, number) = tail.strip_prefix('/')?.split_once('/')?;
            (collection == kind.path())
                .then(|| number.parse::<u64>().ok())
                .flatten()
        });
        let time = item_time(&value, "updated_at");
        let id = value.get("id").and_then(Value::as_u64);
        let (Some(parent), Some(time), Some(id)) = (parent, time, id) else {
            return Ok(Err(Stop::CommentCoverage));
        };
        if time < earliest || previous.is_some_and(|prior| time < prior) {
            return Ok(Err(Stop::CommentCoverage));
        }
        previous = Some(time);
        // GitHub can include the exact since-second, even where the docs say "after".
        // Retain these rows for the offset proof; emit only the requested range.
        rows.push(Row {
            id,
            parent,
            time,
            value,
        });
    }
    let Some(current) = offset(url, url, path, numeric_path, kind) else {
        return Ok(Err(Stop::CommentCoverage));
    };
    let next = page
        .next
        .as_deref()
        .map(|link| offset(url, link, path, numeric_path, kind));
    let last = page
        .last
        .as_deref()
        .map(|link| offset(url, link, path, numeric_path, kind));
    if next.is_some_and(|next| next != current.checked_add(1) || rows.is_empty())
        || last.is_some_and(|last| {
            last.is_none_or(|last| {
                if next.is_some() {
                    last <= current
                } else {
                    last != current
                }
            })
        })
    {
        return Ok(Err(Stop::CommentCoverage));
    }
    Ok(Ok(CommentPage {
        rows,
        next: page.next,
    }))
}

fn offset(request: &str, link: &str, path: &str, numeric_path: &str, kind: Kind) -> Option<u32> {
    let (endpoint, _) = link.split_once('?')?;
    let link = reqwest::Url::parse(link).ok()?;
    let tail = endpoint
        .strip_prefix(path)
        .or_else(|| endpoint.strip_prefix(numeric_path))?;
    let (collection, resource) = tail.strip_prefix('/')?.split_once('/')?;
    if collection != kind.path() || resource != "comments" || link.fragment().is_some() {
        return None;
    }
    let request = reqwest::Url::parse(request).ok()?;
    let mut page = None;
    let mut remaining = request
        .query_pairs()
        .filter(|(key, _)| key != "page")
        .collect::<Vec<_>>();
    for (key, value) in link.query_pairs() {
        if key == "page" {
            if page.is_some() {
                return None;
            }
            page = Some(value.parse::<u32>().ok().filter(|&n| n > 0)?);
        } else {
            let index = remaining
                .iter()
                .position(|(name, expected)| *name == key && *expected == value)?;
            remaining.swap_remove(index);
        }
    }
    remaining.is_empty().then_some(page.unwrap_or(1))
}

/// A second in the past cannot gain a comment: edits move their update time later. For each
/// pass read contiguous offsets to the first later row or EOF. Equal ID sets then also show
/// none of the first pass's returned rows left the second and shifted an unread row past it.
fn verify_second<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    url: &str,
    second: DateTime<Utc>,
    kind: Kind,
    path: &str,
    numeric_path: &str,
) -> Result<Result<Option<BTreeMap<u64, Row>>, Stop>> {
    let first = match second_pass(reader, url, second, kind, path, numeric_path)? {
        Ok(rows) => rows,
        Err(stop) => return Ok(Err(stop)),
    };
    let last = match second_pass(reader, url, second, kind, path, numeric_path)? {
        Ok(rows) => rows,
        Err(stop) => return Ok(Err(stop)),
    };
    Ok(Ok(first.keys().eq(last.keys()).then_some(last)))
}

fn second_pass<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    url: &str,
    second: DateTime<Utc>,
    kind: Kind,
    path: &str,
    numeric_path: &str,
) -> Result<Result<BTreeMap<u64, Row>, Stop>> {
    let mut rows = BTreeMap::new();
    let mut request = url.to_owned();
    let Some(after) = second.checked_add_signed(TimeDelta::seconds(1)) else {
        return Ok(Err(Stop::CommentCoverage));
    };
    for next_page in 2_u32.. {
        let page = match read_page(reader, &request, second, kind, path, numeric_path)? {
            Ok(page) => page,
            Err(stop) => return Ok(Err(stop)),
        };
        if next_page > 2 && page.rows.is_empty() {
            return Ok(Err(Stop::CommentCoverage));
        }
        let full = u64::try_from(page.rows.len()) == Ok(PAGE_SIZE);
        if page.next.is_some() && !full {
            return Ok(Err(Stop::CommentCoverage));
        }
        for row in page.rows {
            if row.time >= after {
                return Ok(Ok(rows));
            }
            if rows.insert(row.id, row).is_some() {
                return Ok(Err(Stop::CommentCoverage));
            }
        }
        if page.next.is_none() {
            return Ok(Ok(rows));
        }
        // Follow only the expected offset of this same endpoint and filter, not an arbitrary URL.
        request = format!("{url}&page={next_page}");
    }
    Ok(Err(Stop::CommentCoverage))
}
