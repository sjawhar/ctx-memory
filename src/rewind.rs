//! Streams a fetch reads again from an earlier time, once: `[[ingest.rewind]]` in `ctx.toml`.
//!
//! A stream reads on from its cursor, so a gap it stepped over — a first fetch whose 24-hour
//! backfill started after the material it should hold, say — is never read. A rewind names one
//! stream of one source, the time to read it from (`from`), and the time it takes effect (`at`).
//! The first fetch whose window ends at or after `at` hands the source `from`, a bare RFC 3339
//! time, in place of the stream's stored cursor, and every built-in stream reads such a cursor as
//! the time to read from.
//!
//! `rewinds.json` in the data directory records each rewind a fetch applied, by its source,
//! stream, `from` and `at`, and the window that applied it. The fetch writes that record under
//! the fetch lease once the window is published, and then moves the cursors. A rewind counts as
//! applied only while its record names a window no later than the one that set the stream's
//! stored cursor: so a fetch that stops between the two writes, or whose stream did not move its
//! cursor, leaves the rewind to apply again in the next fetch, and a record never stands for a
//! cursor move that did not happen. A rewind is never applied twice: once its window moved the
//! cursor, every later window that moves it is later still. A record that is lost, or that this
//! build cannot read, applies each configured rewind once more: that fetch reads the stream again
//! from `from`, and the store keeps no message twice ([`crate::fetch_index`]). The record keeps
//! only the rewinds `ctx.toml` still names, so an entry taken out and put back applies again.
//!
//! A rewind changes only what the fetch hands its sources; the cursor file changes as it always
//! does.

use std::collections::BTreeMap;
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

/// One `[[ingest.rewind]]` entry.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rewind {
    /// The id of the configured source.
    pub source: String,
    /// The stream of that source, as its cursor is stored (`ctx cursor show`).
    pub stream: String,
    /// The time the stream reads from.
    pub from: DateTime<Utc>,
    /// The first fetch whose window ends at or after this time rewinds the stream.
    pub at: DateTime<Utc>,
}

/// Checks each entry: it names a configured source, a stream of that source whose cursor takes
/// a time ([`crate::source::check_rewind_stream`]), a `from` before its `at`, and a stream no
/// earlier entry names.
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
    if rewind.from >= rewind.at {
        bail!(
            "from {} is not before at {}",
            rfc3339(rewind.from),
            rfc3339(rewind.at)
        );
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
    fn is(&self, rewind: &Rewind) -> bool {
        self.source == rewind.source
            && self.stream == rewind.stream
            && self.from == rewind.from
            && self.at == rewind.at
    }
}

/// Reads the record at `path`. A missing record is empty. One this build cannot read is said on
/// standard error and read as empty, so each configured rewind applies once more, and this
/// fetch's record replaces it.
#[must_use]
pub fn load(path: &Path) -> Record {
    let unread = |why: String| {
        eprintln!(
            "ctx fetch: rewind: {} cannot be read ({why}); each configured rewind applies again",
            path.display()
        );
        Record::default()
    };
    match std::fs::read(path) {
        Ok(bytes) => match serde_json::from_slice::<Record>(&bytes) {
            Ok(record) if record.version == 1 => record,
            Ok(record) => unread(format!("version {}", record.version)),
            Err(error) => unread(one_line(&error.to_string())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Record::default(),
        Err(error) => unread(one_line(&error.to_string())),
    }
}

/// A stream one fetch reads from its rewind's `from`.
#[derive(Debug)]
pub struct Applied<'r> {
    pub rewind: &'r Rewind,
    /// The window that set the cursor the rewind replaced, or `None` when the stream had none.
    pub replaced: Option<String>,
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
            rfc3339(self.rewind.from)
        )?;
        match &self.replaced {
            Some(window) => write!(
                formatter,
                " in place of the cursor window {} set",
                printable(window)
            )?,
            None => write!(formatter, "; it had no cursor")?,
        }
        write!(
            formatter,
            " (ingest.rewind, at {})",
            rfc3339(self.rewind.at)
        )
    }
}

