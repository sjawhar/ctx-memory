//! GitHub fetch cursor and persisted state.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::atomic::write_private;

use super::super::{token_cursor, window_start, TokenCursor, Warning};
use super::marks::Marks;

/// What one run leaves the next: where to start, and which streams the pre-pass may skip.
pub(super) const STATE_FILE: &str = "state.json";
/// Where an earlier build kept per-page `ETag`s. GitHub ties an `ETag` to the token that read
/// the page, and every fetch mints its own installation token, so no stored `ETag` was ever
/// answered `304` on a later run. The file is deleted on sight.
pub(super) const OLD_ETAGS_FILE: &str = "etags.json";

/// What one run leaves the next, in [`STATE_FILE`]. A field this build does not know is
/// ignored, so an earlier build reads a file a later one wrote.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct State {
    /// The stream the last run stopped at, which the next run reads first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) first: Option<String>,
    /// Each settled stream, with the cursor the run that settled it proposed: that run read it
    /// to the end and held nothing back, or the pre-pass found it unchanged. The pre-pass asks
    /// about a stream only while its cursor is still that value, which is true only once the
    /// window that run wrote was stored. A stream that held an item past its window end,
    /// stopped, or failed is read through REST, so nothing it listed waits on a later change.
    #[serde(default)]
    pub(super) settled: BTreeMap<String, String>,
    /// Each repository stream's GitHub id, as the last listing that named it gave it. While a
    /// listing is refused, a run tells by it which of the streams its cursors name the
    /// deployment excludes by id ([`super::unreached_streams`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) ids: BTreeMap<String, u64>,
    /// Each stream whose cursor resumes inside a second after an issue a pattern names: the
    /// window carries the cursor, so the cursor does not name that issue, and this does
    /// ([`Skip`]).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) skips: BTreeMap<String, Skip>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) comment_holds: BTreeMap<String, CommentHold>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) comment_parents: BTreeMap<String, CommentParents>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) catalog: Option<Catalog>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) events: BTreeMap<String, EventCursor>,
    /// Each stream's marked items ([`Marks`]): those whose facts a read left unread, to a spent
    /// budget, a query GitHub did not answer, a page GitHub cut short or a field it left null,
    /// while the read's records were stored, so an event window could move its cursor past the
    /// delivery that named the item; and those a run read in full, until a later run knows that
    /// the read's window was stored. An earlier build ignores the field and drops it when it
    /// saves the file.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) unread_items: BTreeMap<String, Marks>,
    /// Where the fact budget stopped in each repository stream: the item it did not reach that
    /// waited longest, which the stream's next read asks for first. It only orders the reads.
    /// The watch list's `resume` pair says where the next run starts.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) fact_resume: BTreeMap<String, u64>,
}

/// The installation allowlist, never populated from an event alone.
#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Catalog {
    pub(super) scope: String,
    pub(super) checked: DateTime<Utc>,
    pub(super) repos: BTreeMap<u64, Vec<crate::api::github::Repo>>,
}

/// Overlap keys are useful only after the fetch published the associated stream cursor.
#[derive(Deserialize, Serialize)]
pub(super) struct EventCursor {
    pub(super) cursor: String,
    pub(super) to: DateTime<Utc>,
    pub(super) seen: BTreeMap<String, DateTime<Utc>>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct CommentHold {
    second: DateTime<Utc>,
    runs: u32,
}

/// Confirmed parents for the current stored-through time. This is only metadata:
/// every run rereads the comments, even if the previous publication failed.
#[derive(Default, Deserialize, Serialize)]
pub(super) struct CommentParents {
    stored: Option<DateTime<Utc>>,
    pub(super) checked: BTreeSet<u64>,
}

impl CommentParents {
    pub(super) fn start(&mut self, stored: DateTime<Utc>) {
        if self.stored != Some(stored) {
            self.checked.clear();
            self.stored = Some(stored);
        }
    }
}

/// Where in its cursor's second a stream resumes, past what the cursor says: after `after`, the
/// issue the run that wrote `cursor` finished last, which a pattern names. A run given exactly
/// `cursor` resumes after it, so a second whose issues outlast one run's budget is still
/// finished across runs when one of them is excluded.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(super) struct Skip {
    pub(super) cursor: String,
    pub(super) after: u64,
}

