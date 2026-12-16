//! How far behind each source's streams are.
//!
//! The lag of a stream is the time since the end of the last window in which it read to its
//! end: its `stream_end` was `ok` and did not say it `stopped` ([`crate::source::Message`]),
//! as a stream whose run's bound stopped it short of the window end does — a GitHub
//! repository whose request budget ran out, a Gmail history walk at its message cap, a
//! seven-day slice of a long gap. A stream that keeps stopping, or keeps failing, is behind by
//! more with every fetch.
//!
//! `lag.json` in the data directory keeps, for each source and stream, the end of the newest
//! window in which that stream read to its end. It is a file of its own, not part of
//! `cursors.json` or a window's manifest, whose readers refuse fields they do not know: a ctx
//! older than this file keeps reading those after a rollback. A fetch reads it before the
//! sources run, and writes it, replaced whole, once the cursors moved, so it moves only with a
//! published window. Its rules:
//!
//! - A stream with no entry starts its clock at the first window this file sees it read in,
//!   whether or not it read to its end there.
//! - A source keeps the entries of only the streams it reported in its latest run. A source
//!   that failed before it named its streams keeps its entries, and its lag is read from them;
//!   one that ran without error and named no stream has none, and its entries are forgotten. A
//!   source the fetch did not run keeps its entries.
//! - A stream's lag is whole seconds, from its entry to the window end, and never below 0.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::atomic::write_replace;
use crate::source::{SourceOutcome, StreamResult, StreamStatus};

/// The end of the newest window in which each stream of each source read to its end.
///
/// A field this build does not know is ignored rather than refused: machines on different builds
/// share the data directory, and this file only says how far behind a stream is.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Lags {
    pub version: u32,
    pub sources: BTreeMap<String, BTreeMap<String, DateTime<Utc>>>,
}

impl Default for Lags {
    fn default() -> Self {
        Self {
            version: 1,
            sources: BTreeMap::new(),
        }
    }
}

/// A source's stream with the largest lag, and that lag in whole seconds.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lag {
    pub stream: String,
    pub seconds: i64,
}

impl Lags {
    /// Notes a source's run as [`Lags::note`] does, after forgetting the source's entries when
    /// the run ended without error and named no stream: the source has no stream now, as when
    /// the deployment excludes its every repository, so none of its old streams is behind.
    pub fn note_run(
        &mut self,
        source: &str,
        outcome: &SourceOutcome,
        window_end: DateTime<Utc>,
    ) -> Option<Lag> {
        if outcome.streams.is_empty() && outcome.error.is_none() {
            self.sources.remove(source);
        }
        self.note(source, &outcome.streams, window_end)
    }

    /// Notes how each of the `streams` `source` reported ended in a fetch whose window ends at
    /// `window_end`, by the rules of [this module](self), and returns its stream with the
    /// largest lag, or `None` when the source has no stream to name.
    pub fn note(
        &mut self,
        source: &str,
        streams: &BTreeMap<String, StreamResult>,
        window_end: DateTime<Utc>,
    ) -> Option<Lag> {
        if !streams.is_empty() {
            if !self.sources.contains_key(source) {
                self.sources.insert(source.to_owned(), BTreeMap::new());
            }
            if let Some(kept) = self.sources.get_mut(source) {
                kept.retain(|stream, _| streams.contains_key(stream));
                for (stream, result) in streams {
                    let read_to_its_end = result.status == StreamStatus::Ok && !result.stopped;
                    match kept.get_mut(stream) {
                        Some(through) if read_to_its_end => *through = (*through).max(window_end),
                        Some(_) => {}
                        None => {
                            kept.insert(stream.clone(), window_end);
                        }
                    }
                }
            }
        }
        let mut largest: Option<(&String, i64)> = None;
        for (stream, through) in self.sources.get(source)? {
            let seconds = (window_end - *through).num_seconds().max(0);
            if largest.is_none_or(|(_, most)| seconds > most) {
                largest = Some((stream, seconds));
            }
        }
        largest.map(|(stream, seconds)| Lag {
            stream: stream.clone(),
            seconds,
        })
    }
}

