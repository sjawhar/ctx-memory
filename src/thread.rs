//! Thread keys for stored source messages.

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::sync::LazyLock;

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, NaiveDate, NaiveDateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::context::Context;
use crate::delta::{cited_pointers, NewMessage};
use crate::eligibility::Eligibility;
use crate::output::printable;
use crate::pointer::{github_item_in_stream, Schemes};
use crate::record::Record;
use crate::store::Store;
use crate::tree::{Doc, Tree};

/// The title a meeting assistant gives the notes it writes: `<event title> - <YYYY/MM/DD HH:MM
/// TZ> - Notes by Gemini`, where the zone is a name such as `PST` or a GMT offset such as
/// `GMT+01:00`, the dashes may stand between more than one space, and the title may end in
/// spaces. Its parts are named `event`, `day`, `time` and `zone`. The one pattern every reader of
/// notes titles uses.
pub static NOTES_TITLE: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
    Regex::new(
        r"^(?P<event>.+?)\s+-\s+(?P<day>\d{4}/\d{2}/\d{2}) (?P<time>\d{2}:\d{2}) (?P<zone>[A-Za-z]+(?:[+-]\d{1,2}(?::\d{2})?)?)\s+-\s+Notes by Gemini\s*$",
    )
});

/// The audio file a transcript was made from, named for its recording's UTC start.
static AUDIO_NAME: LazyLock<Result<Regex, regex::Error>> =
    LazyLock::new(|| Regex::new(r"audio-([0-9]{14})\.mp3"));

/// The day a meeting assistant's notes title gives ([`NOTES_TITLE`]), as written, in the notes'
/// own zone; `None` when `title` is no notes title or its day is no date.
///
/// # Errors
///
/// Returns an error when the pattern does not build.
pub fn notes_day(title: &str) -> Result<Option<NaiveDate>> {
    let pattern = NOTES_TITLE
        .as_ref()
        .map_err(|error| anyhow!("the notes title pattern: {error}"))?;
    Ok(pattern
        .captures(title)
        .and_then(|captures| captures.name("day"))
        .and_then(|day| NaiveDate::parse_from_str(day.as_str(), "%Y/%m/%d").ok()))
}

/// The recording start a transcript's text names: the UTC time of the first
/// `audio-<yyyymmddHHMMSS>.mp3` it holds, or `None` when it names none or the first name is no
/// valid time.
///
/// # Errors
///
/// Returns an error when the pattern does not build.
pub fn recording_start(text: &str) -> Result<Option<DateTime<Utc>>> {
    let pattern = AUDIO_NAME
        .as_ref()
        .map_err(|error| anyhow!("the audio name pattern: {error}"))?;
    Ok(pattern
        .captures(text)
        .and_then(|captures| captures.get(1))
        .and_then(|stamp| NaiveDateTime::parse_from_str(stamp.as_str(), "%Y%m%d%H%M%S").ok())
        .map(|start| start.and_utc()))
}

/// The source's explicit thread, a GitHub item, or the message itself.
#[must_use]
pub fn key(pointer: &str, thread: Option<&str>) -> String {
    thread
        .or_else(|| github_item(pointer))
        .unwrap_or(pointer)
        .to_owned()
}

/// A stored record's explicit thread, its source-scheme GitHub item, or its pointer.
/// Custom schemes need a canonical GitHub stream naming the same repository.
pub(crate) fn record_key(record: &Record) -> String {
    if record.thread.is_some() || record.pointer.starts_with("github:") {
        return key(&record.pointer, record.thread.as_deref());
    }
    github_item_in_stream(&record.pointer, &record.stream)
        .map_or(record.pointer.as_str(), |item| item.root)
        .to_owned()
}

/// The `github:<owner>/<repo>#<n>` item a GitHub pointer names: the issue or pull request
/// itself, or the item one of its comment, review or event forms belongs to. A commit, and a
/// pointer of any other scheme, names none.
pub(crate) fn github_item(pointer: &str) -> Option<&str> {
    let (_, suffix) = pointer.strip_prefix("github:")?.split_once('#')?;
    let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    pointer.get(..pointer.len() - suffix.len() + digits)
}

/// The thread key the store holds for `pointer`, or, for a message it does not hold, the key
/// [`key`] derives from the pointer and its `thread`.
///
/// # Errors
///
/// Returns an error when the store cannot read.
pub fn key_in(store: &Store, pointer: &str, thread: Option<&str>) -> Result<String> {
    Ok(store
        .thread_key_of(pointer)?
        .unwrap_or_else(|| key(pointer, thread)))
}

