//! Projects the newest version of each object in a delivery window onto REST records.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::api::github::{api_base, Repo};
use crate::record::Record;

use super::super::collect::{excludes_issue, is_history, RepoWindow};
use super::super::cursor_state::{is_sha, rfc3339};
use super::super::records::{
    comment_built, commit_built, commits_url, compare_url, issue_built, item_time, pull_as_issue,
    push_as_commit, review_built, review_comment_built, Built,
};
use super::super::watch::Signals;
use super::{Event, Kind, Omitted};

#[derive(Clone, Copy)]
pub(in super::super) struct Projection<'a> {
    pub(in super::super) repo: &'a Repo,
    pub(in super::super) window: RepoWindow<'a>,
    pub(in super::super) since: DateTime<Utc>,
    /// In an event window the delivery cursor, not the date of the GitHub object, proves
    /// whether a record was seen. Only the transition from a REST cursor filters object dates.
    pub(in super::super) resumes_events: bool,
}

#[derive(Default)]
pub(in super::super) struct Projected {
    records: BTreeMap<String, Record>,
    deleted: BTreeSet<String>,
    /// The objects read alone. One read serves every delivery of the window that names the
    /// object, since it comes after them all.
    looked_up: BTreeSet<String>,
    pub(in super::super) numbers: BTreeSet<u64>,
    /// The items whose text it holds that were opened more than a day
    /// ([`HISTORY_MARGIN`](super::super::collect::HISTORY_MARGIN)) before the time the stream is
    /// read from.
    old: BTreeSet<String>,
    /// The items whose text a delivery of the window edited.
    edited: BTreeSet<String>,
    /// What the window says about watched items it does not name.
    pub(in super::super) signals: Signals,
    pub(in super::super) held: bool,
    pub(in super::super) head: Option<String>,
}

impl Projected {
    /// The items whose text it holds as history
    /// ([`super::super::collect::Collected::history`]): the old ones whose text no delivery of
    /// the window edited, in whatever order the deliveries came. A label, a close or a new
    /// sub-issue moves an item's `updated_at` as an edit of its text does, and only an `edited`
    /// delivery tells the two apart.
    pub(in super::super) fn history(&self) -> BTreeSet<String> {
        &self.old - &self.edited
    }

    pub(in super::super) fn records(self) -> BTreeMap<String, Record> {
        self.records
    }
}