/// Hands each stream a rewind names `from` as its cursor, in `cursors`, the cursors the fetch
/// gives its sources, when the source runs in this fetch (`runs`), the fetch's `window` ends at
/// or after the rewind's `at`, and the rewind is not applied by `record`'s reading. A stream with
/// no cursor is given one, set by `window`.
///
/// # Errors
///
/// Returns an error when the fetch's window id, a stored cursor's window id or a recorded
/// window id names no time.
pub fn apply<'r>(
    rewinds: &'r [Rewind],
    record: &Record,
    cursors: &mut Cursors,
    window: &WindowId,
    runs: impl Fn(&str) -> bool,
) -> Result<Vec<Applied<'r>>> {
    let window_end = window.time()?;
    let mut applied = Vec::new();
    for rewind in rewinds {
        if rewind.at > window_end || !runs(&rewind.source) {
            continue;
        }
        let stored = cursors
            .sources
            .get(&rewind.source)
            .and_then(|streams| streams.get(&rewind.stream));
        if is_applied(rewind, record, stored)? {
            continue;
        }
        let replaced = stored.map(|stored| stored.window.clone());
        cursors
            .sources
            .entry(rewind.source.clone())
            .or_default()
            .insert(
                rewind.stream.clone(),
                Cursor {
                    cursor: rfc3339(rewind.from),
                    window: window.to_string(),
                },
            );
        applied.push(Applied { rewind, replaced });
    }
    Ok(applied)
}

/// Whether `record` names `rewind` with a window no later than the one that set the stream's
/// stored cursor: then that window's cursor move, or a later one, is stored.
fn is_applied(rewind: &Rewind, record: &Record, stored: Option<&Cursor>) -> Result<bool> {
    let (Some(spent), Some(stored)) =
        (record.applied.iter().find(|spent| spent.is(rewind)), stored)
    else {
        return Ok(false);
    };
    let window = |id: &str| {
        WindowId::parse(id).with_context(|| {
            format!(
                "reading a window of source {} stream {}",
                rewind.source, rewind.stream
            )
        })
    };
    Ok(window(&spent.window)? <= window(&stored.window)?)
}