/// The exact stored key, configured GitHub item root, or context-free fallback,
/// in that order.
pub(crate) fn key_in_configured(store: &Store, schemes: &Schemes, pointer: &str) -> Result<String> {
    Ok(store.thread_key_of(pointer)?.unwrap_or_else(|| {
        schemes
            .github_item(pointer)
            .map_or_else(|| key(pointer, None), |item| item.root.to_owned())
    }))
}

/// One thread with new messages in an answer.
#[derive(Debug, Serialize)]
pub struct ThreadView {
    pub thread_key: String,
    /// The thread's messages the answer lists, each once, in the answer's order.
    pub new_pointers: Vec<String>,
    /// Each delivered occurrence, including its stored content version.
    pub delivered: Vec<Delivered>,
    /// The windows those messages are in, in the answer's order.
    pub windows: Vec<String>,
    /// The records that cite a message of the thread, by path.
    pub records: Vec<String>,
    /// The thread's stored messages the eligibility rule keeps.
    pub stored_messages: usize,
    pub streams: Vec<String>,
}

/// One occurrence of a new pointer in a waiting window.
#[derive(Debug, Serialize)]
pub struct Delivered {
    pub pointer: String,
    pub window: String,
    pub version: Option<String>,
}

/// The thread a `ctx thread` input names: a pointer's own, or one a record cites.
#[derive(Debug, Serialize)]
pub struct ThreadInfo {
    pub input: String,
    pub thread_key: String,
    /// The thread's stored messages the eligibility rule keeps.
    pub stored_messages: usize,
    /// The thread's stored messages the eligibility rule drops, such as a bot's: a thread whose
    /// `stored_messages` is 0 is still stored when this is not.
    pub dropped_messages: usize,
    pub records: Vec<String>,
    pub streams: Vec<String>,
    /// The thread's stored messages the eligibility rule keeps that have a title, oldest first.
    pub titled: Vec<Titled>,
}

/// A stored message the eligibility rule keeps that has a title, as `ctx thread` names it.
#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Titled {
    pub pointer: String,
    pub ts: DateTime<Utc>,
    pub stream: String,
    /// A document's name, an email's subject, a meeting assistant's notes title.
    pub title: String,
    /// The recording start its text names ([`recording_start`]), when it names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recording_start: Option<DateTime<Utc>>,
    /// For a message of a Calendar source, an event whose start is `ts`: when it ends
    /// ([`event_end`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_end: Option<DateTime<Utc>>,
}

/// When a stored Calendar event ends, as its raw data says: its end time, or midnight UTC of its
/// end date for an all-day event, or its start when it gives neither.
#[must_use]
pub fn event_end(event: &Record) -> DateTime<Utc> {
    let end = event.raw.get("end");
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
        .unwrap_or(event.ts)
}

#[cfg(test)]
thread_local! {
    /// How many times this thread built a [`Citing`] index, which reads every record of the tree,
    /// so a test can count what a read costs; each test runs on a thread of its own.
    pub(crate) static CITING_BUILDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Which records cite which threads, in both directions.
pub struct Citing {
    records: BTreeMap<String, BTreeSet<String>>,
    keys: BTreeMap<String, BTreeSet<String>>,
}

impl Citing {
    /// Indexes citations from every document, regardless of its type or status.
    ///
    /// # Errors
    ///
    /// Returns an error when the store cannot read a cited pointer.
    pub fn build(tree: &Tree, schemes: &Schemes, store: &Store) -> Result<Self> {
        #[cfg(test)]
        CITING_BUILDS.with(|count| count.set(count.get() + 1));
        let mut citing = Self {
            records: BTreeMap::new(),
            keys: BTreeMap::new(),
        };
        for document in &tree.docs {
            let path = document.rel.to_string_lossy().into_owned();
            for key in cited_keys(document, schemes, store)? {
                citing
                    .records
                    .entry(key.clone())
                    .or_default()
                    .insert(path.clone());
                citing.keys.entry(path.clone()).or_default().insert(key);
            }
        }
        Ok(citing)
    }

    /// The records that cite a message of the thread `key`, by path.
    pub fn records<'a>(&'a self, key: &str) -> impl Iterator<Item = &'a str> + 'a {
        self.records
            .get(key)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }

    /// The thread keys of the messages the record at `path` cites.
    pub fn keys_of<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a str> + 'a {
        self.keys
            .get(path)
            .into_iter()
            .flatten()
            .map(String::as_str)
    }
}