pub(in super::super) struct Lookup {
    pub(in super::super) url: String,
    pub(in super::super) minimum: usize,
    pub(in super::super) kind: LookupKind,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum LookupKind {
    Object,
    History,
    Compare,
}

impl Projection<'_> {
    pub(in super::super) fn apply(
        &self,
        event: &Event,
        projected: &mut Projected,
        read: &mut impl FnMut(Lookup) -> Result<Vec<Value>>,
    ) -> Result<()> {
        let scheme = &self.window.request.source.scheme;
        let repository = format!("{}/{}", self.repo.owner, self.repo.name);
        if event.kind == Kind::Push {
            if let Some(base) = Push::new(event).and_then(|push| push.owners_branch()) {
                projected.signals.bases.insert(base.to_owned());
            }
            if !self
                .window
                .exclusion
                .covers(&format!("{scheme}:{repository}@"))
            {
                self.push(event, projected, read)?;
            }
            return Ok(());
        }
        if event.kind == Kind::Rules {
            projected.signals.rules = true;
            return Ok(());
        }
        if event.kind == Kind::HeadCheck {
            let (head, numbers) = head_check(event, self.repo.id);
            projected.signals.heads.extend(head);
            projected
                .numbers
                .extend(numbers.into_iter().filter(|number| {
                    !excludes_issue(self.window.exclusion, scheme, &repository, *number)
                }));
            return Ok(());
        }
        if event.kind == Kind::Check {
            if let Some(number) = event.check_item.filter(|number| {
                !excludes_issue(self.window.exclusion, scheme, &repository, *number)
            }) {
                projected.numbers.insert(number);
            }
            return Ok(());
        }
        let Some(item) = Item::new(event)? else {
            return Ok(());
        };
        if excludes_issue(self.window.exclusion, scheme, &repository, item.number) {
            return Ok(());
        }
        let pointer = item.pointer(scheme, &repository);
        if self.window.exclusion.matches(&pointer) {
            return Ok(());
        }
        if item.action == "deleted" || item.action == "transferred" && item.kind == Kind::Issue {
            projected.records.remove(&pointer);
            projected.deleted.insert(pointer);
            return Ok(());
        }
        if projected.deleted.contains(&pointer) {
            return Ok(());
        }
        projected.numbers.insert(item.number);
        // Before the lookup, which only the first delivery that needs it makes.
        if item.edits_text {
            projected.edited.insert(pointer.clone());
        }
        let end = self.window.request.window_end;
        let build = |object: &Value, end: DateTime<Utc>| match item.kind {
            Kind::Issue | Kind::SubIssue => issue_built(object, self.repo, scheme, end),
            Kind::Pull => issue_built(&pull_as_issue(object), self.repo, scheme, end),
            Kind::Comment => comment_built(object, self.repo, scheme, item.number, end),
            Kind::Review => {
                // REST uses upper-case review states, the webhook lower-case ones.
                let mut normalized = object.clone();
                if let Some(Value::String(state)) = normalized.get_mut("state") {
                    state.make_ascii_uppercase();
                }
                review_built(&normalized, self.repo, scheme, item.number, end)
            }
            Kind::ReviewComment => {
                review_comment_built(object, self.repo, scheme, item.number, end)
            }
            _ => Built::Skip,
        };
        if let Some(object) = item.object {
            self.add(projected, build(object, end), false);
            self.note_age(projected, &item, &pointer, object);
        } else if projected.looked_up.insert(pointer.clone()) {
            let lookup = item
                .lookup(self.repo)
                .context("GitHub omission marker does not name its follow-up")?;
            for object in read(lookup)? {
                // GitHub answers for a transferred issue with the issue it became elsewhere.
                if !belongs(&object, self.repo) {
                    continue;
                }
                // The named pull lookup is already an issue object from the REST issue feed.
                let mut recovered = if item.kind == Kind::Pull {
                    issue_built(&object, self.repo, scheme, DateTime::<Utc>::MAX_UTC)
                } else {
                    build(&object, DateTime::<Utc>::MAX_UTC)
                };
                // The object is as GitHub holds it now, so it can have changed after the window
                // ended. It is stored at the window's end; holding it back would hold the whole
                // stream, and a busy repository would never advance.
                if let Built::Record(record) = &mut recovered {
                    record.ts = record.ts.min(end);
                }
                self.add(projected, recovered, false);
                self.note_age(projected, &item, &pointer, &object);
            }
        }
        Ok(())
    }

    /// Notes `item` as old when `object`, which holds its text, says it was opened more than a
    /// day ([`HISTORY_MARGIN`](super::super::collect::HISTORY_MARGIN)) before the time the stream
    /// is read from.
    fn note_age(&self, projected: &mut Projected, item: &Item<'_>, pointer: &str, object: &Value) {
        if matches!(item.kind, Kind::Issue | Kind::Pull | Kind::SubIssue)
            && item_time(object, "created_at").is_some_and(|opened| is_history(opened, self.since))
        {
            projected.old.insert(pointer.to_owned());
        }
    }

    fn add(&self, projected: &mut Projected, built: Built, commit: bool) {
        match built {
            Built::Record(record) if commit || self.resumes_events || record.ts >= self.since => {
                let entry = projected.records.entry(record.pointer.clone());
                match entry {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        slot.insert(*record);
                    }
                    std::collections::btree_map::Entry::Occupied(mut slot) => {
                        if record.ts >= slot.get().ts {
                            slot.insert(*record);
                        }
                    }
                }
            }
            Built::Held => projected.held = true,
            Built::Skip | Built::Record(_) => {}
        }
    }

    fn push(
        &self,
        event: &Event,
        projected: &mut Projected,
        read: &mut impl FnMut(Lookup) -> Result<Vec<Value>>,
    ) -> Result<()> {
        let Some(push) = Push::new(event) else {
            return Ok(());
        };
        if push.branch.strip_prefix("refs/heads/") != Some(self.repo.default_branch.as_str())
            || push.after.bytes().all(|byte| byte == b'0')
        {
            return Ok(());
        }
        anyhow::ensure!(
            is_sha(push.after),
            "GitHub push names an invalid head commit"
        );
        let scheme = &self.window.request.source.scheme;
        let end = self.window.request.window_end;
        if let Some(commits) = push.complete() {
            for commit in commits {
                self.add(
                    projected,
                    commit_built(&push_as_commit(commit), self.repo, scheme, end),
                    true,
                );
            }
        } else {
            let base = api_base();
            let history = push.before.bytes().all(|byte| byte == b'0');
            let url = if history {
                commits_url(&base, self.repo, push.after, &rfc3339(self.since))
            } else {
                anyhow::ensure!(
                    is_sha(push.before),
                    "GitHub push names an invalid previous commit"
                );
                compare_url(&base, self.repo, push.before, push.after)
            };
            let minimum = if history { 0 } else { push.minimum };
            for commit in read(Lookup {
                url,
                minimum,
                kind: if history {
                    LookupKind::History
                } else {
                    LookupKind::Compare
                },
            })? {
                self.add(
                    projected,
                    commit_built(&commit, self.repo, scheme, end),
                    true,
                );
            }
        }
        if !projected.held {
            projected.head = Some(push.after.to_owned());
        }
        Ok(())
    }
}

