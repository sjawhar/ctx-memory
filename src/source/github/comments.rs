//! Repository-wide comment reads use time boundaries, not mutable page offsets.

use std::collections::BTreeMap;

use anyhow::Result;
use chrono::{DateTime, SubsecRound, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::github::{api_base, PageKind, Repo};
use crate::exclude::Exclusion;

use super::collect::{Reader, Stop};
use super::cursor_state::rfc3339;
use super::records::{item_time, PAGE_SIZE};
use super::GithubApi;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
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

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Comments {
    pub(super) items: BTreeMap<u64, Vec<(Kind, Value)>>,
    late: BTreeMap<Kind, BTreeMap<u64, DateTime<Utc>>>,
    buffered_rows: usize,
    buffered_bytes: usize,
}

pub(super) enum Read {
    Complete,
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

/// Read-but-not-published comment evidence. The window and cursor still commit in the fetch.
/// The per-repository limit includes a conservative allowance for JSON index and map overhead.
pub(super) const MAX_SPOOL_ROWS: usize = 16_000;
pub(super) const MAX_SPOOL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Default, Deserialize, Serialize)]
pub(super) struct Spool {
    repository_id: Option<u64>,
    exclusion_key: String,
    end: Option<DateTime<Utc>>,
    checkpoints: [Checkpoint; 2],
    pub(super) comments: Comments,
}

#[derive(Default, Deserialize, Serialize)]
struct Checkpoint {
    /// Re-read the lower second unless it has been completely certified by the offset proof.
    next: Option<DateTime<Utc>>,
    complete: Option<DateTime<Utc>>,
    continued: bool,
}

impl Spool {
    pub(super) fn begin(
        &mut self,
        repo: &Repo,
        end: DateTime<Utc>,
        exclusion: &Exclusion,
    ) -> Result<bool> {
        let key = crate::protocol::sha256_hex(&serde_json::to_vec(exclusion.patterns())?);
        let reset = self.repository_id != Some(repo.id)
            || self.exclusion_key != key
            || self.end.is_some_and(|prior| prior > end);
        if reset {
            *self = Self {
                repository_id: Some(repo.id),
                exclusion_key: key,
                ..Self::default()
            };
        }
        self.end = Some(end);
        Ok(reset)
    }
}

pub(super) fn read<C: GithubApi + ?Sized>(
    reader: &mut Reader<'_, C>,
    repo: &Repo,
    stored: DateTime<Utc>,
    end: DateTime<Utc>,
    scheme: &str,
    exclusion: &Exclusion,
    spool: &mut Spool,
) -> Result<Read> {
    let base = api_base();
    let repository = format!("{}/{}", repo.owner, repo.name);
    let path = format!("{base}/repos/{repository}");
    let numeric_path = format!("{base}/repositories/{}", repo.id);
    let found = &mut spool.comments;
    for (kind, checkpoint) in [Kind::Issue, Kind::Inline]
        .into_iter()
        .zip(&mut spool.checkpoints)
    {
        if checkpoint.complete == Some(end) {
            continue;
        }
        let endpoint = format!("{}/{}/comments", path, kind.path());
        loop {
            let lower = checkpoint.next.unwrap_or(stored);
            let Some(url) = url(&endpoint, lower) else {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            };
            let page = match read_page(reader, &url, lower, kind, &path, &numeric_path)? {
                Ok(page) => page,
                Err(stop) => return Ok(Read::Stopped(Hold::at(lower), stop)),
            };
            if checkpoint.continued && page.rows.is_empty() {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentCoverage));
            }
            let Some(boundary) = page.boundary(end) else {
                if !found.add(
                    page.rows.into_iter().filter(|row| row.time >= lower),
                    kind,
                    &repository,
                    scheme,
                    exclusion,
                    end,
                )? {
                    return Ok(Read::Stopped(Hold::at(lower), Stop::CommentSpoolLimit));
                }
                checkpoint.finish(end);
                break;
            };
            let second = lower.trunc_subsecs(0);
            if boundary > second {
                // Rows in the last second are not proved by this page. Read that second again
                // from its beginning, even when the old last row was edited or deleted.
                if !found.add(
                    page.rows
                        .into_iter()
                        .take_while(|row| row.time < boundary)
                        .filter(|row| row.time >= lower),
                    kind,
                    &repository,
                    scheme,
                    exclusion,
                    end,
                )? {
                    return Ok(Read::Stopped(Hold::at(lower), Stop::CommentSpoolLimit));
                }
                checkpoint.next = Some(boundary);
                checkpoint.continued = true;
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
                Ok(Err(stop)) => return Ok(Read::Stopped(Hold::at(lower), stop)),
                Err(error) => return Err(error),
            };
            if !found.add(
                rows.into_values()
                    .filter(|row| row.time >= lower && row.time < after),
                kind,
                &repository,
                scheme,
                exclusion,
                end,
            )? {
                return Ok(Read::Stopped(Hold::at(lower), Stop::CommentSpoolLimit));
            }
            if after > end {
                checkpoint.finish(end);
                break;
            }
            checkpoint.next = Some(after);
            checkpoint.continued = false;
        }
    }
    found.keep_latest();
    found.capture(reader, repo);
    Ok(Read::Complete)
}