/// The thread keys of the messages `document` cites, as the citation index finds them.
///
/// # Errors
///
/// Returns an error when the store cannot read a cited pointer.
pub fn cited_keys(document: &Doc, schemes: &Schemes, store: &Store) -> Result<BTreeSet<String>> {
    cited_pointers(document, schemes)
        .into_iter()
        .map(|pointer| key_in_configured(store, schemes, &pointer))
        .collect()
}

/// The thread's stored messages: how many the eligibility rule keeps, how many it drops, and the
/// streams of the ones it keeps and those of them that have a title.
struct Stored {
    kept: usize,
    dropped: usize,
    streams: Vec<String>,
    titled: Vec<Titled>,
}

/// The thread `key`'s stored messages, judged by `eligibility`. Its kept messages that have a
/// title are collected only when `calendars` is given, naming the sources whose messages are
/// Calendar events; a caller that throws them away gives none.
fn stored(
    store: &Store,
    key: &str,
    eligibility: &Eligibility,
    calendars: Option<&BTreeSet<&str>>,
) -> Result<Stored> {
    let mut kept = 0;
    let mut dropped = 0;
    let mut streams = BTreeSet::new();
    let mut titled = Vec::new();
    for (source, record) in store.thread_records_sourced(key)? {
        if !eligibility.admits(&record) {
            dropped += 1;
            continue;
        }
        kept += 1;
        if let (Some(calendars), Some(title)) = (calendars, &record.title) {
            titled.push(Titled {
                pointer: record.pointer.clone(),
                ts: record.ts,
                stream: record.stream.clone(),
                title: title.clone(),
                recording_start: recording_start(&record.text)?,
                event_end: calendars
                    .contains(source.as_str())
                    .then(|| event_end(&record)),
            });
        }
        streams.insert(record.stream);
    }
    titled.sort_by(|left, right| (left.ts, &left.pointer).cmp(&(right.ts, &right.pointer)));
    Ok(Stored {
        kept,
        dropped,
        streams: streams.into_iter().collect(),
        titled,
    })
}

/// Groups exactly the messages an answer lists, each with the window it is in, preserving
/// their pointer and window order within each thread.
///
/// # Errors
///
/// Returns an error when the store cannot read a message or thread.
pub fn view<'a>(
    listed: impl IntoIterator<Item = (&'a str, &'a NewMessage)>,
    citing: &Citing,
    store: &Store,
    eligibility: &Eligibility,
) -> Result<Vec<ThreadView>> {
    let mut groups = BTreeMap::<String, (ThreadView, BTreeSet<&str>)>::new();
    for (window, message) in listed {
        let key = key_in(store, &message.pointer, message.thread.as_deref())?;
        let (thread, pointers) = match groups.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let key = entry.key();
                let Stored { kept, streams, .. } = stored(store, key, eligibility, None)?;
                let thread = ThreadView {
                    thread_key: key.clone(),
                    new_pointers: Vec::new(),
                    delivered: Vec::new(),
                    windows: Vec::new(),
                    records: citing.records(key).map(str::to_owned).collect(),
                    stored_messages: kept,
                    streams,
                };
                entry.insert((thread, BTreeSet::new()))
            }
        };
        if pointers.insert(&message.pointer) {
            thread.new_pointers.push(message.pointer.clone());
        }
        if thread.windows.last().map(String::as_str) != Some(window) {
            thread.windows.push(window.to_owned());
        }
        thread.delivered.push(Delivered {
            pointer: message.pointer.clone(),
            window: window.to_owned(),
            version: store
                .get_sourced(&message.pointer)?
                .map(|(_, record)| crate::store::version(&record))
                .transpose()?,
        });
    }
    Ok(groups.into_values().map(|(thread, _)| thread).collect())
}

/// Describes the threads named by pointers and record paths.
///
/// # Errors
///
/// Returns an error for an invalid pointer, an unknown record, or an unreadable store.
pub fn inspect(
    context: &Context,
    pointers: &[String],
    records: &[String],
) -> Result<Vec<ThreadInfo>> {
    let store = Store::load(context.data()?, context.state()?)?;
    let schemes = crate::source::configured_schemes(&context.config.sources)?;
    let citing = Citing::build(&context.tree, &schemes, &store)?;
    let eligibility = Eligibility::configured(&context.config)?;
    let calendars: BTreeSet<&str> = context
        .config
        .sources
        .iter()
        .filter(|source| source.kind == "calendar")
        .map(|source| source.id.as_str())
        .collect();
    let mut inputs = Vec::new();
    for input in pointers {
        let Some(pointer) = schemes.parse(input) else {
            bail!("invalid or unregistered pointer: {input}");
        };
        inputs.push((
            input.clone(),
            key_in_configured(&store, &schemes, &pointer.to_string())?,
        ));
    }
    for path in records {
        let document = context.tree.record(path)?;
        inputs.extend(
            citing
                .keys_of(&document.rel.to_string_lossy())
                .map(|key| (path.clone(), key.to_owned())),
        );
    }
    inputs
        .into_iter()
        .map(|(input, thread_key)| {
            let Stored {
                kept,
                dropped,
                streams,
                titled,
            } = stored(&store, &thread_key, &eligibility, Some(&calendars))?;
            Ok(ThreadInfo {
                input,
                records: citing.records(&thread_key).map(str::to_owned).collect(),
                thread_key,
                stored_messages: kept,
                dropped_messages: dropped,
                streams,
                titled,
            })
        })
        .collect()
}