impl State {
    /// Reads what the last run left, and deletes an earlier build's `ETag` file.
    ///
    /// Content this build cannot read is dropped rather than failing the run: losing it costs
    /// a REST read of every repository and no record. The reasons come back as warnings; a
    /// decoder's words, which can quote the file's repositories, only the job log carries.
    pub(super) fn load(dir: &Path) -> Result<(Self, Vec<Warning>)> {
        let mut warnings = Vec::new();
        let old = dir.join(OLD_ETAGS_FILE);
        match fs::remove_file(&old) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => warnings.push(Warning::new(format!(
                "{} is no longer used and could not be deleted: {error}",
                old.display()
            ))),
        }
        let path = dir.join(STATE_FILE);
        let state = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|error| {
                let unread = |why: &str| {
                    format!(
                        "{} is not what this build reads{why}; every repository is read through its REST listings this run",
                        path.display()
                    )
                };
                warnings.push(
                    Warning::new(unread("")).with_detail(unread(&format!(" ({error})"))),
                );
                Self::default()
            }),
            Err(error) if error.kind() == ErrorKind::NotFound => Self::default(),
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()))
            }
        };
        Ok((state, warnings))
    }

    /// Marks `stream` settled at the cursor this run proposed for it.
    pub(super) fn settle(&mut self, stream: &str, cursor: &str) {
        self.settled.insert(stream.to_owned(), cursor.to_owned());
    }

    /// Marks `stream` as one the next run reads through REST.
    pub(super) fn unsettle(&mut self, stream: &str) {
        self.settled.remove(stream);
    }

    pub(super) fn forget(&mut self, stream: &str) {
        self.unsettle(stream);
        self.ids.remove(stream);
        self.skips.remove(stream);
        self.comment_holds.remove(stream);
        self.comment_parents.remove(stream);
        self.events.remove(stream);
        self.unread_items.remove(stream);
        self.fact_resume.remove(stream);
    }

    /// Forgets every stream this run did not plan, such as a repository the app has left.
    pub(super) fn retain(&mut self, streams: &[String]) {
        let planned: BTreeSet<&str> = streams.iter().map(String::as_str).collect();
        self.settled.retain(|stream, _| planned.contains(&**stream));
        self.ids.retain(|stream, _| planned.contains(&**stream));
        self.skips.retain(|stream, _| planned.contains(&**stream));
        self.comment_holds
            .retain(|stream, _| planned.contains(&**stream));
        self.comment_parents
            .retain(|stream, _| planned.contains(&**stream));
        self.events.retain(|stream, _| planned.contains(&**stream));
        self.unread_items
            .retain(|stream, _| planned.contains(&**stream));
        self.fact_resume
            .retain(|stream, _| planned.contains(&**stream));
    }

    pub(super) fn note_comment_coverage(
        &mut self,
        stream: &str,
        mode: super::collect::CommentMode<'_>,
        collected: Option<&super::collect::Collected>,
        log: &mut dyn FnMut(super::Event),
    ) {
        use super::collect::{CommentCoverage, CommentMode};
        let coverage = collected.map(|result| result.comment_coverage);
        if mode == CommentMode::Item {
            self.comment_parents.remove(stream);
        }
        if mode == CommentMode::Item || matches!(coverage, Some(CommentCoverage::Complete)) {
            self.comment_holds.remove(stream);
            return;
        }
        let fallback = match coverage {
            Some(CommentCoverage::Held(held)) => {
                let state = self
                    .comment_holds
                    .entry(stream.to_owned())
                    .or_insert(CommentHold {
                        second: held.second,
                        runs: 0,
                    });
                if state.second != held.second {
                    *state = CommentHold {
                        second: held.second,
                        runs: 0,
                    };
                }
                held.fallback_count
            }
            _ => None,
        };
        if let Some(held) = self.comment_holds.get_mut(stream) {
            held.runs = held.runs.saturating_add(1);
            if let Some(count_at_least) = fallback {
                log(super::Event::RepositoryCommentFallback {
                    stream: stream.to_owned(),
                    second: rfc3339(held.second),
                    count_at_least,
                    runs_held: held.runs,
                });
            }
            if held.runs > 3 {
                log(super::Event::RepositoryCommentSecondHeld {
                    stream: stream.to_owned(),
                    second: rfc3339(held.second),
                    runs_held: held.runs,
                });
            }
        }
    }

    /// The issue a run given `cursor` for `stream` resumes after, when this state keeps one
    /// beside that very cursor ([`Skip`]).
    pub(super) fn skip(&self, stream: &str, cursor: Option<&str>) -> Option<u64> {
        let kept = self.skips.get(stream)?;
        (cursor == Some(kept.cursor.as_str())).then_some(kept.after)
    }

    /// Keeps beside `cursor`, the one `stream` ends this run with, the issue it resumes after
    /// unnamed (`after`). With none, it forgets an issue kept beside another cursor: a stream
    /// that holds its cursor keeps the issue beside it.
    pub(super) fn note_skip(&mut self, stream: &str, cursor: &str, after: Option<u64>) {
        match after {
            Some(after) => {
                self.skips.insert(
                    stream.to_owned(),
                    Skip {
                        cursor: cursor.to_owned(),
                        after,
                    },
                );
            }
            None => {
                if self
                    .skips
                    .get(stream)
                    .is_some_and(|kept| kept.cursor != cursor)
                {
                    self.skips.remove(stream);
                }
            }
        }
    }

    pub(super) fn save(&self, dir: &Path) -> Result<()> {
        let path = dir.join(STATE_FILE);
        let bytes = serde_json::to_vec_pretty(self).context("serializing the GitHub state")?;
        write_private(&path, &bytes)
    }

    /// Writes `marks` into the state file as the file stands, every other field as the last
    /// save left it. A run saves its marks so before it ends a stream whose cursor moves past an
    /// item it marked ([`super::marks::RunMarks::unsaved`]), and the rest of its state at its end.
    pub(super) fn save_marks(dir: &Path, marks: &BTreeMap<String, Marks>) -> Result<()> {
        let (mut state, _) = Self::load(dir)?;
        state.unread_items.clone_from(marks);
        state.save(dir)
    }
}