/// The record a fetch whose window is `window` writes before it moves the cursors: the rewinds
/// it applied, each with `window`, and every earlier entry of a rewind `rewinds` still names.
/// `None` when that is the record as it was.
#[must_use]
pub fn spend(
    rewinds: &[Rewind],
    record: &Record,
    applied: &[Applied<'_>],
    window: &WindowId,
) -> Option<Record> {
    let mut next = Record {
        version: 1,
        applied: record
            .applied
            .iter()
            .filter(|spent| rewinds.iter().any(|rewind| spent.is(rewind)))
            .filter(|spent| !applied.iter().any(|now| spent.is(now.rewind)))
            .cloned()
            .collect(),
    };
    next.applied.extend(applied.iter().map(|now| Spent {
        source: now.rewind.source.clone(),
        stream: now.rewind.stream.clone(),
        from: now.rewind.from,
        at: now.rewind.at,
        window: window.to_string(),
    }));
    (next != *record).then_some(next)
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
/// failed, its source did not read it, or a later window had moved it. Its record names a
/// window later than the one that set its cursor, so the next fetch rewinds it again.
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
mod tests {
    use std::collections::BTreeMap;

    use anyhow::Result;
    use chrono::{DateTime, Utc};

    use super::{apply, spend, Record, Rewind, Spent};
    use crate::cursor::{Cursor, Cursors};
    use crate::windows::WindowId;

    fn at(value: &str) -> Result<DateTime<Utc>> {
        Ok(DateTime::parse_from_rfc3339(value)?.with_timezone(&Utc))
    }

    /// A rewind of the example drive's stream from 2026-11-01, at 2026-12-01T00:00:00Z.
    fn rewind() -> Result<Rewind> {
        Ok(Rewind {
            source: "drive".to_owned(),
            stream: "shared-drive:0AEXAMPLEDRIVE01".to_owned(),
            from: at("2026-11-01T00:00:00Z")?,
            at: at("2026-12-01T00:00:00Z")?,
        })
    }

    /// The record of [`rewind`] applied by `window`.
    fn spent(window: &str) -> Result<Record> {
        let rewind = rewind()?;
        Ok(Record {
            version: 1,
            applied: vec![Spent {
                source: rewind.source,
                stream: rewind.stream,
                from: rewind.from,
                at: rewind.at,
                window: window.to_owned(),
            }],
        })
    }

    /// The example drive's stream, at `cursor`, set by `window`.
    fn stored(cursor: &str, window: &str) -> Cursors {
        Cursors {
            version: 1,
            sources: BTreeMap::from([(
                "drive".to_owned(),
                BTreeMap::from([(
                    "shared-drive:0AEXAMPLEDRIVE01".to_owned(),
                    Cursor {
                        cursor: cursor.to_owned(),
                        window: window.to_owned(),
                    },
                )]),
            )]),
        }
    }

    fn cursor_of(cursors: &Cursors) -> Option<(&str, &str)> {
        cursors
            .sources
            .get("drive")
            .and_then(|streams| streams.get("shared-drive:0AEXAMPLEDRIVE01"))
            .map(|cursor| (cursor.cursor.as_str(), cursor.window.as_str()))
    }

    const TOKEN: &str = "4021@2026-11-30T23:45:00Z";
    const BEFORE: &str = "20261130T234500Z-0000";
    const AT: &str = "20261201T000000Z-0001";
    const AFTER: &str = "20261201T001500Z-0000";

    /// The fetch whose window ends at `at` hands the stream `from`, and says which window set
    /// the cursor it replaces. Control: a stream no rewind names keeps its cursor.
    #[test]
    fn the_first_window_at_or_after_at_reads_the_stream_from_its_time() -> Result<()> {
        let rewinds = [rewind()?];
        let mut cursors = stored(TOKEN, BEFORE);
        cursors
            .sources
            .entry("drive".to_owned())
            .or_default()
            .insert(
                "drive".to_owned(),
                Cursor {
                    cursor: TOKEN.to_owned(),
                    window: BEFORE.to_owned(),
                },
            );
        let window = WindowId::parse(AT)?;
        let applied = apply(&rewinds, &Record::default(), &mut cursors, &window, |_| {
            true
        })?;
        assert_eq!(cursor_of(&cursors), Some(("2026-11-01T00:00:00Z", AT)));
        assert_eq!(
            cursors
                .sources
                .get("drive")
                .and_then(|streams| streams.get("drive"))
                .map(|cursor| cursor.cursor.as_str()),
            Some(TOKEN)
        );
        let lines = applied.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(
            lines,
            [format!(
                "source drive stream shared-drive:0AEXAMPLEDRIVE01 reads from 2026-11-01T00:00:00Z in place of the cursor window {BEFORE} set (ingest.rewind, at 2026-12-01T00:00:00Z)"
            )]
        );
        Ok(())
    }

    /// A fetch whose window ends before `at` leaves the stream's cursor as it is.
    #[test]
    fn a_window_before_at_leaves_the_cursor() -> Result<()> {
        let rewinds = [rewind()?];
        let mut cursors = stored(TOKEN, BEFORE);
        let window = WindowId::parse("20261130T235959Z-0000")?;
        let applied = apply(&rewinds, &Record::default(), &mut cursors, &window, |_| {
            true
        })?;
        assert!(applied.is_empty(), "{applied:?}");
        assert_eq!(cursor_of(&cursors), Some((TOKEN, BEFORE)));
        Ok(())
    }

    /// Once the window the record names, or a later one, set the stream's cursor, no later fetch
    /// rewinds it again: it reads on from that cursor.
    #[test]
    fn a_rewind_already_applied_does_nothing_on_later_runs() -> Result<()> {
        let rewinds = [rewind()?];
        let next = "4100@2026-11-08T00:00:00Z";
        for set_by in [AT, AFTER] {
            let mut cursors = stored(next, set_by);
            let window = WindowId::parse("20261201T003000Z-0000")?;
            let applied = apply(&rewinds, &spent(AT)?, &mut cursors, &window, |_| true)?;
            assert!(applied.is_empty(), "{set_by}: {applied:?}");
            assert_eq!(cursor_of(&cursors), Some((next, set_by)));
        }
        Ok(())
    }

    /// A fetch that stopped after it wrote the record and before it moved the cursor leaves a
    /// record whose window is later than the one that set the cursor: the rewind did not take,
    /// so the next fetch applies it again. Control: with the cursor move stored, it does not.
    #[test]
    fn a_record_whose_cursor_move_was_not_stored_applies_again() -> Result<()> {
        let rewinds = [rewind()?];
        let window = WindowId::parse("20261201T003000Z-0000")?;
        let mut lost = stored(TOKEN, BEFORE);
        let again = apply(&rewinds, &spent(AT)?, &mut lost, &window, |_| true)?;
        assert_eq!(again.len(), 1, "{again:?}");
        assert_eq!(
            cursor_of(&lost),
            Some(("2026-11-01T00:00:00Z", "20261201T003000Z-0000"))
        );
        let mut kept = stored("4100@2026-11-08T00:00:00Z", AT);
        let none = apply(&rewinds, &spent(AT)?, &mut kept, &window, |_| true)?;
        assert!(none.is_empty(), "{none:?}");
        Ok(())
    }

    /// An entry that reaches the fetch after its `at`, by which time later windows moved the
    /// stream's cursor, still applies once: only the record says a rewind was applied.
    #[test]
    fn a_rewind_first_seen_after_its_at_applies() -> Result<()> {
        let rewinds = [rewind()?];
        let mut cursors = stored(TOKEN, "20261205T000000Z-0000");
        let window = WindowId::parse("20261205T001500Z-0000")?;
        let applied = apply(&rewinds, &Record::default(), &mut cursors, &window, |_| {
            true
        })?;
        assert_eq!(applied.len(), 1, "{applied:?}");
        Ok(())
    }

    /// A stream with no cursor reads from the rewind's time rather than the backfill.
    #[test]
    fn a_stream_with_no_cursor_reads_from_the_rewinds_time() -> Result<()> {
        let rewinds = [rewind()?];
        let mut cursors = Cursors::default();
        let window = WindowId::parse(AT)?;
        let applied = apply(&rewinds, &Record::default(), &mut cursors, &window, |_| {
            true
        })?;
        assert_eq!(cursor_of(&cursors), Some(("2026-11-01T00:00:00Z", AT)));
        assert_eq!(
            applied.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["source drive stream shared-drive:0AEXAMPLEDRIVE01 reads from 2026-11-01T00:00:00Z; it had no cursor (ingest.rewind, at 2026-12-01T00:00:00Z)"]
        );
        Ok(())
    }

    /// A fetch that does not run the source (`ctx fetch --only` another) leaves its stream for
    /// a fetch that does.
    #[test]
    fn a_fetch_that_does_not_run_the_source_leaves_its_cursor() -> Result<()> {
        let rewinds = [rewind()?];
        let mut cursors = stored(TOKEN, BEFORE);
        let window = WindowId::parse(AT)?;
        let applied = apply(
            &rewinds,
            &Record::default(),
            &mut cursors,
            &window,
            |source| source == "gmail",
        )?;
        assert!(applied.is_empty(), "{applied:?}");
        assert_eq!(cursor_of(&cursors), Some((TOKEN, BEFORE)));
        Ok(())
    }

    /// The record a fetch writes names each rewind it applied with its window, keeps the earlier
    /// entries of rewinds `ctx.toml` still names, and drops the rest; a fetch that applied
    /// nothing and drops nothing writes none.
    #[test]
    fn the_record_keeps_the_applied_rewinds_ctx_toml_still_names() -> Result<()> {
        let rewinds = [rewind()?];
        let window = WindowId::parse(AT)?;
        let mut cursors = stored(TOKEN, BEFORE);
        let applied = apply(&rewinds, &Record::default(), &mut cursors, &window, |_| {
            true
        })?;
        assert_eq!(
            spend(&rewinds, &Record::default(), &applied, &window),
            Some(spent(AT)?)
        );
        assert_eq!(spend(&rewinds, &spent(AT)?, &[], &window), None);
        assert_eq!(
            spend(&[], &spent(AT)?, &[], &window),
            Some(Record::default())
        );
        Ok(())
    }
}
