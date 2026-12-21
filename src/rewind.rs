//! Streams a fetch reads again from an earlier time, once: `[[ingest.rewind]]` in `ctx.toml`.
//!
//! A stream reads on from its cursor, so a gap it stepped over — a first fetch whose 24-hour
//! backfill started after the material it should hold, say — is never read. A rewind names one
//! stream of one source, the time to read it from (`from`), and the time it takes effect (`at`).
//! The first fetch whose window ends at or after `at` hands the source a cursor that reads the
//! stream from `from` in place of its stored one ([`crate::source::rewind_cursor`]): the bare
//! time, or a cursor that keeps what the stored one names that a listing by time cannot stand
//! in for — the token of a Drive, Gmail or Calendar stream, the head of a GitHub stream — so what
//! changed since the last fetch that no listing by time names is still read. A Slack channel and
//! the Drive Meet folder have a time for a cursor and are handed the bare time. A Matrix source
//! is never rewound: a room's timeline order and its message dates disagree when a bridge
//! delivers late, so a rewind could not promise to lose nothing. Loading the tree refuses such
//! an entry, and a fetch would leave one alone.
//!
//! A fetch leaves an entry alone, saying why, when applying it would lose messages: its window
//! is older than the one that set the stream's cursor (the cursor move would be refused, and the
//! rest of the gap never read), `from` is later than where the stream stands (it would step over
//! what lies between: where its cursor stands, or, with no cursor, where its backfill starts),
//! the source's configuration no longer reads the stream, or the source is a Matrix source.
//!
//! `rewinds.json` in the data directory records each rewind a fetch applied, by its source,
//! stream, `from` and `at`, and the window that applied it. Under the fetch lease, once the
//! window is published, the fetch writes that record, moves the cursors, and drops from the record
//! each rewind whose stream did not move its cursor. A rewind counts as applied only while its
//! record names a window no later than the one that set the stream's stored cursor, so a fetch
//! that stops between the record and the cursor move leaves the rewind to apply again in the next
//! fetch. A rewind is never applied twice: once its window moved the cursor, every later window
//! that moves it is later still. A record that is lost, or that this build cannot read, applies
//! each configured rewind once more, and an entry of it whose window is no window id is dropped:
//! that fetch reads the stream again from `from`, and the store keeps no message twice
//! ([`crate::fetch_index`]). The record keeps only the rewinds `ctx.toml` still names, so an entry
//! changed, or taken out and put back, applies again.
//!
//! A stream that had no cursor is given one. If its read then fails, `backfill.json` forgets the
//! source's unstored backfill start ([`crate::backfill`]), which matters only when the entry is
//! taken out before the stream stores a read.
//!
//! A rewind changes only what the fetch hands its sources; the cursor file changes as it always
//! does.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::atomic::write_private;
use crate::config::SourceConfig;
use crate::cursor::{AdvanceOutcome, Cursor, Cursors};
use crate::output::printable;
use crate::redact::one_line;
use crate::windows::WindowId;

/// One `[[ingest.rewind]]` entry. Each time is a string or a TOML date and time, read as an
/// RFC 3339 time once the tree loads ([`validate`]).
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rewind {
    /// The id of the configured source.
    pub source: String,
    /// The stream of that source, as its cursor is stored (`ctx cursor show`).
    pub stream: String,
    /// The time the stream reads from.
    pub from: toml::Value,
    /// The first fetch whose window ends at or after this time rewinds the stream.
    pub at: toml::Value,
}

impl Rewind {
    /// The time the stream reads from.
    ///
    /// # Errors
    ///
    /// Returns an error when `from` is not an RFC 3339 time.
    pub fn from_time(&self) -> Result<DateTime<Utc>> {
        instant("from", &self.from)
    }

    /// The time from which a fetch may apply the entry.
    ///
    /// # Errors
    ///
    /// Returns an error when `at` is not an RFC 3339 time.
    pub fn at_time(&self) -> Result<DateTime<Utc>> {
        instant("at", &self.at)
    }
}

/// Reads `value`, the entry's `field`, as an RFC 3339 time: a string, or a TOML date and time
/// with an offset.
fn instant(field: &str, value: &toml::Value) -> Result<DateTime<Utc>> {
    let (text, shown) = match value {
        toml::Value::String(text) => (text.clone(), format!("{text:?}")),
        toml::Value::Datetime(time) => (time.to_string(), time.to_string()),
        other => (String::new(), other.to_string()),
    };
    DateTime::parse_from_rfc3339(&text)
        .map(|time| time.with_timezone(&Utc))
        .map_err(|_| {
            anyhow!("{field} {shown} is not an RFC 3339 time, such as 2026-11-01T00:00:00Z")
        })
}