/// Where an issue stands in the feed: when it last changed, and its number.
pub(super) type FeedKey = (DateTime<Utc>, u64);

/// Where a repository's stream stands, as its cursor names it.
///
/// A run that finishes names `feed=<window end>,head=<sha>@<window end>`, or the window end
/// alone when the default branch has no commit. A run that stops names where the issues feed
/// resumes and the time the stream is stored through:
/// `feed=<time>,issue=<number>[,past=<count>][,head=<sha>]@<stored>` when it finished issues,
/// or `feed=<window end>[,head=<sha>][,reading=<sha>:<pages>]@<stored>` when it finished every
/// issue but not the commits. `past` counts the issues of that second after `issue`, or from
/// its start, that the stream passed and that a pattern names, which the cursor names no other
/// way ([`Skip`]). Cursors an earlier build wrote still parse: a bare time, and
/// `<resume>@<stored>`.
///
/// The feed's position cannot stall. Issues are finished in the order of `(updated_at,
/// number)`, and the position names the last one finished, so the next run skips exactly
/// those, even inside a second that hundreds of issues share: a position that named only a
/// time would send the next run back to the start of that second, and a second whose
/// follow-ups cost more than one run's budget would be read from its start on every run. Each
/// run lists from the position until its open issues span two seconds or the listing ends
/// (`feed_reserve`), so it has issues to finish whenever any remain; every issue it finishes
/// moves the position forward. A run finishes none only when the budget left after listing
/// does not cover one issue's follow-ups (three requests at most); listing a second's issues
/// costs one request a hundred, so at the default budget of 600 that takes about 59,000 issues
/// changed in one second.
///
/// The commits cannot stall either: a commit listing longer than one run's budget goes on in
/// the next run from the page after the last one read (`reading`), see `read_commits`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Position {
    /// The issues feed lists the issues changed at or after this time…
    pub(super) resume: DateTime<Utc>,
    /// …except, among those changed in that very second, the ones numbered up to this one,
    /// which an earlier run finished.
    pub(super) after: Option<u64>,
    /// How many issues of that second after `after`, or from its start, the stream passed that a
    /// pattern names: the cursor names none of them, and this count tells it from the cursor it
    /// was moved on from, so an issue the state keeps beside it ([`Skip`]) applies to it alone.
    pub(super) past: u64,
    /// The follow-ups changed since this time are listed again, and so are the commits since
    /// it when no head is known: a comment on an issue a run did not finish can be anywhere
    /// after it.
    pub(super) stored: DateTime<Utc>,
    /// The default branch head whose commits are stored.
    pub(super) head: Option<String>,
    /// A commit listing an earlier run stopped part way through.
    pub(super) reading: Option<Reading>,
    /// A stream a rewind handed this position ([`rewind_cursor`]): its commits are read as the
    /// branch head's history since `stored`, and once that listing ends, as the comparison of
    /// `head`, the head the stream held, with that branch head.
    pub(super) rewound: bool,
}

