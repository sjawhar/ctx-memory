//! What a fetch writes where an ingest reads it, the window's manifest and the fetch's standard
//! output, which prints the manifest, and what only its standard error carries: the job log,
//! which only the deployment's operators read.
//!
//! Nothing a fetch writes to the window names an item the deployment excludes, or quotes what a
//! server answered, a configured value says or an external source wrote. So the window carries:
//!
//! - a built-in source's warning in its own words ([`Warning::message`]), unless an exclusion
//!   pattern names the item it is about ([`Warning::about`]) or the source's own exclusions do
//!   ([`Warning::excluded`]): then it carries nothing of the warning;
//! - of an external source's warnings, whose words are the source's own and can name anything,
//!   how many each of its streams raised;
//! - of an error, of a source or of a stream, a fixed line, since an error's words come from
//!   wherever it arose: a server's answer, the item a source was reading, a pointer a source
//!   sent that the session refused.
//!
//! The job log carries, a line each, every warning the window does not carry whole and every
//! error, whole: `ctx fetch: not in the window: source <id>[ stream <stream>]: <warning|error>:
//! <words>`, flattened to one line with any credential taken out.
//!
//! [`Warning::message`]: crate::source::Warning::message
//! [`Warning::about`]: crate::source::Warning::about
//! [`Warning::excluded`]: crate::source::Warning::excluded

use std::collections::BTreeMap;

use crate::exclude::Exclusion;
use crate::source::{SourceWarning, StreamResult};

/// What the window says of a stream that failed.
pub(super) const STREAM_FAILED: &str = "the stream failed; the fetch's standard error says why";
/// What the window says of a source that failed.
pub(super) const SOURCE_FAILED: &str = "the source failed; the fetch's standard error says why";

/// What the window says of a source's run: its warnings, the error of each stream that failed,
/// and its own.
pub(super) struct Settled {
    pub(super) window: Vec<String>,
    pub(super) stream_errors: BTreeMap<String, String>,
    pub(super) source_error: Option<String>,
}

/// What the window says of the run of the source `source`, a built-in one when `built_in`, of
/// its `warnings`, its `streams` and its `error`; the job log's lines it writes to standard
/// error at once.
pub(super) fn settle(
    source: &str,
    built_in: bool,
    warnings: &[SourceWarning],
    streams: &BTreeMap<String, StreamResult>,
    error: Option<&str>,
    exclusion: &Exclusion,
) -> Settled {
    let mut said = Said::warnings(
        source,
        built_in,
        warnings,
        &|stream| streams.contains_key(stream),
        exclusion,
    );
    let stream_errors = streams
        .iter()
        .filter_map(|(stream, outcome)| {
            let said_error = said.error(source, Some(stream), outcome.error.as_deref(), error);
            said_error.map(|said_error| (stream.clone(), said_error))
        })
        .collect();
    let source_error = said.error(source, None, error, None);
    for line in &said.log {
        eprintln!("{line}");
    }
    Settled {
        window: said.window,
        stream_errors,
        source_error,
    }
}

/// What a source's run gives the window and the job log.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct Said {
    /// The window's warnings.
    pub(super) window: Vec<String>,
    /// The job log's lines.
    pub(super) log: Vec<String>,
}

impl Said {
    /// What the window and the job log say of `warnings`, which the source `source` raised, a
    /// built-in one when `built_in`, and of which `ended` tells each stream the source ended.
    pub(super) fn warnings(
        source: &str,
        built_in: bool,
        warnings: &[SourceWarning],
        ended: &dyn Fn(&str) -> bool,
        exclusion: &Exclusion,
    ) -> Self {
        let mut said = Self::default();
        if !built_in {
            let mut counts: BTreeMap<Option<&str>, usize> = BTreeMap::new();
            for warning in warnings {
                said.log_line(
                    source,
                    warning.stream.as_deref(),
                    "warning",
                    warning.whole(),
                );
                // A stream the source never ended is a word of its own, not one of its streams.
                let stream = warning.stream.as_deref().filter(|stream| ended(stream));
                *counts.entry(stream).or_default() += 1;
            }
            for (stream, count) in counts {
                said.window.push(format!(
                    "source {source}{}: {count} warning(s) in the source's own words, which only the fetch's standard error carries",
                    of_stream(stream)
                ));
            }
            return said;
        }
        for warning in warnings {
            let withheld = warning.excluded
                || warning
                    .about
                    .as_deref()
                    .is_some_and(|pointer| exclusion.matches(pointer));
            if withheld {
                said.log_line(
                    source,
                    warning.stream.as_deref(),
                    "warning",
                    warning.whole(),
                );
                continue;
            }
            said.window.push(format!(
                "source {source}{}: {}",
                of_stream(warning.stream.as_deref()),
                warning.message
            ));
            if let Some(detail) = &warning.detail {
                said.log_line(source, warning.stream.as_deref(), "warning", detail);
            }
        }
        said
    }

    /// What the window says of an `error` of the source `source`, or of its `stream`: a fixed
    /// line, the error whole going to the job log, unless it is `logged` already, as a stream's
    /// error is that its source's failure gave it.
    pub(super) fn error(
        &mut self,
        source: &str,
        stream: Option<&str>,
        error: Option<&str>,
        logged: Option<&str>,
    ) -> Option<String> {
        let error = error?;
        if logged != Some(error) {
            self.log_line(source, stream, "error", error);
        }
        Some(
            if stream.is_some() {
                STREAM_FAILED
            } else {
                SOURCE_FAILED
            }
            .to_owned(),
        )
    }

    fn log_line(&mut self, source: &str, stream: Option<&str>, kind: &str, words: &str) {
        self.log.push(format!(
            "ctx fetch: not in the window: source {source}{}: {kind}: {}",
            of_stream(stream.map(crate::redact::flattened).as_deref()),
            crate::redact::flattened(words)
        ));
    }
}

/// ` stream <stream>`, or nothing for none.
fn of_stream(stream: Option<&str>) -> String {
    stream.map_or_else(String::new, |stream| format!(" stream {stream}"))
}