/// Prints thread summaries without source control characters.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print(threads: &[ThreadInfo], out: &mut dyn Write) -> std::io::Result<()> {
    for thread in threads {
        writeln!(
            out,
            "{}: {} (stored messages: {} the eligibility rule keeps, {} it drops)",
            printable(&thread.input),
            printable(&thread.thread_key),
            thread.stored_messages,
            thread.dropped_messages
        )?;
        for path in &thread.records {
            writeln!(out, "  {}", printable(path))?;
        }
    }
    Ok(())
}

/// Prints the threads with new messages in an answer.
///
/// # Errors
///
/// Returns an error when the output cannot be written.
pub fn print_view(threads: &[ThreadView], out: &mut dyn Write) -> std::io::Result<()> {
    for thread in threads {
        writeln!(
            out,
            "{}: {} new, {} stored messages",
            printable(&thread.thread_key),
            thread.new_pointers.len(),
            thread.stored_messages
        )?;
        for path in &thread.records {
            writeln!(out, "  {}", printable(path))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::key;

    #[test]
    fn a_slack_parent_and_its_reply_share_the_parents_pointer() {
        let parent = "slack:C0EXAMPLE01/1700000000.000100";
        assert_eq!(key(parent, None), parent);
        assert_eq!(
            key("slack:C0EXAMPLE01/1700000000.000200", Some(parent)),
            parent
        );
    }

    #[test]
    fn a_lone_slack_message_is_its_own_thread() {
        assert_eq!(
            key("slack:C0EXAMPLE01/1700000000.000300", None),
            "slack:C0EXAMPLE01/1700000000.000300"
        );
    }

    #[test]
    fn a_slack_reply_under_a_renamed_scheme_keys_by_its_parent() {
        assert_eq!(
            key("work:C0EXAMPLE01/2.000", Some("work:C0EXAMPLE01/1.000")),
            "work:C0EXAMPLE01/1.000"
        );
    }

    #[test]
    fn a_gmail_message_keys_by_its_thread() {
        assert_eq!(
            key(
                "gmail:18c0ffee00000001",
                Some("gmail:thread/18c0ffee00000000")
            ),
            "gmail:thread/18c0ffee00000000"
        );
    }

    #[test]
    fn every_github_form_keys_by_its_item() {
        for suffix in [
            "",
            "/comment/11",
            "/review/12",
            "/review-comment/13",
            "/review-request/14",
            "/assigned/15",
        ] {
            assert_eq!(
                key(&format!("github:example-org/widgets#42{suffix}"), None),
                "github:example-org/widgets#42"
            );
        }
        assert_eq!(
            key("github:example-org/widgets@0123abcd", None),
            "github:example-org/widgets@0123abcd"
        );
        assert_eq!(
            key("github:example-org/widgets.js#7/comment/1", None),
            "github:example-org/widgets.js#7"
        );
        assert_eq!(
            key("github:example-org/widgets#x/comment/1", None),
            "github:example-org/widgets#x/comment/1"
        );
        assert_eq!(
            key(
                "github:example-org/widgets#42/comment/1",
                Some("custom:root")
            ),
            "custom:root"
        );
    }

    #[test]
    fn a_drive_file_and_a_calendar_event_are_their_own_threads() {
        assert_eq!(key("drive:1AbCdEf", None), "drive:1AbCdEf");
        assert_eq!(
            key("gcal:team@example.org/E1", None),
            "gcal:team@example.org/E1"
        );
    }

    #[test]
    fn a_matrix_reply_keys_by_its_root() {
        assert_eq!(
            key("matrix:!r:example.org/$b", Some("matrix:!r:example.org/$a")),
            "matrix:!r:example.org/$a"
        );
    }
}