/// Checks each entry: it names a configured source, a stream a source of that kind can have
/// whose cursor takes a time ([`crate::source::check_rewind_stream`]), two RFC 3339 times with
/// `from` before `at`, and a stream no earlier entry names.
///
/// # Errors
///
/// Returns an error naming the first entry that fails, by its place in the list, its source and
/// its stream.
pub fn validate(rewinds: &[Rewind], sources: &[SourceConfig]) -> Result<()> {
    let mut seen = BTreeMap::new();
    for (index, rewind) in rewinds.iter().enumerate() {
        let place = index + 1;
        check(rewind, sources)
            .and_then(
                |()| match seen.insert((&rewind.source, &rewind.stream), place) {
                    Some(earlier) => Err(anyhow!("entry {earlier} rewinds the same stream")),
                    None => Ok(()),
                },
            )
            .with_context(|| {
                format!(
                    "ingest.rewind entry {place} (source {}, stream {})",
                    rewind.source, rewind.stream
                )
            })?;
    }
    Ok(())
}

/// Checks one entry on its own: its source, its stream and its two times.
fn check(rewind: &Rewind, sources: &[SourceConfig]) -> Result<()> {
    let spec = sources
        .iter()
        .find(|spec| spec.id == rewind.source)
        .ok_or_else(|| anyhow!("no source has id {}", rewind.source))?;
    crate::source::check_rewind_stream(spec, &rewind.stream)?;
    let (from, at) = (rewind.from_time()?, rewind.at_time()?);
    if from >= at {
        bail!("from {} is not before at {}", rfc3339(from), rfc3339(at));
    }
    Ok(())
}

/// The rewinds fetches applied: `rewinds.json` in the data directory.
///
/// A field this build does not know is ignored rather than refused: machines on different
/// builds share the data directory, and losing a later build's field costs at most a rewind
/// applied once more.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Record {
    pub version: u32,
    pub applied: Vec<Spent>,
}

impl Default for Record {
    fn default() -> Self {
        Self {
            version: 1,
            applied: Vec::new(),
        }
    }
}

/// One applied rewind, and the window whose fetch applied it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Spent {
    pub source: String,
    pub stream: String,
    pub from: DateTime<Utc>,
    pub at: DateTime<Utc>,
    pub window: String,
}

impl Spent {
    fn is(&self, key: &Key<'_>) -> bool {
        self.source == key.source
            && self.stream == key.stream
            && self.from == key.from
            && self.at == key.at
    }
}

/// What names one rewind in the record: its source, stream, `from` and `at`.
#[derive(Clone, Copy, Debug)]
struct Key<'r> {
    source: &'r str,
    stream: &'r str,
    from: DateTime<Utc>,
    at: DateTime<Utc>,
}

impl<'r> Key<'r> {
    fn of(rewind: &'r Rewind) -> Result<Self> {
        Ok(Self {
            source: &rewind.source,
            stream: &rewind.stream,
            from: rewind.from_time()?,
            at: rewind.at_time()?,
        })
    }
}

/// Reads the record at `path`. A missing record is empty. One this build cannot read is said on
/// standard error and read as empty, and so is each entry whose window is no window id, so each
/// such rewind applies once more and this fetch's record replaces it.
#[must_use]
pub fn load(path: &Path) -> Record {
    let unread = |why: String| {
        eprintln!(
            "ctx fetch: rewind: {} cannot be read ({why}); each configured rewind applies again",
            path.display()
        );
        Record::default()
    };
    let mut record = match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) if record.version == 1 => record,
            Ok(record) => return unread(format!("version {}", record.version)),
            Err(error) => return unread(one_line(&error.to_string())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Record::default(),
        Err(error) => return unread(one_line(&error.to_string())),
    };
    record.applied.retain(|spent| {
        let readable = WindowId::parse(&spent.window).is_ok();
        if !readable {
            eprintln!(
                "ctx fetch: rewind: {} names window {:?} for source {} stream {}, which is no window id; that rewind applies again",
                path.display(),
                printable(&spent.window),
                printable(&spent.source),
                printable(&spent.stream)
            );
        }
        readable
    });
    record
}

/// A stream one fetch reads from its rewind's `from`.
#[derive(Debug)]
pub struct Applied<'r> {
    pub rewind: &'r Rewind,
    pub from: DateTime<Utc>,
    pub at: DateTime<Utc>,
    /// The window that set the cursor the rewind replaced, or `None` when the stream had none.
    pub replaced: Option<String>,
}