/// Whether an object GitHub returned is one of `repo`, by the address it gives for itself:
/// GitHub answers a read of a transferred issue with the issue it became elsewhere.
pub(in super::super) fn belongs(object: &Value, repo: &Repo) -> bool {
    let place = format!("/repos/{}/{}/", repo.owner, repo.name).to_ascii_lowercase();
    object
        .get("url")
        .and_then(Value::as_str)
        .is_none_or(|url| url.to_ascii_lowercase().contains(&place))
}

struct Item<'a> {
    action: &'a str,
    kind: Kind,
    number: u64,
    id: u64,
    object: Option<&'a Value>,
    /// Whether the delivery edited its item's text: an `edited` one whose `changes` names the
    /// body or the title, or an `edited` one whose body was left out, which shows no `changes`.
    edits_text: bool,
}

impl<'a> Item<'a> {
    fn new(event: &'a Event) -> Result<Option<Self>> {
        let kind = event.kind;
        if let Some(marker) = &event.omitted {
            let number = marker
                .number
                .as_ref()
                .and_then(super::MarkerNumber::value)
                .filter(|number| *number != 0)
                .context("GitHub omission marker has no item number")?;
            return Ok(Some(Self {
                action: &marker.action,
                kind,
                number,
                id: marker.object_id.parse().unwrap_or(0),
                object: None,
                edits_text: marker.action == "edited",
            }));
        }
        let Some(body) = &event.body else {
            return Ok(None);
        };
        let (path, child) = match kind {
            Kind::Issue => ("issue", None),
            Kind::Pull => ("pull_request", None),
            Kind::Comment => ("issue", Some("comment")),
            Kind::Review => ("pull_request", Some("review")),
            Kind::ReviewComment => ("pull_request", Some("comment")),
            Kind::SubIssue if text(body, "action").starts_with("parent_issue_") => {
                ("sub_issue", None)
            }
            Kind::SubIssue => ("parent_issue", None),
            _ => return Ok(None),
        };
        let item = body
            .get(path)
            .context("GitHub delivery does not name its item")?;
        let number = item
            .get("number")
            .and_then(Value::as_u64)
            .context("GitHub delivery does not give its item number")?;
        let object = match child {
            Some(child) => body
                .get(child)
                .context("GitHub delivery does not name its follow-up")?,
            None => item,
        };
        let action = text(body, "action");
        let edits_text = action == "edited"
            && body.get("changes").is_some_and(|changes| {
                changes.get("body").is_some() || changes.get("title").is_some()
            });
        Ok(Some(Self {
            action,
            kind,
            number,
            id: object.get("id").and_then(Value::as_u64).unwrap_or(0),
            object: Some(object),
            edits_text,
        }))
    }

    fn pointer(&self, scheme: &str, repo: &str) -> String {
        let suffix = match self.kind {
            Kind::Comment => Some("comment"),
            Kind::Review => Some("review"),
            Kind::ReviewComment => Some("review-comment"),
            _ => None,
        };
        let number = self.number;
        suffix.map_or_else(
            || format!("{scheme}:{repo}#{number}"),
            |suffix| format!("{scheme}:{repo}#{number}/{suffix}/{}", self.id),
        )
    }