/// A commit listing that a run stopped in, of which pages 1 to `pages` are read: the history of
/// `target` dated since the stream's stored time, newest first (`reading=`), or, when
/// `comparison`, the commits `target` has that the stored head lacks, oldest first
/// (`comparing=`).
///
/// Either listing names commits, not a branch, and a commit's history never changes, so the
/// same page holds the same commits in every later run, and the next run goes on from the page
/// after these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Reading {
    pub(super) target: String,
    pub(super) pages: u32,
    pub(super) comparison: bool,
}

impl Reading {
    /// Reads `<sha>:<pages>`.
    fn parse(value: &str, comparison: bool) -> Result<Self> {
        let (target, pages) = value
            .split_once(':')
            .filter(|(target, _)| is_sha(target))
            .with_context(|| format!("{value} is not <sha>:<pages>"))?;
        Ok(Self {
            target: target.to_owned(),
            pages: pages.parse().with_context(|| format!("pages in {value}"))?,
            comparison,
        })
    }
}

impl Position {
    pub(super) fn read(
        cursor: Option<&str>,
        window_end: DateTime<Utc>,
        backfill_hours: u32,
    ) -> Result<Self> {
        let Some(cursor) = cursor else {
            let start = window_start(None, window_end, backfill_hours)?;
            return Ok(Self {
                resume: start,
                after: None,
                past: 0,
                stored: start,
                head: None,
                reading: None,
                rewound: false,
            });
        };
        match TokenCursor::parse(cursor) {
            TokenCursor::Time(time) => Ok(Self {
                resume: time,
                after: None,
                past: 0,
                stored: time,
                head: None,
                reading: None,
                rewound: false,
            }),
            TokenCursor::Token {
                token,
                stored_through: Some(stored),
            } => match token.strip_prefix("feed=") {
                Some(fields) => Self::fields(fields, stored)
                    .with_context(|| format!("parsing source cursor {cursor}")),
                None => Ok(Self {
                    resume: parse_time(token)
                        .with_context(|| format!("parsing source cursor {cursor}"))?,
                    after: None,
                    past: 0,
                    stored,
                    head: None,
                    reading: None,
                    rewound: false,
                }),
            },
            TokenCursor::Token {
                stored_through: None,
                ..
            } => {
                bail!(
                    "parsing source cursor {cursor}: it is neither a time nor <position>@<stored>"
                )
            }
        }
    }

    /// Reads `<time>[,issue=<number>][,past=<count>][,head=<sha>][,rewound][,reading=<sha>:<pages>|,comparing=<sha>:<pages>]`.
    fn fields(fields: &str, stored: DateTime<Utc>) -> Result<Self> {
        let mut parts = fields.split(',');
        let resume = parse_time(parts.next().unwrap_or_default())?;
        let mut position = Self {
            resume,
            after: None,
            past: 0,
            stored,
            head: None,
            reading: None,
            rewound: false,
        };
        for part in parts {
            if part == "rewound" {
                position.rewound = true;
                continue;
            }
            match part.split_once('=') {
                Some(("issue", number)) => {
                    position.after =
                        Some(number.parse().with_context(|| format!("issue {number}"))?);
                }
                Some(("past", count)) => {
                    position.past = count.parse().with_context(|| format!("past {count}"))?;
                }
                Some(("head", sha)) if is_sha(sha) => position.head = Some(sha.to_owned()),
                Some(("reading", reading)) => {
                    position.reading = Some(Reading::parse(reading, false)?);
                }
                Some(("comparing", reading)) => {
                    position.reading = Some(Reading::parse(reading, true)?);
                }
                _ => bail!("unknown field {part}"),
            }
        }
        Ok(position)
    }

