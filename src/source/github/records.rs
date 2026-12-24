//! GitHub API item conversion and URL construction.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::api::client;
use crate::api::github::Repo;
use crate::eligibility::raw::{self, AssignedRaw, AuthorRaw, ItemRaw, ReviewRaw, ReviewRequestRaw};
use crate::eligibility::RequestKind;
use crate::record::Record;

use super::pulls::{AssignEvent, ItemFacts, Kind, Login};

#[cfg(doc)]
use super::collect::Paging;

/// How many items a listing asks for per page: `PAGE_SIZE`, as a request spells it.
const PER_PAGE: &str = "100";
/// How many items a full page of a listing holds.
pub(super) const PAGE_SIZE: u64 = 100;

/// What one API item became: a record, a held item beyond the window, or nothing usable.
pub(super) enum Built {
    Record(Box<Record>),
    Held,
    Skip,
}

/// The fields one record carries that differ by item kind.
struct Parts {
    pointer: String,
    ts: DateTime<Utc>,
    label: Option<String>,
    author: Option<String>,
    author_id: Option<String>,
    title: Option<String>,
    url: Option<String>,
    text: String,
    /// What the eligibility rule judges by beyond the record's own fields.
    raw: Value,
}

fn record(parts: Parts, repo: &Repo) -> Record {
    Record {
        pointer: parts.pointer,
        stream: stream_id(repo),
        ts: parts.ts,
        label: parts.label,
        author: parts.author,
        author_id: parts.author_id,
        thread: None,
        title: parts.title,
        url: parts.url,
        text: parts.text,
        aliases: Vec::new(),
        context: false,
        raw: parts.raw,
    }
}

