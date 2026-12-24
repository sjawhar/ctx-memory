//! Compares a webhook projection against the REST records the current fetch already read.

use anyhow::Result;
use chrono::{DateTime, Utc};

use crate::api::github::Repo;
use crate::exclude::Exclusion;
use crate::record::Record;

use super::super::collect::{Collected, CommentMode, RepoWindow};
use super::super::planning::Planned;
use super::super::FetchRequest;
use super::{changes, owners, position, Batch, Liveness, Store, Window};

pub(in super::super) enum Shadow {
    Compare(Box<Comparison>),
    Unavailable,
}

impl Shadow {
    pub(in super::super) fn open(
        store: Result<Store>,
        plan: &Planned,
        request: &FetchRequest,
        now: DateTime<Utc>,
    ) -> Self {
        let opened = store.and_then(|store| {
            let mut window = match store.bounds(now)? {
                Liveness::Live(window) => window,
                Liveness::Stale(since) => {
                    let since =
                        since.map_or_else(|| "unknown".to_owned(), |time| time.to_rfc3339());
                    anyhow::bail!("stale since {since}");
                }
            };
            window.to = window.to.min(request.window_end);
            // Shadow must not reuse an event checkpoint: compare from the REST cursor alone,
            // including the normal first-fetch lookback for streams without cursors.
            let from = plan
                .repos
                .iter()
                .filter(|(_, repo)| !plan.uninstalled_ids.contains(&repo.id))
                .filter_map(|(_, repo)| since(request, repo).ok())
                .fold(window.to, DateTime::min)
                .max(window.oldest);
            let batch = store.window(
                window,
                from,
                owners(
                    plan.repos
                        .iter()
                        .filter(|(_, repo)| !plan.uninstalled_ids.contains(&repo.id))
                        .map(|(_, repo)| repo),
                ),
            )?;
            Ok(Comparison {
                window,
                batch,
                tally: Tally::default(),
            })
        });
        match opened {
            Ok(read) => Self::Compare(Box::new(read)),
            Err(error) => {
                eprintln!("ctx fetch: source github: shadow unavailable: {error:#}");
                Self::Unavailable
            }
        }
    }

    pub(in super::super) fn compare(
        &mut self,
        repo: &Repo,
        request: &FetchRequest,
        exclusion: &Exclusion,
        rest: &Collected,
    ) {
        let Self::Compare(comparison) = self else {
            return;
        };
        if let Err(error) = comparison.compare(repo, request, exclusion, rest) {
            eprintln!("ctx fetch: source github: shadow unavailable: {error:#}");
            *self = Self::Unavailable;
        }
    }

    pub(in super::super) fn report(self) {
        if let Self::Compare(comparison) = self {
            comparison.tally.report();
        }
    }
}

pub(in super::super) struct Comparison {
    window: Window,
    batch: Batch,
    tally: Tally,
}

impl Comparison {
    fn compare(
        &mut self,
        repo: &Repo,
        request: &FetchRequest,
        exclusion: &Exclusion,
        rest: &Collected,
    ) -> Result<()> {
        // Don't count an incomplete REST result as proof of a mismatch.
        if rest.stop.is_some() || rest.facts_left {
            return Ok(());
        }
        let since = since(request, repo)?;
        let projection = changes::Projection {
            repo,
            window: RepoWindow {
                request,
                exclusion,
                comment_mode: CommentMode::Item,
            },
            since,
            resumes_events: false,
        };
        let mut projected = changes::Projected::default();
        for event in self.batch.events(repo).iter().filter(|event| {
            event.at >= since && event.at <= self.window.to && event.belongs_to(repo)
        }) {
            self.tally.events += 1;
            // Marker and truncated-push lookups are counted but not sent in shadow mode.
            projection.apply(event, &mut projected, &mut |_| {
                self.tally.recoveries += 1;
                Ok(Vec::new())
            })?;
        }
        let mut got = projected.records();
        for record in &rest.records {
            let other = got.remove(&record.pointer);
            if record.ts > self.window.to {
                self.tally.recent.add(&record.pointer);
                continue;
            }
            match other {
                None if matches!(record.label.as_deref(), Some("review-request" | "assigned")) => {
                    self.tally.uncompared_facts.add(&record.pointer);
                }
                None => self.tally.missing.add(&record.pointer),
                Some(other) if same(record, &other) => self.tally.matched += 1,
                Some(_) => self.tally.differing.add(&record.pointer),
            }
        }
        for (id, record) in got {
            if record.ts > self.window.to {
                self.tally.recent.add(&id);
            } else {
                self.tally.extra.add(&id);
            }
        }
        Ok(())
    }
}

fn since(request: &FetchRequest, repo: &Repo) -> Result<DateTime<Utc>> {
    if let Some(position) = position(request, repo) {
        return Ok(position.stored);
    }
    super::super::super::window_start(None, request.window_end, request.backfill_hours)
}

fn same(a: &Record, b: &Record) -> bool {
    a.pointer == b.pointer
        && a.stream == b.stream
        && a.ts == b.ts
        && a.label == b.label
        && a.author == b.author
        && a.author_id == b.author_id
        && a.thread == b.thread
        && a.title == b.title
        && a.url == b.url
        && a.text == b.text
        && a.aliases == b.aliases
        && a.context == b.context
        && (a.raw == b.raw || a.label.as_deref() == Some("pull_request") && same_pull_body(a, b))
}

fn same_pull_body(rest: &Record, event: &Record) -> bool {
    // GraphQL contributes these same fields to both paths when the event names the pull
    // request. Shadow uses the fact reads the REST path already made, not another query.
    let (Some(rest), Some(event)) = (rest.raw.as_object(), event.raw.as_object()) else {
        return false;
    };
    event
        .iter()
        .all(|(name, value)| rest.get(name) == Some(value))
        && rest.keys().all(|name| {
            event.contains_key(name)
                || matches!(
                    name.as_str(),
                    "draft" | "head" | "review_decision" | "classic_protection" | "review_requests"
                )
        })
}

#[derive(Default)]
struct Tally {
    events: usize,
    matched: usize,
    missing: Class,
    extra: Class,
    differing: Class,
    recent: Class,
    uncompared_facts: Class,
    recoveries: usize,
}

impl Tally {
    fn report(self) {
        eprintln!("ctx fetch: source github: shadow events={} matched={} missing={} extra={} differing={} recent={}",
            self.events, self.matched, self.missing.count, self.extra.count, self.differing.count, self.recent.count);
        if self.recoveries != 0 {
            eprintln!(
                "ctx fetch: source github: shadow deferred GitHub reads={}",
                self.recoveries
            );
        }
        if self.uncompared_facts.count != 0 {
            eprintln!(
                "ctx fetch: source github: shadow uncompared eligibility records={}",
                self.uncompared_facts.count
            );
        }
        for (name, class) in [
            ("missing", self.missing),
            ("extra", self.extra),
            ("differing", self.differing),
            ("recent", self.recent),
            ("uncompared eligibility record", self.uncompared_facts),
        ] {
            for id in class.ids {
                eprintln!("ctx fetch: source github: shadow {name} {id}");
            }
        }
    }
}

#[derive(Default)]
struct Class {
    count: usize,
    ids: Vec<String>,
}

impl Class {
    fn add(&mut self, id: &str) {
        self.count += 1;
        if self.ids.len() < 5 {
            self.ids.push(id.to_owned());
        }
    }
}
