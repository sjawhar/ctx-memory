//! The three fixed joins that bring the records of other threads into a thread's unit. Each
//! fires on a new message of the thread:
//!
//! 1. Same author, same container: the message's author wrote a message in the same Slack
//!    channel, GitHub repository or Gmail thread that an open record cites, and the message is
//!    on or after a day the record names (`due`, `revisit_by` or `date`), comparing UTC days.
//! 2. Reference: the message names an item an open record or a meeting cites: a pointer,
//!    `owner/repo#N`, a GitHub, Slack or Drive link, or a key the record's `tracked_by` names.
//! 3. Meeting series: the message is a meeting's Gemini notes (by the stored `title` field), a
//!    transcript of a stream `extract.toml` names (by the recording start its text names, else
//!    its stored time), or a Calendar event. Its event's own meeting record, and the earlier
//!    meeting records of the event's series within 30 days that still hold an open row, are
//!    candidates.
//!
//! A record that cites the thread is the unit's record, never a candidate. At most
//! [`MAX_CANDIDATES`] are given: join 3's first, then by their newest cited message.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use anyhow::Result;
use chrono::{DateTime, Duration, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use super::{container, meeting, pattern, Sources};
use crate::delta::cited_pointers;
use crate::store::Stored;

/// The most candidates one unit gives.
pub const MAX_CANDIDATES: usize = 12;

/// How far from a meeting's start its notes or transcript may be stamped and still be its own.
pub const MEETING_SLACK: Duration = Duration::minutes(60);

/// How far before a meeting an earlier meeting of its series may be and still be a candidate.
pub const SERIES_DAYS: i64 = 30;

/// The time zones Gemini notes are read in, each a fixed offset from UTC in minutes. `CST` and
/// `BST` are read as US Central Standard Time and British Summer Time; a zone the table does not
/// hold, such as `IST`, which names three, matches no event.
pub const GEMINI_ZONES: [(&str, i32); 13] = [
    ("UTC", 0),
    ("GMT", 0),
    ("BST", 60),
    ("CET", 60),
    ("CEST", 120),
    ("EST", -300),
    ("EDT", -240),
    ("CST", -360),
    ("CDT", -300),
    ("MST", -420),
    ("MDT", -360),
    ("PST", -480),
    ("PDT", -420),
];

/// The offset [`GEMINI_ZONES`] reads `zone` at, in minutes, or `None` for a zone it does not
/// hold.
#[must_use]
pub fn zone_offset(zone: &str) -> Option<i32> {
    GEMINI_ZONES
        .iter()
        .find(|(name, _)| *name == zone)
        .map(|(_, offset)| *offset)
}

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
    /// Their zone is not in [`GEMINI_ZONES`].
    NotInTable,
    /// Their zone is in the table, and no stored event of their title starts within
    /// [`MEETING_SLACK`] of their time.
    NoEvent,
}

/// Gemini notes that matched no event, and why.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct ZoneMiss {
    pub message: String,
    pub zone: String,
    pub miss: Miss,
}

/// What the joins found: the candidates' paths in the order the unit gives them, each with how
/// it was found, and the notes that matched no event.
pub(crate) struct Joined {
    pub(crate) candidates: Vec<(String, Vec<FoundBy>)>,
    pub(crate) zone_misses: Vec<ZoneMiss>,
}

/// Gemini's notes title: `<event title> - <YYYY/MM/DD HH:MM TZ> - Notes by Gemini`.
static GEMINI_TITLE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<event>.+?)\s+-\s+(?P<day>\d{4}/\d{2}/\d{2}) (?P<time>\d{2}:\d{2}) (?P<zone>[A-Za-z]+)\s+-\s+Notes by Gemini\s*$",
    )
});

/// The audio file a transcript was made from, named for its recording's UTC start.
static AUDIO_NAME: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"audio-([0-9]{14})\.mp3"));

/// `owner/repo#N` written as text.
static ITEM_SHORTHAND: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^A-Za-z0-9_./:-])([A-Za-z0-9][A-Za-z0-9-]*/[A-Za-z0-9._-]+)#([0-9]+)\b")
});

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