pub(super) fn issue_built(
    item: &Value,
    repo: &Repo,
    scheme: &str,
    window_end: DateTime<Utc>,
) -> Built {
    let Some(number) = item.get("number").and_then(Value::as_u64) else {
        return Built::Skip;
    };
    let Some(ts) = item_time(item, "updated_at") else {
        return Built::Skip;
    };
    if ts > window_end {
        return Built::Held;
    }
    let label = if item.get("pull_request").is_some() {
        "pull_request"
    } else {
        "issue"
    };
    Built::Record(Box::new(record(
        Parts {
            pointer: format!("{scheme}:{}/{}#{number}", repo.owner, repo.name),
            ts,
            label: Some(label.to_owned()),
            author: author_login(item),
            author_id: author_id(item),
            title: str_field(item, "title"),
            url: str_field(item, "html_url"),
            text: body_text(item),
            raw: raw::write(&ItemRaw {
                author_type: author_type(item),
                state: item.get("state").and_then(Value::as_str).map(str::to_owned),
                assignees: item.get("assignees").and_then(Value::as_array).map_or_else(
                    Vec::new,
                    |assignees| {
                        assignees
                            .iter()
                            .filter_map(|assignee| assignee.get("login").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect()
                    },
                ),
            }),
        },
        repo,
    )))
}

/// A pull webhook names a pull object; the REST issue feed names these fields instead.
pub(super) fn pull_as_issue(pull: &Value) -> Value {
    serde_json::json!({
        "number": pull["number"],
        "updated_at": pull["updated_at"],
        "title": pull["title"],
        "html_url": pull["html_url"],
        "body": pull["body"],
        "user": pull["user"],
        "state": pull["state"],
        "assignees": pull["assignees"],
        "pull_request": { "url": pull["url"] },
    })
}

/// Push commits give a git author, not the REST response's linked GitHub account. The REST
/// record builder already uses that git name; neither its raw data nor its author id uses the
/// outer REST `author` object.
pub(super) fn push_as_commit(commit: &Value) -> Value {
    serde_json::json!({
        "sha": commit["id"],
        "html_url": commit["url"],
        "commit": {
            "message": commit["message"],
            "author": { "name": commit.pointer("/author/name"), "date": commit["timestamp"] },
            "committer": { "date": commit["timestamp"] },
        },
    })
}

pub(super) fn comment_built(
    item: &Value,
    repo: &Repo,
    scheme: &str,
    number: u64,
    window_end: DateTime<Utc>,
) -> Built {
    let Some(id) = item.get("id").and_then(Value::as_u64) else {
        return Built::Skip;
    };
    let Some(ts) = comment_time(item) else {
        return Built::Skip;
    };
    if ts > window_end {
        return Built::Held;
    }
    Built::Record(Box::new(record(
        Parts {
            pointer: format!(
                "{scheme}:{}/{}#{number}/comment/{id}",
                repo.owner, repo.name
            ),
            ts,
            label: Some("comment".to_owned()),
            author: author_login(item),
            author_id: author_id(item),
            title: None,
            url: str_field(item, "html_url"),
            text: body_text(item),
            raw: raw::write(&AuthorRaw {
                author_type: author_type(item),
            }),
        },
        repo,
    )))
}

pub(super) fn review_built(
    item: &Value,
    repo: &Repo,
    scheme: &str,
    number: u64,
    window_end: DateTime<Utc>,
) -> Built {
    let Some(id) = item.get("id").and_then(Value::as_u64) else {
        return Built::Skip;
    };
    let Some(ts) = item_time(item, "submitted_at") else {
        return Built::Skip;
    };
    if ts > window_end {
        return Built::Held;
    }
    Built::Record(Box::new(record(
        Parts {
            pointer: format!("{scheme}:{}/{}#{number}/review/{id}", repo.owner, repo.name),
            ts,
            label: str_field(item, "state"),
            author: author_login(item),
            author_id: author_id(item),
            title: None,
            url: str_field(item, "html_url"),
            text: body_text(item),
            raw: raw::write(&AuthorRaw {
                author_type: author_type(item),
            }),
        },
        repo,
    )))
}

pub(super) fn review_comment_built(
    item: &Value,
    repo: &Repo,
    scheme: &str,
    number: u64,
    window_end: DateTime<Utc>,
) -> Built {
    let Some(id) = item.get("id").and_then(Value::as_u64) else {
        return Built::Skip;
    };
    let Some(ts) = comment_time(item) else {
        return Built::Skip;
    };
    if ts > window_end {
        return Built::Held;
    }
    Built::Record(Box::new(record(
        Parts {
            pointer: format!(
                "{scheme}:{}/{}#{number}/review-comment/{id}",
                repo.owner, repo.name
            ),
            ts,
            label: Some("review-comment".to_owned()),
            author: author_login(item),
            author_id: author_id(item),
            title: None,
            url: str_field(item, "html_url"),
            text: body_text(item),
            raw: raw::write(&AuthorRaw {
                author_type: author_type(item),
            }),
        },
        repo,
    )))
}

pub(super) fn commit_built(
    item: &Value,
    repo: &Repo,
    scheme: &str,
    window_end: DateTime<Utc>,
) -> Built {
    let Some(sha) = item.get("sha").and_then(Value::as_str) else {
        return Built::Skip;
    };
    let Some(ts) = commit_time(item) else {
        return Built::Skip;
    };
    if ts > window_end {
        return Built::Held;
    }
    let message = item
        .get("commit")
        .and_then(|commit| commit.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    Built::Record(Box::new(record(
        Parts {
            pointer: format!("{scheme}:{}/{}@{sha}", repo.owner, repo.name),
            ts,
            label: Some("commit".to_owned()),
            author: commit_author(item),
            author_id: author_id(item),
            title: None,
            url: str_field(item, "html_url"),
            text: message,
            raw: Value::Null,
        },
        repo,
    )))
}

/// The record of a review request that needs the person: by name at once, or as code owner
/// once the change is ready. A request still waiting, or one that never needs the person, is no
/// record, and neither is a change that became ready after the window end: the pull request
/// stays on the watch list, so a later run makes it. A ready change's text names its head, so
/// a new head that becomes ready is a new version of the record.
pub(super) fn review_request_built(
    item: &ItemFacts,
    kind: &Kind,
    repo: &Repo,
    scheme: &str,
    person: &str,
    window_end: DateTime<Utc>,
) -> Built {
    let (event, ts, text, request_kind) = match kind {
        Kind::ByName(event) => (
            event,
            event.at,
            format!(
                "{} asked @{person} to review this pull request.",
                actor_name(event.actor.as_ref())
            ),
            RequestKind::ByName,
        ),
        Kind::Ready {
            event,
            approvers,
            at,
        } => (
            event,
            *at,
            format!(
                concat!(
                    "Ready for @{person}'s review at {head}: not a draft, every required check ",
                    "passed, approved on this head by {approvers}, and no other code owner's ",
                    "review is pending."
                ),
                person = person,
                head = item
                    .head
                    .as_deref()
                    .map_or("", |head| head.get(..12).unwrap_or(head)),
                approvers = approvers.join(", ")
            ),
            RequestKind::Ready,
        ),
        Kind::Waiting { .. }
        | Kind::NotEligible(_)
        | Kind::NoRequestEvent
        | Kind::UnreadFacts
        | Kind::None => return Built::Skip,
    };
    if ts > window_end {
        return Built::Skip;
    }
    let as_code_owner = request_kind == RequestKind::Ready;
    Built::Record(Box::new(record(
        Parts {
            pointer: format!(
                "{scheme}:{}/{}#{}/review-request/{}",
                repo.owner,
                repo.name,
                item.number,
                event.at.timestamp()
            ),
            ts,
            label: Some("review-request".to_owned()),
            author: event.actor.as_ref().map(|actor| actor.login.clone()),
            author_id: None,
            title: Some(item.title.clone()),
            url: Some(item.url.clone()),
            text,
            raw: raw::write(&ReviewRequestRaw {
                kind: Some(request_kind),
                actor: event.actor.as_ref().map(|actor| actor.login.clone()),
                actor_type: event
                    .actor
                    .as_ref()
                    .map(|actor| actor.kind.as_str().to_owned()),
                requested: Some(person.to_owned()),
                as_code_owner: Some(as_code_owner),
                head: item.head.clone(),
                code_owner_required: item.rules.as_ref().map(|rules| rules.code_owner),
                classic_protection: Some(item.classic_protection),
                review_requests: Some(
                    item.requests
                        .iter()
                        .map(super::pulls::PendingRequest::raw)
                        .collect(),
                ),
                reviews: item.read_head.as_ref().map(|head| {
                    head.reviews
                        .iter()
                        .map(|review| ReviewRaw {
                            author: Some(review.author.login.clone()),
                            state: Some(review.state.as_str().to_owned()),
                            commit: review.commit.clone(),
                        })
                        .collect()
                }),
            }),
        },
        repo,
    )))
}

/// The record of the item's assignment to the person, `event` being the newest one to the
/// person; none once the item is closed or the person is no longer among its assignees.
pub(super) fn assigned_built(
    item: &ItemFacts,
    event: &AssignEvent,
    repo: &Repo,
    scheme: &str,
    person: &str,
    window_end: DateTime<Utc>,
) -> Built {
    let assigned = item
        .assignees
        .iter()
        .any(|assignee| assignee.eq_ignore_ascii_case(person));
    if !item.open || !assigned || event.at > window_end {
        return Built::Skip;
    }
    Built::Record(Box::new(record(
        Parts {
            pointer: format!(
                "{scheme}:{}/{}#{}/assigned/{}",
                repo.owner,
                repo.name,
                item.number,
                event.at.timestamp()
            ),
            ts: event.at,
            label: Some("assigned".to_owned()),
            author: event.actor.as_ref().map(|actor| actor.login.clone()),
            author_id: None,
            title: Some(item.title.clone()),
            url: Some(item.url.clone()),
            text: format!("{} assigned @{person}.", actor_name(event.actor.as_ref())),
            raw: raw::write(&AssignedRaw {
                assignee: Some(person.to_owned()),
                actor: event.actor.as_ref().map(|actor| actor.login.clone()),
                actor_type: event
                    .actor
                    .as_ref()
                    .map(|actor| actor.kind.as_str().to_owned()),
            }),
        },
        repo,
    )))
}

/// The login an event names its actor by, or `ghost`, GitHub's name for a deleted account.
fn actor_name(actor: Option<&Login>) -> &str {
    actor.map_or("ghost", |actor| actor.login.as_str())
}

/// The repository's stream id stays `github:`, whatever scheme its record pointers use.
pub(super) fn stream_id(repo: &Repo) -> String {
    format!("github:{}/{}", repo.owner, repo.name)
}

pub(super) fn item_time(item: &Value, field: &str) -> Option<DateTime<Utc>> {
    let raw = item.get(field).and_then(Value::as_str)?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

/// A comment's time: when it was last edited, or when it was written.
pub(super) fn comment_time(item: &Value) -> Option<DateTime<Utc>> {
    item_time(item, "updated_at").or_else(|| item_time(item, "created_at"))
}

/// A commit's time: when it was committed, or when it was authored.
pub(super) fn commit_time(item: &Value) -> Option<DateTime<Utc>> {
    let commit = item.get("commit")?;
    let raw = commit
        .get("committer")
        .and_then(|committer| committer.get("date"))
        .and_then(Value::as_str)
        .or_else(|| {
            commit
                .get("author")
                .and_then(|author| author.get("date"))
                .and_then(Value::as_str)
        })?;
    DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|time| time.with_timezone(&Utc))
}

fn author_login(item: &Value) -> Option<String> {
    item.get("user")
        .and_then(|user| user.get("login"))
        .and_then(Value::as_str)
        .filter(|login| !login.is_empty())
        .map(str::to_owned)
}

/// GitHub's kind of the account that wrote an item (`User`, `Bot`, …).
fn author_type(item: &Value) -> Option<String> {
    item.get("user")
        .and_then(|user| user.get("type"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// A commit's author: the GitHub account, or the name git recorded.
fn commit_author(item: &Value) -> Option<String> {
    author_login(item).or_else(|| {
        item.get("commit")
            .and_then(|commit| commit.get("author"))
            .and_then(|author| author.get("name"))
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    })
}

fn author_id(item: &Value) -> Option<String> {
    let user = item.get("user")?;
    match user.get("id") {
        Some(Value::Number(number)) => Some(number.to_string()),
        Some(Value::String(id)) if !id.is_empty() => Some(id.clone()),
        _ => None,
    }
}

fn str_field(item: &Value, field: &str) -> Option<String> {
    item.get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn body_text(item: &Value) -> String {
    item.get("body")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// The issues feed: issues and pull requests changed since `since`, oldest change first.
///
/// The order changes while a run reads it, yet following GitHub's next link loses nothing,
/// because GitHub pages this listing by key: the next link carries `after=<cursor>`, the base64
/// of `cursor:v2:` and a `MessagePack` pair of the last item's `updated_at` in milliseconds and
/// its id, and the next page starts after that item whatever moved meanwhile, with items
/// changed in the same instant ordered by id. Probed on 2026-10-28:
/// `GET /repos/cli/cli/issues?state=all&sort=updated&direction=asc&since=2026-10-20T00:00:00Z&per_page=5`
/// answered `Link: <…&after=Y3Vyc29yOnYyOpLPAAABoVi_FEDPAAAAAWFqnzw%3D&page=2>; rel="next"`,
/// which decodes to `[1792490280000, 5929344828]`: 2026-10-20T09:58:00Z and the id of #14754,
/// the page's last item. A cursor built the same way for the first item of a `per_page=3`
/// page answered the second to fourth items, and the same cursor beside `page=2` answered the
/// same, so `after` decides the page and `page` does not. A since-and-skip-seen scheme would be
/// worse here: `since` has whole seconds and no id to break ties.
pub(super) fn issues_url(base: &str, repo: &Repo, since: &str) -> String {
    format!(
        "{base}/repos/{}/{}/issues?state=all&sort=updated&direction=asc&since={}&per_page={PER_PAGE}",
        repo.owner,
        repo.name,
        client::percent_encode(since)
    )
}

/// All of one issue's comments, in ascending id order.
/// A whole listing is read backward so edits and deletions cannot hide a comment.
pub(super) fn issue_comments_url(base: &str, repo: &Repo, number: u64) -> String {
    format!(
        "{base}/repos/{}/{}/issues/{number}/comments?per_page={PER_PAGE}",
        repo.owner, repo.name
    )
}

/// Comments changed since `since`. A single answer is a complete listing; a paged answer must
/// be discarded and the whole listing read backward because edits move items across its pages.
pub(super) fn issue_comments_since_url(
    base: &str,
    repo: &Repo,
    number: u64,
    since: &str,
) -> String {
    format!(
        "{}&since={}",
        issue_comments_url(base, repo, number),
        client::percent_encode(since)
    )
}

/// One pull request's reviews, oldest first, paged by page number.
///
/// A submitted review is never deleted — only a pending one can be, and only its author sees
/// it — so the listing only grows at its end and following the next link skips nothing.
pub(super) fn pull_reviews_url(base: &str, repo: &Repo, number: u64) -> String {
    format!(
        "{base}/repos/{}/{}/pulls/{number}/reviews?per_page={PER_PAGE}",
        repo.owner, repo.name
    )
}

/// All of one pull request's review comments, in ascending id order.
///
/// GitHub honours `sort` here and pages by page number. Under `sort=updated` an edit would move
/// a comment to the end and shift the next page's first comment onto a page already read;
/// under `sort=created`, which is id order, an edit of a listed comment moves nothing, and the
/// listing is read last page first ([`Paging::Backward`]) so a deletion hides nothing either.
/// A filtered listing may be used only when it has no next page.
pub(super) fn pull_review_comments_url(base: &str, repo: &Repo, number: u64) -> String {
    format!(
        "{base}/repos/{}/{}/pulls/{number}/comments?sort=created&direction=asc&per_page={PER_PAGE}",
        repo.owner, repo.name
    )
}

/// Review comments changed since `since`; as for issue comments, only one page is safe to use.
pub(super) fn pull_review_comments_since_url(
    base: &str,
    repo: &Repo,
    number: u64,
    since: &str,
) -> String {
    format!(
        "{}&since={}",
        pull_review_comments_url(base, repo, number),
        client::percent_encode(since)
    )
}

/// The history of commit `head` (a sha, never a branch name, so the listing cannot change while
/// it is read) since `since`, newest first.
pub(super) fn commits_url(base: &str, repo: &Repo, head: &str, since: &str) -> String {
    format!(
        "{base}/repos/{}/{}/commits?sha={}&since={}&per_page={PER_PAGE}",
        repo.owner,
        repo.name,
        client::percent_encode(head),
        client::percent_encode(since)
    )
}

/// The default branch's head: the first commit of its listing.
pub(super) fn head_url(base: &str, repo: &Repo) -> String {
    format!(
        "{base}/repos/{}/{}/commits?sha={}&per_page=1",
        repo.owner,
        repo.name,
        client::percent_encode(&repo.default_branch)
    )
}

/// The commits `head` has that `stored`'s history lacks, oldest first.
pub(super) fn compare_url(base: &str, repo: &Repo, stored: &str, head: &str) -> String {
    format!(
        "{base}/repos/{}/{}/compare/{stored}...{head}?per_page={PER_PAGE}",
        repo.owner, repo.name
    )
}