    fn lookup(&self, repo: &Repo) -> Option<Lookup> {
        let base = api_base();
        let (owner, name, number, id) = (&repo.owner, &repo.name, self.number, self.id);
        let path = match self.kind {
            Kind::Issue | Kind::Pull | Kind::SubIssue => format!("issues/{number}"),
            Kind::Comment if id != 0 => format!("issues/comments/{id}"),
            Kind::Review if id != 0 => format!("pulls/{number}/reviews/{id}"),
            Kind::ReviewComment if id != 0 => format!("pulls/comments/{id}"),
            _ => return None,
        };
        Some(Lookup {
            url: format!("{base}/repos/{owner}/{name}/{path}"),
            minimum: 0,
            kind: LookupKind::Object,
        })
    }
}

struct Push<'a> {
    branch: &'a str,
    before: &'a str,
    after: &'a str,
    commits: Option<&'a [Value]>,
    minimum: usize,
    forced: bool,
}

/// The paths GitHub reads a branch's code owners from.
const CODE_OWNERS: [&str; 3] = ["CODEOWNERS", ".github/CODEOWNERS", "docs/CODEOWNERS"];

impl<'a> Push<'a> {
    fn new(event: &'a Event) -> Option<Self> {
        if let Some(Omitted {
            object_name,
            before,
            head_sha,
            ..
        }) = &event.omitted
        {
            return Some(Self {
                branch: object_name,
                before,
                after: head_sha,
                commits: None,
                minimum: 0,
                forced: false,
            });
        }
        let body = event.body.as_ref()?;
        let minimum = ["size", "distinct_size"]
            .into_iter()
            .filter_map(|key| body.get(key).and_then(Value::as_u64))
            .max()
            .and_then(|size| usize::try_from(size).ok())
            .unwrap_or_default();
        Some(Self {
            branch: text(body, "ref"),
            before: text(body, "before"),
            after: text(body, "after"),
            commits: body
                .get("commits")
                .and_then(Value::as_array)
                .map(Vec::as_slice),
            minimum,
            forced: body.get("forced").and_then(Value::as_bool) == Some(true),
        })
    }

    fn complete(&self) -> Option<&[Value]> {
        self.commits
            .filter(|commits| commits.len() >= self.minimum && commits.len() < 2048)
    }

    /// The branch whose code owners the push may have changed: one of its commits touches a
    /// code-owners file, or the push does not list every file it changed. A forced push can
    /// drop commits the list does not show.
    fn owners_branch(&self) -> Option<&'a str> {
        let branch = self.branch.strip_prefix("refs/heads/")?;
        if self.after.bytes().all(|byte| byte == b'0') {
            return None;
        }
        let unlisted = self.forced
            || self.complete().is_none_or(|commits| {
                commits
                    .iter()
                    .any(|commit| touches_code_owners(commit) != Some(false))
            });
        unlisted.then_some(branch)
    }
}

/// Whether a pushed commit changes a code-owners file, or `None` when it does not list its
/// files.
fn touches_code_owners(commit: &Value) -> Option<bool> {
    let mut touched = false;
    for key in ["added", "removed", "modified"] {
        touched |= commit.get(key)?.as_array()?.iter().any(|path| {
            path.as_str()
                .is_some_and(|path| CODE_OWNERS.contains(&path))
        });
    }
    Some(touched)
}

/// The commit a check run, check suite or commit status names, and the pull requests of
/// `repo_id` a check names.
fn head_check(event: &Event, repo_id: u64) -> (Option<String>, Vec<u64>) {
    if let Some(marker) = &event.omitted {
        let number = marker
            .number
            .as_ref()
            .and_then(super::MarkerNumber::value)
            .filter(|number| *number != 0);
        let head = is_sha(&marker.head_sha).then(|| marker.head_sha.to_ascii_lowercase());
        return (head, number.into_iter().collect());
    }
    let Some(body) = &event.body else {
        return (None, Vec::new());
    };
    let (head, pulls) = match ["check_run", "check_suite"]
        .into_iter()
        .find_map(|key| body.get(key))
    {
        Some(check) => (
            text(check, "head_sha"),
            check.get("pull_requests").and_then(Value::as_array),
        ),
        None => (text(body, "sha"), None),
    };
    let numbers = pulls
        .into_iter()
        .flatten()
        .filter(|pull| {
            pull.pointer("/base/repo/id")
                .and_then(Value::as_u64)
                .is_none_or(|id| id == repo_id)
        })
        .filter_map(|pull| pull.get("number").and_then(Value::as_u64))
        .collect();
    (is_sha(head).then(|| head.to_ascii_lowercase()), numbers)
}

fn text<'a>(body: &'a Value, key: &str) -> &'a str {
    body.get(key).and_then(Value::as_str).unwrap_or_default()
}