/// Reads `lag.json`; a missing file is an empty one.
///
/// # Errors
///
/// Returns an error when the file cannot be read or decoded, or is of a version this build does
/// not know.
pub fn load(path: &Path) -> Result<Lags> {
    match fs::read(path) {
        Ok(bytes) => {
            let lags: Lags = serde_json::from_slice(&bytes)
                .with_context(|| format!("decoding {}", path.display()))?;
            if lags.version != 1 {
                bail!(
                    "{} has unsupported lag version {}",
                    path.display(),
                    lags.version
                );
            }
            Ok(lags)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Lags::default()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

/// Replaces `lag.json` whole with `lags`.
///
/// # Errors
///
/// Returns an error when the file cannot be written.
pub fn write(path: &Path, lags: &Lags) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(lags).context("serializing stream lags")?;
    write_replace(path, &bytes)
}

/// What a source's tests read of a run as the fetch reads it.
#[cfg(test)]
pub(crate) mod testing {
    use anyhow::Result;
    use chrono::{DateTime, Utc};

    use super::{Lag, Lags};
    use crate::pointer::Schemes;
    use crate::source::{FetchRequest, Message, Op, Request, Session, PROTOCOL_VERSION};

    /// The lag the fetch prints for the source of `request` once its run sent `messages`,
    /// when each stream the run reported last read to its end in the window that ended at
    /// `last_end`: the messages pass through the protocol's [`Session`], as a fetch's do. A
    /// source's own fixtures run its fetch without the hello its `run` sends first; the hello
    /// that names the streams the run ended is sent for them.
    pub(crate) fn lag_after(
        request: &FetchRequest,
        messages: &[Message],
        last_end: DateTime<Utc>,
    ) -> Result<Option<Lag>> {
        let wire = Request::Fetch(request.clone());
        let schemes = Schemes::new([request.source.scheme.clone()]);
        let mut session = Session::new(&wire, &schemes);
        if !matches!(messages.first(), Some(Message::Hello { .. })) {
            session.accept(Message::Hello {
                protocol: PROTOCOL_VERSION,
                scheme: request.source.scheme.clone(),
                ops: vec![Op::Fetch],
                verbatim: true,
                streams: messages
                    .iter()
                    .filter_map(|message| match message {
                        Message::StreamEnd { stream, .. } => Some(stream.clone()),
                        _ => None,
                    })
                    .collect(),
            })?;
        }
        for message in messages {
            session.accept(message.clone())?;
        }
        let outcome = session.finish(Ok(()));
        let source = &request.source.id;
        let mut lags = Lags::default();
        lags.sources.insert(
            source.clone(),
            outcome
                .streams
                .keys()
                .map(|stream| (stream.clone(), last_end))
                .collect(),
        );
        Ok(lags.note(source, &outcome.streams, request.window_end))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use anyhow::Result;
    use chrono::{DateTime, Utc};

    use super::*;
    use crate::source::{StreamResult, StreamStatus};

    fn at(time: &str) -> Result<DateTime<Utc>> {
        Ok(DateTime::parse_from_rfc3339(time)?.with_timezone(&Utc))
    }

    /// How each of `streams` ended: read to its end (`"ok"`), stopped short, or failed.
    fn ended(streams: &[(&str, &str)]) -> BTreeMap<String, StreamResult> {
        streams
            .iter()
            .map(|(stream, how)| {
                let status = if *how == "error" {
                    StreamStatus::Error
                } else {
                    StreamStatus::Ok
                };
                let result = StreamResult {
                    status,
                    cursor: (status == StreamStatus::Ok).then(|| "cursor".to_owned()),
                    error: (status == StreamStatus::Error).then(|| "failed".to_owned()),
                    stopped: *how == "stopped",
                };
                ((*stream).to_owned(), result)
            })
            .collect()
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "it stands for what `Lags::note` returns, which the asserts compare it with"
    )]
    fn lag(stream: &str, seconds: i64) -> Option<Lag> {
        Some(Lag {
            stream: stream.to_owned(),
            seconds,
        })
    }

    #[test]
    fn a_stream_is_behind_by_the_time_since_the_last_window_it_read_to_its_end() -> Result<()> {
        let mut lags = Lags::default();
        // A tie goes to the first stream by name.
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("b", "ok"), ("a", "ok")]),
                at("2026-10-27T00:00:00Z")?
            ),
            lag("a", 0)
        );
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("a", "ok"), ("b", "stopped")]),
                at("2026-10-27T01:00:00Z")?
            ),
            lag("b", 3_600)
        );
        // A failed stream did not read to its end either.
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("a", "ok"), ("b", "error")]),
                at("2026-10-27T03:00:00Z")?
            ),
            lag("b", 10_800)
        );
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("a", "stopped"), ("b", "ok")]),
                at("2026-10-27T04:00:00Z")?
            ),
            lag("a", 3_600)
        );
        Ok(())
    }

    #[test]
    fn a_stream_with_no_entry_starts_its_clock_at_the_first_window_it_is_read_in() -> Result<()> {
        let mut lags = Lags::default();
        let stopped = ended(&[("a", "stopped")]);
        assert_eq!(
            lags.note("github", &stopped, at("2026-10-27T00:00:00Z")?),
            lag("a", 0)
        );
        assert_eq!(
            lags.note("github", &stopped, at("2026-10-27T02:00:00Z")?),
            lag("a", 7_200)
        );
        Ok(())
    }

    #[test]
    fn a_window_end_before_the_stored_one_is_no_lag() -> Result<()> {
        let mut lags = Lags::default();
        lags.note(
            "github",
            &ended(&[("a", "ok")]),
            at("2026-10-27T04:00:00Z")?,
        );
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("a", "stopped")]),
                at("2026-10-27T01:00:00Z")?
            ),
            lag("a", 0)
        );
        // Reading to its end in an earlier window does not move the stream's clock back.
        lags.note(
            "github",
            &ended(&[("a", "ok")]),
            at("2026-10-27T02:00:00Z")?,
        );
        assert_eq!(
            lags.note(
                "github",
                &ended(&[("a", "stopped")]),
                at("2026-10-27T05:00:00Z")?
            ),
            lag("a", 3_600)
        );
        Ok(())
    }

    #[test]
    fn only_the_streams_a_source_reported_are_kept_and_one_that_reported_none_keeps_its_own(
    ) -> Result<()> {
        let mut lags = Lags::default();
        lags.note(
            "github",
            &ended(&[("a", "ok"), ("b", "ok")]),
            at("2026-10-27T00:00:00Z")?,
        );
        lags.note(
            "echo",
            &ended(&[("C0EXAMPLE01", "ok")]),
            at("2026-10-27T00:00:00Z")?,
        );
        lags.note(
            "github",
            &ended(&[("a", "stopped")]),
            at("2026-10-27T01:00:00Z")?,
        );
        assert_eq!(
            lags.sources
                .get("github")
                .map(|streams| streams.keys().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["a"])
        );
        // A source that failed before it named its streams keeps its entries, and its lag is
        // read from them.
        assert_eq!(
            lags.note("github", &BTreeMap::new(), at("2026-10-27T03:00:00Z")?),
            lag("a", 10_800)
        );
        assert_eq!(
            lags.sources
                .get("github")
                .map(|streams| streams.keys().map(String::as_str).collect::<Vec<_>>()),
            Some(vec!["a"])
        );
        // A source the fetch did not run keeps its entries.
        assert!(lags.sources.contains_key("echo"));
        // A source with no stream, reported or kept, has no stream to name.
        assert_eq!(
            lags.note("empty", &BTreeMap::new(), at("2026-10-27T03:00:00Z")?),
            None
        );
        assert!(!lags.sources.contains_key("empty"));
        Ok(())
    }

    /// A run that failed before it named its streams keeps the source's entries; one that ran
    /// without error and named none forgets them, so its old streams name no lag.
    #[test]
    fn a_run_that_names_no_stream_forgets_the_source_unless_it_failed() -> Result<()> {
        let run = |error: Option<&str>| SourceOutcome {
            records: Vec::new(),
            streams: BTreeMap::new(),
            warnings: Vec::new(),
            verbatim: None,
            error: error.map(str::to_owned),
        };
        let mut lags = Lags::default();
        lags.note(
            "github",
            &ended(&[("a", "ok")]),
            at("2026-10-27T00:00:00Z")?,
        );
        assert_eq!(
            lags.note_run(
                "github",
                &run(Some("no hello")),
                at("2026-10-27T01:00:00Z")?
            ),
            lag("a", 3_600)
        );
        assert_eq!(
            lags.note_run("github", &run(None), at("2026-10-27T02:00:00Z")?),
            None
        );
        assert!(!lags.sources.contains_key("github"));
        Ok(())
    }

    #[test]
    fn the_file_is_read_back_as_written_and_a_later_version_is_refused() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-memory-lag-test-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        let checked = read_back(&root.join("lag.json"));
        std::fs::remove_dir_all(&root)?;
        checked
    }

    fn read_back(path: &std::path::Path) -> Result<()> {
        assert_eq!(load(path)?, Lags::default());
        let mut lags = Lags::default();
        lags.note(
            "github",
            &ended(&[("a", "ok")]),
            at("2026-10-27T00:00:00Z")?,
        );
        write(path, &lags)?;
        assert_eq!(load(path)?, lags);
        std::fs::write(
            path,
            r#"{"version":1,"sources":{"github":{"a":"2026-10-27T00:00:00Z"}},"later":true}"#,
        )?;
        assert_eq!(
            load(path)?,
            lags,
            "a field this build does not know is ignored"
        );
        std::fs::write(path, r#"{"version":2,"sources":{}}"#)?;
        assert!(load(path).is_err());
        Ok(())
    }
}
