//! The three fixed joins that bring the records of other threads into a thread's unit. Each
//! fires on a new message of the thread:
//!
//! 1. Same author, same container: the message's author wrote a message in the same Slack
//!    channel, GitHub repository or Gmail thread that an open record cites, and the message is
//!    on or after a day the record names (`due`, `revisit_by` or `date`), comparing UTC days.
//! 2. Reference: the message names an item an open record or a meeting cites: a pointer,
//!    `owner/repo#N`, a GitHub, Slack or Drive link, or a key the record's `tracked_by` names. In
//!    a GitHub message `#N` alone is an item of the message's own repository.
//! 3. Meeting series: the message is a meeting's Gemini notes (by the stored `title` field), a
//!    transcript of a stream `extract.toml` names (by the recording start its text names, else
//!    its stored time), or a Calendar event. Notes and transcripts join the event their time is
//!    at ([`at_event`]: inside its span, or within [`MEETING_SLACK`] of its start). Its event's
//!    own meeting record, and the earlier meeting records of the event's series within 30 days
//!    that still hold an open row, are candidates.
//!
//! A record that cites the thread is the unit's record, never a candidate. At most
//! [`MAX_CANDIDATES`] are given: join 3's first, then by their newest cited message.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{container, meeting, pattern, Sources};
use crate::delta::cited_pointers;
use crate::open::is_listed;
use crate::store::Stored;
use crate::thread::{at_event, event_end, notes_title, recording_start, MEETING_SLACK};

/// The most candidates one unit gives.
pub const MAX_CANDIDATES: usize = 12;

/// How far before a meeting an earlier meeting of its series may be and still be a candidate.
pub const SERIES_DAYS: i64 = 30;

/// A series candidate's meeting: the matched event's own, or an earlier one of its series.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Meeting {
    Own,
    Earlier,
}

/// How a join found a candidate: which join, the new message that fired it, and for join 3 the
/// event it matched and which meeting of the series the candidate is.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "join", rename_all = "snake_case")]
pub enum FoundBy {
    Author {
        message: String,
    },
    Reference {
        message: String,
    },
    Series {
        message: String,
        event: String,
        meeting: Meeting,
    },
}

/// Why Gemini notes matched no event.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Miss {
    /// Their zone is neither in [`crate::thread::NOTES_ZONES`] nor a GMT or UTC offset.
    NotInTable,
    /// Their zone gives a time, and no stored event of their title is at it ([`at_event`]).
    NoEvent,
}

/// Gemini notes that matched no event, and why.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ZoneMiss {
    pub message: String,
    pub zone: String,
    pub miss: Miss,
}

/// The Calendar event a meeting's notes, transcript or event is matched to, and when it starts.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Matched {
    pub event: String,
    pub start: DateTime<Utc>,
}

/// What the joins found: the candidates' paths in the order the unit gives them, each with how
/// it was found, the Calendar event of each new message that is a meeting's notes, transcript or
/// event, by the message's pointer, and the notes that matched no event.
pub(crate) struct Joined {
    pub(crate) candidates: Vec<(String, Vec<FoundBy>)>,
    pub(crate) events: BTreeMap<String, Matched>,
    pub(crate) zone_misses: Vec<ZoneMiss>,
}

/// `owner/repo#N` written as text.
static ITEM_SHORTHAND: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9_./:-])([A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9._-]+)#([0-9]+)\b")
});

/// `#N` written as text: in a GitHub message, item N of the message's own repository.
static OWN_ITEM: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"(?:^|[^A-Za-z0-9_/&#.-])#([0-9]+)\b"));

/// A GitHub issue or pull request link.
static GITHUB_LINK: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"https?://github\.com/([A-Za-z0-9-]+/[A-Za-z0-9._-]+)/(?:issues|pull)/([0-9]+)")
});

/// A Drive or Docs link, by its file id.
static DRIVE_LINK: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"https?://(?:docs|drive)\.google\.com/(?:[A-Za-z0-9_./-]*?/d/([A-Za-z0-9_-]{20,})|[A-Za-z0-9_./-]*?[?&]id=([A-Za-z0-9_-]{20,}))",
    )
});

/// A tracker key such as `EXAMPLE-42`.
static KEY: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"\b[A-Z][A-Z0-9]+-[0-9]+\b"));