impl Checkpoint {
    fn finish(&mut self, end: DateTime<Utc>) {
        self.complete = Some(end);
        self.next = Some(end.trunc_subsecs(0));
        self.continued = false;
    }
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
                id.is_some_and(|id| {
                    !self
                        .late
                        .get(&kind)
                        .is_some_and(|late| late.contains_key(&id))
                })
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
        self.late.values().map(BTreeMap::len).sum()
    }

    fn add(
        &mut self,
        rows: impl IntoIterator<Item = Row>,
        kind: Kind,
        repository: &str,
        scheme: &str,
        exclusion: &Exclusion,
        end: DateTime<Utc>,
    ) -> Result<bool> {
        let mut pending = Vec::new();
        let mut bytes = self.buffered_bytes;
        let mut count = self.buffered_rows;
        for mut row in rows {
            if super::collect::excludes_issue(exclusion, scheme, repository, row.parent) {
                continue;
            }
            if let Some(fields) = row.value.as_object_mut() {
                // Keep only the fields used by the comment builders and the edit witness.
                fields.retain(|name, _| {
                    matches!(
                        name.as_str(),
                        "id" | "updated_at" | "created_at" | "user" | "body" | "html_url"
                    )
                });
            }
            let mut size = ByteCount(0);
            serde_json::to_writer(&mut size, &row.value)?;
            // The repository spool uses compact JSON. Allow for the parent key, the
            // kind tag and list delimiters in addition to the encoded comment value.
            bytes = bytes.saturating_add(size.0).saturating_add(96);
            count += 1;
            if bytes > MAX_SPOOL_BYTES - 4096 || count > MAX_SPOOL_ROWS {
                return Ok(false);
            }
            pending.push(row);
        }
        for row in pending {
            if row.time > end {
                self.late.entry(kind).or_default().insert(row.id, row.time);
            } else {
                if let Some(late) = self.late.get_mut(&kind) {
                    late.remove(&row.id);
                }
                self.items
                    .entry(row.parent)
                    .or_default()
                    .push((kind, row.value));
            }
        }
        self.buffered_bytes = bytes;
        self.buffered_rows = count;
        Ok(true)
    }
}

struct ByteCount(usize);

impl std::io::Write for ByteCount {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context as _;
    use serde_json::json;

    #[test]
    fn row_and_byte_limits_leave_the_previous_buffer_intact() -> Result<()> {
        let time = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")?.to_utc();
        let none = Exclusion::default();
        let row = |id, body: &str| Row {
            id,
            parent: 1,
            time,
            value: json!({"id":id, "body":body}),
        };
        let mut comments = Comments::default();
        let add = |spool: &mut Comments, rows: Vec<Row>| {
            spool.add(
                rows,
                Kind::Issue,
                "example-org/tasks",
                "github",
                &none,
                time,
            )
        };
        assert!(add(
            &mut comments,
            (1..=MAX_SPOOL_ROWS as u64).map(|id| row(id, "x")).collect()
        )?);
        let before = serde_json::to_vec(&comments)?;
        assert!(!add(&mut comments, vec![row(16_001, "x")])?);
        assert_eq!(serde_json::to_vec(&comments)?, before);
        assert!(before.len() < MAX_SPOOL_BYTES);

        let mut comments = Comments::default();
        let small = "x".repeat(MAX_SPOOL_BYTES / 128);
        assert!(add(
            &mut comments,
            (1..=100).map(|id| row(id, &small)).collect()
        )?);
        let before = serde_json::to_vec(&comments)?;
        assert!(!add(
            &mut comments,
            (101..=130).map(|id| row(id, &small)).collect()
        )?);
        let saved = comments
            .items
            .get(&1)
            .context("first page remains buffered")?;
        assert_eq!(saved.len(), 100);
        assert_eq!(serde_json::to_vec(&comments)?, before);
        assert!(before.len() < MAX_SPOOL_BYTES);
        Ok(())
    }
}