/// The parts of a Gemini notes title: the event's title as written, its local time and zone.
#[derive(Debug, PartialEq, Eq)]
pub struct Notes<'a> {
    pub event: &'a str,
    pub local: NaiveDateTime,
    pub zone: &'a str,
}

/// Reads `title` as a Gemini notes title, or `None` when it is not one.
///
/// # Errors
///
/// Returns an error when the notes title pattern does not build.
pub fn gemini_notes(title: &str) -> Result<Option<Notes<'_>>> {
    let Some(captures) = pattern(&GEMINI_TITLE, "the Gemini notes title pattern")?.captures(title)
    else {
        return Ok(None);
    };
    let part = |name: &str| captures.name(name).map(|found| found.as_str());
    let (Some(event), Some(day), Some(time), Some(zone)) =
        (part("event"), part("day"), part("time"), part("zone"))
    else {
        return Ok(None);
    };
    Ok(
        NaiveDateTime::parse_from_str(&format!("{day} {time}"), "%Y/%m/%d %H:%M")
            .ok()
            .map(|local| Notes { event, local, zone }),
    )
}

/// The recording start a transcript's text names: the UTC time of the first
/// `audio-<yyyymmddHHMMSS>.mp3` it holds, or `None` when it names none or the first name is no
/// valid time.
///
/// # Errors
///
/// Returns an error when the audio name pattern does not build.
pub fn named_start(text: &str) -> Result<Option<DateTime<Utc>>> {
    Ok(pattern(&AUDIO_NAME, "the audio name pattern")?
        .captures(text)
        .and_then(|captures| captures.get(1))
        .and_then(|stamp| NaiveDateTime::parse_from_str(stamp.as_str(), "%Y%m%d%H%M%S").ok())
        .map(|start| start.and_utc()))
}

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
    let series = meeting_series(sources, new, citing, &mut zone_misses)?;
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

/// Join 1.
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
        if citing.contains(path.as_ref()) || !doc.front.is_open_item() {
            continue;
        }
        let Some(first_day) = [doc.front.due, doc.front.revisit_by, doc.front.date]
            .into_iter()
            .flatten()
            .min()
        else {
            continue;
        };
        let mut fired: Option<(NaiveDate, &str)> = None;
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
                if *day >= first_day && fired.is_none_or(|(known, _)| *day < known) {
                    fired = Some((*day, message));
                }
            }
        }
        if let Some((_, message)) = fired {
            found.push((
                path.into_owned(),
                FoundBy::Author {
                    message: message.to_owned(),
                },
            ));
        }
    }
    Ok(found)
}