impl Applied<'_> {
    fn key(&self) -> Key<'_> {
        Key {
            source: &self.rewind.source,
            stream: &self.rewind.stream,
            from: self.from,
            at: self.at,
        }
    }
}

impl fmt::Display for Applied<'_> {
    /// One line: the stream, the time it reads from, and the window that set the cursor it
    /// replaces, whose manifest holds that cursor as its `cursor_next`. The cursor itself is
    /// left out, as the fetch's other lines leave cursors out.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "source {} stream {} reads from {}",
            printable(&self.rewind.source),
            printable(&self.rewind.stream),
            rfc3339(self.from)
        )?;
        match &self.replaced {
            Some(window) => write!(
                formatter,
                " in place of the cursor window {} set",
                printable(window)
            )?,
            None => write!(formatter, "; it had no cursor")?,
        }
        write!(formatter, " (ingest.rewind, at {})", rfc3339(self.at))
    }
}

/// What one fetch did with the tree's rewinds: the streams it rewound, and one line for each
/// entry it left alone because applying it would lose messages.
#[derive(Debug, Default)]
pub struct Rewound<'r> {
    pub applied: Vec<Applied<'r>>,
    pub skipped: Vec<String>,
}

/// Hands each stream a rewind names a cursor that reads it from `from`
/// ([`crate::source::rewind_cursor`]), in `cursors`, the cursors the fetch gives its sources,
/// when the source runs in this fetch, the fetch's `window` ends at or after the rewind's `at`,
/// and the rewind is not applied by `record`'s reading. `reach` says whether a source runs: the
/// start of its backfill when it does, `None` when it does not. A stream with no cursor is given
/// one, set by `window`.
///
/// It leaves a rewind alone, with a line in [`Rewound::skipped`], when the source's
/// configuration does not read the stream, when the window that set the stream's cursor is later
/// than `window` (the cursor move would be refused), or when `from` is later than where the
/// stream stands: the end of that window, or the time the cursor names when that is earlier, or,
/// for a stream with no cursor, the start of the backfill it would read.
///
/// # Errors
///
/// Returns an error when the fetch's window id or a stored cursor's window id names no time, or
/// an entry's time does not parse, which loading the tree refuses.
pub fn apply<'r>(
    rewinds: &'r [Rewind],
    sources: &[SourceConfig],
    record: &Record,
    cursors: &mut Cursors,
    window: &WindowId,
    reach: impl Fn(&str) -> Option<DateTime<Utc>>,
) -> Result<Rewound<'r>> {
    let window_end = window.time()?;
    let mut rewound = Rewound::default();
    for rewind in rewinds {
        let key = Key::of(rewind)?;
        if key.at > window_end {
            continue;
        }
        let Some(backfill_start) = reach(&rewind.source) else {
            continue;
        };
        let Some(spec) = sources.iter().find(|spec| spec.id == rewind.source) else {
            continue;
        };
        let stored = cursors
            .sources
            .get(&rewind.source)
            .and_then(|streams| streams.get(&rewind.stream));
        if is_applied(&key, record, stored)? {
            continue;
        }
        let name = || {
            format!(
                "source {} stream {}",
                printable(&rewind.source),
                printable(&rewind.stream)
            )
        };
        if let Err(why) = crate::source::check_rewind_stream_read(spec, &rewind.stream) {
            rewound.skipped.push(format!(
                "{} is not rewound: {}",
                name(),
                one_line(&format!("{why:#}"))
            ));
            continue;
        }
        let (position, whence) = match stored {
            Some(stored) => {
                let set_by = cursor_window(rewind, stored)?;
                if set_by > *window {
                    rewound.skipped.push(format!(
                        "{} waits: the window that set its cursor, {set_by}, is later than this fetch's window, {window}; a later fetch applies it",
                        name()
                    ));
                    continue;
                }
                let set_at = set_by.time()?;
                let position = crate::source::cursor_time(&stored.cursor)
                    .map_or(set_at, |time| time.min(set_at));
                (position, format!("its cursor, set by window {set_by}"))
            }
            None => (
                backfill_start,
                "the start of its backfill, as it has no cursor".to_owned(),
            ),
        };
        if key.from > position {
            rewound.skipped.push(format!(
                "{} is not rewound: from {} is later than where it stands, {} ({whence}); reading from it would step over what lies between, so give a time no later than that",
                name(),
                rfc3339(key.from),
                rfc3339(position)
            ));
            continue;
        }
        let handed = crate::source::rewind_cursor(
            &spec.kind,
            stored.map(|stored| stored.cursor.as_str()),
            key.from,
        );
        let replaced = stored.map(|stored| stored.window.clone());
        cursors
            .sources
            .entry(rewind.source.clone())
            .or_default()
            .insert(
                rewind.stream.clone(),
                Cursor {
                    cursor: handed,
                    window: window.to_string(),
                },
            );
        rewound.applied.push(Applied {
            rewind,
            from: key.from,
            at: key.at,
            replaced,
        });
    }
    Ok(rewound)
}