/// A title with each run of whitespace one space and its ends trimmed: the form two titles are
/// compared in.
#[must_use]
pub fn normalized(title: &str) -> String {
    title.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether two titles are one once each is [`normalized`].
#[must_use]
pub fn same_title(left: &str, right: &str) -> bool {
    normalized(left) == normalized(right)
}

/// Runs the three joins over `new` messages of the thread `key`, whose citing records are
/// `citing`.
pub(crate) fn find(
    sources: &Sources<'_>,
    key: &str,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
) -> Result<Joined> {
    let mut zone_misses = Vec::new();
    let mut events = BTreeMap::new();
    let series = meeting_series(sources, new, citing, &mut events, &mut zone_misses)?;
    let mut others = BTreeMap::<String, Vec<FoundBy>>::new();
    for (path, found) in same_author(sources, new, citing)?
        .into_iter()
        .chain(references(sources, key, new, citing)?)
    {
        let found_by = others.entry(path).or_default();
        if !found_by.contains(&found) {
            found_by.push(found);
        }
    }
    let mut candidates: Vec<(String, Vec<FoundBy>)> = Vec::new();
    for (path, found) in series {
        let mut found_by = vec![found];
        if let Some(more) = others.remove(&path) {
            found_by.extend(more);
        }
        candidates.push((path, found_by));
    }
    let mut rest = Vec::new();
    for (path, found_by) in others {
        let newest = newest_cited(sources, &path)?;
        rest.push((newest, path, found_by));
    }
    rest.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    candidates.extend(rest.into_iter().map(|(_, path, found_by)| (path, found_by)));
    candidates.truncate(MAX_CANDIDATES);
    Ok(Joined {
        candidates,
        events,
        zone_misses,
    })
}

/// The newest time among the stored messages the record at `path` cites.
fn newest_cited(sources: &Sources<'_>, path: &str) -> Result<Option<DateTime<Utc>>> {
    let mut newest = None;
    for pointer in sources.citing.pointers_of(path) {
        if let Some(found) = sources.store.authorship(pointer)? {
            newest = newest.max(Some(found.ts));
        }
    }
    Ok(newest)
}

/// Who wrote a message, as two messages are compared: by the source's id for its author where
/// it keeps one, and by name, without regard to case, where it does not.
fn identity(author: Option<&str>, author_id: Option<&str>) -> Option<String> {
    author_id
        .map(|id| format!("id:{id}"))
        .or_else(|| author.map(|name| format!("name:{}", name.trim().to_lowercase())))
}

/// Join 1: an open item whose cited source's author wrote a new message in the same container,
/// on or after the item's first date. Every such message is recorded, since each may change it.
fn same_author(
    sources: &Sources<'_>,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
) -> Result<Vec<(String, FoundBy)>> {
    let mut written = BTreeMap::<(String, String), Vec<(NaiveDate, &str)>>::new();
    for message in new {
        let record = &message.record;
        let (Some(place), Some(who)) = (
            container(
                sources.kind(&message.source),
                &record.stream,
                &record.thread_key(),
            ),
            identity(record.author.as_deref(), record.author_id.as_deref()),
        ) else {
            continue;
        };
        written
            .entry((place, who))
            .or_default()
            .push((record.ts.date_naive(), record.pointer.as_str()));
    }
    let mut found = Vec::new();
    if written.is_empty() {
        return Ok(found);
    }
    for doc in &sources.tree.docs {
        let path = doc.rel.to_string_lossy();
        if citing.contains(path.as_ref()) || !is_listed(doc, None) {
            continue;
        }
        let Some(first_day) = [doc.front.due, doc.front.revisit_by, doc.front.date]
            .into_iter()
            .flatten()
            .min()
        else {
            continue;
        };
        let mut fired: Vec<(NaiveDate, &str)> = Vec::new();
        for pointer in sources.citing.pointers_of(&path) {
            let Some(cited) = sources.store.authorship(pointer)? else {
                continue;
            };
            let (Some(place), Some(who)) = (
                container(
                    sources.kind(&cited.source),
                    &cited.stream,
                    &cited.thread_key,
                ),
                identity(cited.author.as_deref(), cited.author_id.as_deref()),
            ) else {
                continue;
            };
            for (day, message) in written.get(&(place, who)).into_iter().flatten() {
                if *day >= first_day && !fired.iter().any(|(_, known)| known == message) {
                    fired.push((*day, message));
                }
            }
        }
        fired.sort_unstable();
        for (_, message) in fired {
            found.push((
                path.to_string(),
                FoundBy::Author {
                    message: message.to_owned(),
                },
            ));
        }
    }
    Ok(found)
}

/// The thread keys of the items `text` names, by every form join 2 reads but tracker keys.
/// `repository` is the one a GitHub message is in, whose items it may name by number alone.
fn named_items(
    sources: &Sources<'_>,
    repository: Option<&str>,
    text: &str,
) -> Result<BTreeSet<String>> {
    let mut pointers: Vec<String> = cited_pointers(text, sources.schemes).into_iter().collect();
    let schemes = |kind: &str| {
        sources
            .schemes_of
            .get(kind)
            .cloned()
            .unwrap_or_else(|| vec![kind.to_owned()])
    };
    let github = schemes("github");
    for built in [
        pattern(&ITEM_SHORTHAND, "the item shorthand pattern")?,
        pattern(&GITHUB_LINK, "the GitHub link pattern")?,
    ] {
        for captures in built.captures_iter(text) {
            if let (Some(repository), Some(number)) = (captures.get(1), captures.get(2)) {
                for scheme in &github {
                    pointers.push(format!(
                        "{scheme}:{}#{}",
                        repository.as_str(),
                        number.as_str()
                    ));
                }
            }
        }
    }
    if let Some(repository) = repository {
        for captures in pattern(&OWN_ITEM, "the own item pattern")?.captures_iter(text) {
            // The label of a Markdown link: the link names the item.
            let Some(number) = captures
                .get(1)
                .filter(|number| !text[number.end()..].starts_with("]("))
            else {
                continue;
            };
            for scheme in &github {
                pointers.push(format!("{scheme}:{repository}#{}", number.as_str()));
            }
        }
    }
    let drive = schemes("drive");
    for captures in pattern(&DRIVE_LINK, "the Drive link pattern")?.captures_iter(text) {
        if let Some(id) = captures.get(1).or_else(|| captures.get(2)) {
            for scheme in &drive {
                pointers.push(format!("{scheme}:{}", id.as_str()));
            }
        }
    }
    pointers
        .iter()
        .map(|pointer| sources.key_of(pointer))
        .collect()
}

/// Join 2: an open item or meeting whose cited item a new message names, or whose tracker key
/// it names. Every such message is recorded, since each may change it.
fn references(
    sources: &Sources<'_>,
    key: &str,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
) -> Result<Vec<(String, FoundBy)>> {
    let tracker_key = pattern(&KEY, "the tracker key pattern")?;
    let mut items = BTreeMap::<String, Vec<&str>>::new();
    let mut keys = BTreeMap::<String, Vec<&str>>::new();
    for message in new {
        let record = &message.record;
        let pointer = record.pointer.as_str();
        let text = match &record.title {
            Some(title) => format!("{title}\n{}", record.text),
            None => record.text.clone(),
        };
        let repository = match sources.kind(&message.source) {
            Some("github") => record.stream.strip_prefix("github:"),
            _ => None,
        };
        for item in named_items(sources, repository, &text)? {
            if item != key {
                items.entry(item).or_default().push(pointer);
            }
        }
        for found in tracker_key.find_iter(&text) {
            let named = keys.entry(found.as_str().to_owned()).or_default();
            if !named.contains(&pointer) {
                named.push(pointer);
            }
        }
    }
    let mut found = Vec::new();
    if items.is_empty() && keys.is_empty() {
        return Ok(found);
    }
    for doc in &sources.tree.docs {
        let path = doc.rel.to_string_lossy();
        if citing.contains(path.as_ref()) || !(is_listed(doc, None) || doc.front.is_meeting()) {
            continue;
        }
        let mut messages: Vec<&str> = Vec::new();
        let by_item = sources
            .citing
            .keys_of(&path)
            .filter_map(|cited| items.get(cited))
            .flatten();
        let by_key =
            keys.iter()
                .filter(|(tracker_key, _)| {
                    doc.front.tracked_by.iter().any(|address| {
                        names_id(address, tracker_key, |next| !next.is_ascii_digit())
                    })
                })
                .flat_map(|(_, named)| named);
        for message in by_item.chain(by_key) {
            if !messages.contains(message) {
                messages.push(message);
            }
        }
        for message in messages {
            found.push((
                path.to_string(),
                FoundBy::Reference {
                    message: message.to_owned(),
                },
            ));
        }
    }
    Ok(found)
}

/// Join 3: for each new message that is a meeting's notes, transcript or event, the records of
/// its event's series. An event that is the only one to fit goes in `events`, whether or not it has
/// such a record.
fn meeting_series(
    sources: &Sources<'_>,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
    events: &mut BTreeMap<String, Matched>,
    misses: &mut Vec<ZoneMiss>,
) -> Result<Vec<(String, FoundBy)>> {
    let mut found: Vec<(String, FoundBy, Option<NaiveDate>)> = Vec::new();
    for message in new {
        let Some(EventMatch { event, alone }) = event_of(sources, message, misses)? else {
            continue;
        };
        if alone {
            events.insert(
                message.record.pointer.clone(),
                Matched {
                    event: event.record.pointer.clone(),
                    start: event.record.ts,
                },
            );
        }
        for (path, meeting, date) in series_records(sources, &event, citing)? {
            if found.iter().any(|(known, ..)| *known == path) {
                continue;
            }
            let by = FoundBy::Series {
                message: message.record.pointer.clone(),
                event: event.record.pointer.clone(),
                meeting,
            };
            found.push((path, by, date));
        }
    }
    // The event's own meeting first, then the earlier meetings of its series, newest first.
    found.sort_by(|left, right| {
        own_first(&left.1)
            .cmp(&own_first(&right.1))
            .then_with(|| right.2.cmp(&left.2))
            .then_with(|| left.0.cmp(&right.0))
    });
    Ok(found.into_iter().map(|(path, by, _)| (path, by)).collect())
}

/// How a series candidate sorts: the event's own meeting before the earlier ones.
fn own_first(found: &FoundBy) -> bool {
    !matches!(
        found,
        FoundBy::Series {
            meeting: Meeting::Own,
            ..
        }
    )
}

/// The stored Calendar events of the configured Calendar sources whose start is within `from`
/// and `to`.
fn events_between(
    sources: &Sources<'_>,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> Result<Vec<Stored>> {
    let calendars: Vec<String> = sources
        .kinds
        .iter()
        .filter(|(_, kind)| kind.as_str() == "calendar")
        .map(|(id, _)| id.clone())
        .collect();
    sources.store.delivered_between(&calendars, from, to)
}

/// How long before notes or a transcript an event may start and still be read for them: a
/// meeting may run for hours, and a transcript's file is written when its recording ends.
const EVENT_LOOKBACK: Duration = Duration::days(1);

/// The event join 3 matches a message to, and whether it is the only one that fits, however many
/// calendars hold it. The nearest of several is a guess: good enough to find a series' records by, not
/// to write in one.
struct EventMatch {
    event: Stored,
    alone: bool,
}

/// The stored Calendar event a meeting's notes or transcript made at `at` joins: one their time
/// is at ([`at_event`]: inside its span, or within [`MEETING_SLACK`] of its start), whose title
/// is `title` once normalized when one is given, the one starting nearest `at` when several
/// are.
fn event_at(
    sources: &Sources<'_>,
    at: DateTime<Utc>,
    title: Option<&str>,
) -> Result<Option<EventMatch>> {
    let events: Vec<Stored> = events_between(sources, at - EVENT_LOOKBACK, at + MEETING_SLACK)?
        .into_iter()
        .filter(|event| {
            title.is_none_or(|title| {
                event
                    .record
                    .title
                    .as_deref()
                    .is_some_and(|stored| same_title(stored, title))
            }) && at_event(event.record.ts, event_end(&event.record), at)
        })
        .collect();
    let ids: BTreeSet<&str> = events
        .iter()
        .map(|event| event_id(event).unwrap_or(&event.record.pointer))
        .collect();
    let alone = ids.len() == 1;
    Ok(events
        .into_iter()
        .min_by_key(|event| (event.record.ts - at).abs())
        .map(|event| EventMatch { event, alone }))
}

/// The event join 3 matches `message` to: the event its Gemini notes title names, the event a
/// transcript was recorded in, or the Calendar event the message is. Notes that match no event
/// are noted in `misses`, with why.
fn event_of(
    sources: &Sources<'_>,
    message: &Stored,
    misses: &mut Vec<ZoneMiss>,
) -> Result<Option<EventMatch>> {
    let record = &message.record;
    match sources.kind(&message.source) {
        Some("calendar") => Ok(Some(EventMatch {
            event: message.clone(),
            alone: true,
        })),
        Some("drive") => {
            let notes = record
                .title
                .as_deref()
                .map(notes_title)
                .transpose()?
                .flatten();
            if let Some(notes) = notes {
                let miss = |miss| ZoneMiss {
                    message: record.pointer.clone(),
                    zone: notes.zone.to_owned(),
                    miss,
                };
                let Some(at) = notes.time.at else {
                    misses.push(miss(Miss::NotInTable));
                    return Ok(None);
                };
                let matched = event_at(sources, at, Some(notes.event))?;
                if matched.is_none() {
                    misses.push(miss(Miss::NoEvent));
                }
                return Ok(matched);
            }
            if sources.meetings.transcript_streams.contains(&record.stream) {
                // The recording's start, which a transcript's text names when it names its
                // audio, is the time to match.
                let at = recording_start(&record.text)?.unwrap_or(record.ts);
                return event_at(sources, at, None);
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

/// The id of a stored Calendar event: its pointer's locator after the calendar.
fn event_id(event: &Stored) -> Option<&str> {
    let (_, locator) = event.record.pointer.split_once(':')?;
    locator.split_once('/').map(|(_, id)| id)
}

/// Whether `text` names `id` whole: after no letter or digit, and before nothing or a letter
/// `then` accepts.
fn names_id(text: &str, id: &str, then: impl Fn(char) -> bool) -> bool {
    text.match_indices(id).any(|(at, _)| {
        let before = text.get(..at).and_then(|text| text.chars().next_back());
        let after = text
            .get(at + id.len()..)
            .and_then(|text| text.chars().next());
        !before.is_some_and(|letter| letter.is_ascii_alphanumeric()) && after.is_none_or(&then)
    })
}

/// The meeting records join 3 gives for `event`: its own record, and the earlier records of its
/// series dated within [`SERIES_DAYS`] before it that still hold an open row, whatever their
/// status. Each with which meeting it is and its date.
fn series_records(
    sources: &Sources<'_>,
    event: &Stored,
    citing: &BTreeSet<&str>,
) -> Result<Vec<(String, Meeting, Option<NaiveDate>)>> {
    let Some(id) = event_id(event) else {
        return Ok(Vec::new());
    };
    let series = id.split('_').next().unwrap_or(id);
    let day = event.record.ts.date_naive();
    let mut found = Vec::new();
    for doc in &sources.tree.docs {
        let path = doc.rel.to_string_lossy();
        if citing.contains(path.as_ref()) || !doc.front.is_meeting() {
            continue;
        }
        let not_id = |letter: char| !(letter.is_ascii_alphanumeric() || letter == '_');
        if names_id(&doc.raw, id, not_id) {
            found.push((path.into_owned(), Meeting::Own, doc.front.date));
            continue;
        }
        let in_series = names_id(&doc.raw, series, |letter| {
            letter == '_' || !letter.is_ascii_alphanumeric()
        });
        let earlier = doc
            .front
            .date
            .is_some_and(|date| date < day && date >= day - Duration::days(SERIES_DAYS));
        if in_series && earlier && meeting::rows(doc, sources.tree)?.iter().any(|row| row.open) {
            found.push((path.into_owned(), Meeting::Earlier, doc.front.date));
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A notes title with a doubled space before its first dash and its event's stored title
    /// with a trailing space are not one title as stored, and are once normalized. A matcher
    /// that left the whitespace as stored would match no event.
    #[test]
    fn titles_with_stray_whitespace_match_only_once_normalized() -> anyhow::Result<()> {
        let notes = notes_title("Weekly sync  - 2026/10/30 10:28 PDT - Notes by Gemini")?
            .ok_or_else(|| anyhow::anyhow!("the notes title did not parse"))?;
        assert_eq!(notes.event, "Weekly sync");
        assert_eq!(notes.zone, "PDT");
        assert_ne!(notes.event, "Weekly sync ");
        assert!(same_title(notes.event, "Weekly sync "));
        Ok(())
    }

    /// A tracker key is named whole: not inside a longer key.
    #[test]
    fn a_tracker_key_is_named_whole() {
        let names = |address: &str| names_id(address, "EXAMPLE-42", |next| !next.is_ascii_digit());
        assert!(names("EXAMPLE-42"));
        assert!(names("tracker://EXAMPLE-42/ask/1"));
        assert!(!names("EXAMPLE-421"));
        assert!(!names("XEXAMPLE-42"));
    }
}