/// The thread keys of the items `text` names, by every form join 2 reads but tracker keys.
fn named_items(sources: &Sources<'_>, text: &str) -> Result<BTreeSet<String>> {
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

/// Join 2.
fn references(
    sources: &Sources<'_>,
    key: &str,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
) -> Result<Vec<(String, FoundBy)>> {
    let tracker_key = pattern(&KEY, "the tracker key pattern")?;
    let mut items = BTreeMap::<String, &str>::new();
    let mut keys = BTreeMap::<String, &str>::new();
    for message in new {
        let record = &message.record;
        let text = match &record.title {
            Some(title) => format!("{title}\n{}", record.text),
            None => record.text.clone(),
        };
        for item in named_items(sources, &text)? {
            if item != key {
                items.entry(item).or_insert(record.pointer.as_str());
            }
        }
        for found in tracker_key.find_iter(&text) {
            keys.entry(found.as_str().to_owned())
                .or_insert(record.pointer.as_str());
        }
    }
    let mut found = Vec::new();
    if items.is_empty() && keys.is_empty() {
        return Ok(found);
    }
    for doc in &sources.tree.docs {
        let path = doc.rel.to_string_lossy();
        if citing.contains(path.as_ref()) || !(doc.front.is_open_item() || doc.front.is_meeting()) {
            continue;
        }
        let by_item = sources
            .citing
            .keys_of(&path)
            .find_map(|cited| items.get(cited).copied());
        let by_key = || {
            keys.iter().find_map(|(tracker_key, message)| {
                doc.front
                    .tracked_by
                    .iter()
                    .any(|address| names_id(address, tracker_key, |next| !next.is_ascii_digit()))
                    .then_some(*message)
            })
        };
        if let Some(message) = by_item.or_else(by_key) {
            found.push((
                path.into_owned(),
                FoundBy::Reference {
                    message: message.to_owned(),
                },
            ));
        }
    }
    Ok(found)
}

/// Join 3: for each new message that is a meeting's notes, transcript or event, the records of
/// its event's series.
fn meeting_series(
    sources: &Sources<'_>,
    new: &[&Stored],
    citing: &BTreeSet<&str>,
    misses: &mut Vec<ZoneMiss>,
) -> Result<Vec<(String, FoundBy)>> {
    let mut found: Vec<(String, FoundBy, Option<NaiveDate>)> = Vec::new();
    for message in new {
        let Some(event) = event_of(sources, message, misses)? else {
            continue;
        };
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

/// When a stored Calendar event ends, as its raw data says, or its start when it says nothing.
fn event_end(event: &Stored) -> DateTime<Utc> {
    let end = event.record.raw.get("end");
    end.and_then(|end| end.get("dateTime"))
        .and_then(serde_json::Value::as_str)
        .and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|time| time.with_timezone(&Utc))
        .or_else(|| {
            end.and_then(|end| end.get("date"))
                .and_then(serde_json::Value::as_str)
                .and_then(|text| NaiveDate::parse_from_str(text, "%Y-%m-%d").ok())
                .and_then(|day| day.and_hms_opt(0, 0, 0))
                .map(|time| time.and_utc())
        })
        .unwrap_or(event.record.ts)
}

/// The event join 3 matches `message` to: the event its Gemini notes title names, the event a
/// transcript was recorded in, or the Calendar event the message is. Notes that match no event
/// are noted in `misses`, with why.
fn event_of(
    sources: &Sources<'_>,
    message: &Stored,
    misses: &mut Vec<ZoneMiss>,
) -> Result<Option<Stored>> {
    let record = &message.record;
    match sources.kind(&message.source) {
        Some("calendar") => Ok(Some(message.clone())),
        Some("drive") => {
            let notes = record
                .title
                .as_deref()
                .map(gemini_notes)
                .transpose()?
                .flatten();
            if let Some(notes) = notes {
                let miss = |miss| ZoneMiss {
                    message: record.pointer.clone(),
                    zone: notes.zone.to_owned(),
                    miss,
                };
                let Some(offset) = zone_offset(notes.zone) else {
                    misses.push(miss(Miss::NotInTable));
                    return Ok(None);
                };
                let at = notes.local.and_utc() - Duration::minutes(i64::from(offset));
                let matched = events_between(sources, at - MEETING_SLACK, at + MEETING_SLACK)?
                    .into_iter()
                    .filter(|event| {
                        event
                            .record
                            .title
                            .as_deref()
                            .is_some_and(|title| same_title(title, notes.event))
                    })
                    .min_by_key(|event| (event.record.ts - at).abs());
                if matched.is_none() {
                    misses.push(miss(Miss::NoEvent));
                }
                return Ok(matched);
            }
            if sources.transcript_streams.contains(&record.stream) {
                // A transcript's file is written when its recording ends, which can be hours
                // after its event; the recording's start, which its text names when it names
                // its audio, is the time to match.
                let at = named_start(&record.text)?.unwrap_or(record.ts);
                let events = events_between(sources, at - Duration::days(1), at + MEETING_SLACK)?;
                return Ok(events
                    .into_iter()
                    .filter(|event| {
                        let starts = event.record.ts;
                        (starts <= at && at <= event_end(event))
                            || (starts - at).abs() <= MEETING_SLACK
                    })
                    .min_by_key(|event| (event.record.ts - at).abs()));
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
        let notes = gemini_notes("Weekly sync  - 2026/10/30 10:28 PDT - Notes by Gemini")?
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