    /// The cursor that names this position.
    pub(super) fn cursor(&self) -> String {
        if self.after.is_none()
            && self.past == 0
            && self.head.is_none()
            && self.reading.is_none()
            && !self.rewound
        {
            return if self.resume == self.stored {
                rfc3339(self.stored)
            } else {
                token_cursor(&rfc3339(self.resume), self.stored)
            };
        }
        let mut fields = vec![format!("feed={}", rfc3339(self.resume))];
        if let Some(number) = self.after {
            fields.push(format!("issue={number}"));
        }
        if self.past > 0 {
            fields.push(format!("past={}", self.past));
        }
        if let Some(head) = &self.head {
            fields.push(format!("head={head}"));
        }
        if self.rewound {
            fields.push("rewound".to_owned());
        }
        if let Some(reading) = &self.reading {
            let field = if reading.comparison {
                "comparing"
            } else {
                "reading"
            };
            fields.push(format!("{field}={}:{}", reading.target, reading.pages));
        }
        token_cursor(&fields.join(","), self.stored)
    }

    /// Whether the issue at `key` is one the feed still has to finish.
    pub(super) fn open(&self, (time, number): FeedKey) -> bool {
        time > self.resume || (time == self.resume && self.after.is_none_or(|after| number > after))
    }

    /// Where the stream resumes, in words.
    pub(super) fn describe(&self) -> String {
        let time = rfc3339(self.resume);
        let feed = self.after.map_or_else(
            || format!("the issues changed since {time}"),
            |number| format!("the issues after #{number}, changed {time}"),
        );
        let described = match &self.reading {
            Some(reading) if reading.comparison => format!(
                "{feed}, and the comparison with {} from page {}",
                reading.target,
                reading.pages + 1
            ),
            Some(reading) => format!(
                "{feed}, and the commits of {} from page {}",
                reading.target,
                reading.pages + 1
            ),
            None => feed,
        };
        match self.head.as_deref().filter(|_| self.rewound) {
            Some(head) => format!("{described}, then the comparison from {head}"),
            None => described,
        }
    }
}

/// The cursor a rewind ([`crate::rewind`]) hands a stream whose cursor is `stored`, so it reads
/// from `from`: the issues feed and every follow-up since `from`, the branch head's commits
/// since `from`, and then the commits that head has which the head the stream held lacks
/// ([`Position::rewound`]), so a commit of a branch merged since the last fetch and dated before
/// `from` is read too. A stream that held no head, or whose cursor this build cannot read, is
/// handed the bare time. The lists stream of the person's items outside the listed repositories
/// keeps the items its cursor names, each read from `from` at the latest, and searches from
/// `from` ([`super::outside::Cursor::rewound`]).
pub(crate) fn rewind_cursor(stored: Option<&str>, from: DateTime<Utc>) -> String {
    if let Some(Ok(lists)) = stored.and_then(super::outside::Cursor::parse) {
        return lists.rewound(from).to_string();
    }
    let head = stored
        .and_then(|cursor| Position::read(Some(cursor), from, 0).ok())
        .and_then(|position| position.head);
    Position {
        resume: from,
        after: None,
        past: 0,
        stored: from,
        rewound: head.is_some(),
        head,
        reading: None,
    }
    .cursor()
}

fn parse_time(raw: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(raw)
        .with_context(|| format!("parsing time {raw}"))?
        .with_timezone(&Utc))
}

/// Whether `value` reads as a commit id, which goes into a URL path.
pub(super) fn is_sha(value: &str) -> bool {
    (7..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub(super) fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Secs, true)
}