/// The window that set `stored`, a cursor of `rewind`'s stream.
fn cursor_window(rewind: &Rewind, stored: &Cursor) -> Result<WindowId> {
    WindowId::parse(&stored.window).with_context(|| {
        format!(
            "reading the window that set the cursor of source {} stream {}",
            rewind.source, rewind.stream
        )
    })
}

/// Whether `record` names the rewind with a window no later than the one that set the stream's
/// stored cursor: then that window's cursor move, or a later one, is stored.
fn is_applied(key: &Key<'_>, record: &Record, stored: Option<&Cursor>) -> Result<bool> {
    let (Some(spent), Some(stored)) = (record.applied.iter().find(|spent| spent.is(key)), stored)
    else {
        return Ok(false);
    };
    let window = |id: &str| {
        WindowId::parse(id).with_context(|| {
            format!(
                "reading a window of source {} stream {}",
                key.source, key.stream
            )
        })
    };
    Ok(window(&spent.window)? <= window(&stored.window)?)
}

/// The record a fetch whose window is `window` writes before it moves the cursors: the rewinds
/// it applied, each with `window`, and every earlier entry of a rewind `rewinds` still names.
/// `None` when that is the record as it was.
///
/// # Errors
///
/// Returns an error when an entry's time does not parse, which loading the tree refuses.
pub fn spend(
    rewinds: &[Rewind],
    record: &Record,
    applied: &[Applied<'_>],
    window: &WindowId,
) -> Result<Option<Record>> {
    let keys = rewinds.iter().map(Key::of).collect::<Result<Vec<_>>>()?;
    let mut next = Record {
        version: 1,
        applied: record
            .applied
            .iter()
            .filter(|spent| keys.iter().any(|key| spent.is(key)))
            .filter(|spent| !applied.iter().any(|now| spent.is(&now.key())))
            .cloned()
            .collect(),
    };
    next.applied.extend(applied.iter().map(|now| Spent {
        source: now.rewind.source.clone(),
        stream: now.rewind.stream.clone(),
        from: now.from,
        at: now.at,
        window: window.to_string(),
    }));
    Ok((next != *record).then_some(next))
}

/// The record once the cursors moved (`moved`): `record` without each rewind of `applied` whose
/// stream did not move its cursor. `None` when every one moved.
#[must_use]
pub fn keep_moved(
    record: &Record,
    applied: &[Applied<'_>],
    moved: &AdvanceOutcome,
) -> Option<Record> {
    let advanced = moved
        .advanced
        .iter()
        .map(|advanced| (advanced.source.as_str(), advanced.stream.as_str()))
        .collect::<BTreeSet<_>>();
    let unmoved = applied
        .iter()
        .filter(|now| !advanced.contains(&(now.rewind.source.as_str(), now.rewind.stream.as_str())))
        .collect::<Vec<_>>();
    if unmoved.is_empty() {
        return None;
    }
    let mut next = record.clone();
    next.applied
        .retain(|spent| !unmoved.iter().any(|now| spent.is(&now.key())));
    Some(next)
}

/// Writes the record, replaced whole, readable by this user alone, as the cursors are.
///
/// # Errors
///
/// Returns an error when the record cannot be written.
pub fn write(path: &Path, record: &Record) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(record).context("serializing the rewind record")?;
    write_private(path, &bytes)
}

/// Says each stream this fetch rewound whose cursor it did not move (`moved`): the stream
/// failed, or its source did not read it. Its record was dropped, so the next fetch rewinds it
/// again.
pub fn report_unmoved(applied: &[Applied<'_>], moved: &AdvanceOutcome) {
    for now in applied {
        let (source, stream) = (&now.rewind.source, &now.rewind.stream);
        let advanced = moved
            .advanced
            .iter()
            .any(|advanced| advanced.source == *source && advanced.stream == *stream);
        if !advanced {
            eprintln!(
                "ctx fetch: rewind: source {} stream {} did not move its cursor, so the next fetch rewinds it again",
                printable(source),
                printable(stream)
            );
        }
    }
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::AutoSi, true)
}

#[cfg(test)]
mod tests;
