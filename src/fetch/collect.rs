//! Collecting what one source's run gives the window: its records, its cursors as the
//! manifest holds them, and its manifest entry ([`collect_source_result`]).

use std::collections::BTreeMap;

use anyhow::Result;

use crate::config::{DataDir, SourceConfig};
use crate::eligibility::Eligibility;
use crate::exclude::Exclusion;
use crate::fetch_index::FetchIndex;
use crate::record::Record;
use crate::source::{self, SourceOutcome, StreamResult, StreamStatus};
use crate::store;
use crate::windows::{SourceManifest, SourcedRecord, Status, StreamManifest};

use super::log_only;
use super::sources::SourceRun;
use super::window_records::{eligible_records, window_records, WindowRecords};

/// What one fetch execution accumulates across its sources.
#[derive(Default)]
pub(super) struct Collected {
    pub(super) records: Vec<SourcedRecord>,
    pub(super) sources: BTreeMap<String, SourceManifest>,
    pub(super) warnings: Vec<String>,
    pub(super) errored: Vec<(String, String)>,
}

/// The exclusion patterns a source's request carries: a built-in source's reading skips what
/// they name. An external source gets none, because one written for protocol 1 may refuse a
/// request field it does not know; the fetch drops what the patterns name all the same.
pub(crate) fn source_exclude(spec: &SourceConfig, exclusion: &Exclusion) -> Vec<String> {
    if built_in(spec) {
        exclusion.patterns().to_vec()
    } else {
        Vec::new()
    }
}

/// Whether `spec` is a source this crate implements, whose warnings say what keeps their words
/// from the window ([`source::Warning`]), rather than an external program's.
fn built_in(spec: &SourceConfig) -> bool {
    crate::config::default_scheme(&spec.kind).is_some()
}

pub(super) fn collect_source_result(
    spec: &SourceConfig,
    result: SourceRun,
    collected: &mut Collected,
    data: &DataDir,
    index: &mut FetchIndex,
    exclusion: &Exclusion,
    eligibility: &Eligibility,
) -> Result<()> {
    let SourceRun {
        cursors,
        discovered,
        outcome,
    } = result;
    let cursors = window_cursors(spec, cursors, exclusion)?;
    let failed = outcome.has_errors();
    let verbatim = outcome.verbatim;
    let SourceOutcome {
        records: fetched,
        streams: results,
        warnings,
        error,
        history,
        ..
    } = outcome;
    // What the window says of the run is settled, and the job log's lines are written, before
    // any step that can fail: a fetch that fails later says them nowhere else.
    let log_only::Settled {
        mut window,
        mut stream_errors,
        source_error,
    } = log_only::settle(
        &spec.id,
        built_in(spec),
        &warnings,
        &results,
        error.as_deref(),
        exclusion,
    );
    collected.warnings.append(&mut window);
    if let Some(verbatim) = verbatim {
        store::write_source_verbatim(&data.sources(), &spec.id, verbatim)?;
    }
    let fetched = fetched
        .into_iter()
        .filter(|record| !exclusion.matches(&record.pointer))
        .collect::<Vec<_>>();
    let (fetched, refused) = eligible_records(fetched, eligibility);
    if refused > 0 {
        collected.warnings.push(format!(
            "source {}: {refused} message(s) were not eligible and are not stored",
            spec.id
        ));
    }
    index.confirm(data, &fetched)?;
    let held = index.unchanged(&fetched)?;
    // A message written before its item is read from is history unless a window delivered it.
    let history = fetched
        .iter()
        .map(|record| Ok(history.contains(&record.pointer) && !index.delivered(&record.pointer)?))
        .collect::<Result<Vec<_>>>()?;
    let WindowRecords {
        records,
        repeated,
        copies,
        history,
    } = window_records(&fetched, &held, &history)?;
    warn_of_repeats(&spec.id, repeated, copies, &mut collected.warnings);
    warn_of_history(&spec.id, history, &mut collected.warnings);

    let mut streams = BTreeMap::new();
    for (stream, outcome) in &results {
        if outcome.status == StreamStatus::Error {
            collected.errored.push((
                spec.id.clone(),
                outcome
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("stream {stream} failed")),
            ));
        }
        streams.insert(
            stream.clone(),
            stream_manifest(
                stream,
                outcome,
                stream_errors.remove(stream),
                &cursors,
                &discovered,
                records.iter(),
            ),
        );
    }
    if let Some(error) = error.as_deref() {
        collected.errored.push((spec.id.clone(), error.to_owned()));
    }
    let status = if failed { Status::Error } else { Status::Ok };
    collected.sources.insert(
        spec.id.clone(),
        SourceManifest {
            kind: spec.kind.clone(),
            status,
            error: source_error,
            streams,
        },
    );
    collected
        .records
        .extend(records.into_iter().map(|record| SourcedRecord {
            source: spec.id.clone(),
            record,
        }));
    Ok(())
}

/// The cursors the source `spec` was given, as its window's manifest holds them (`cursor_used`):
/// a GitHub cursor written before a pattern named the issue it resumes after without that issue,
/// as the source holds it, and no cursor at all for a GitHub stream whose cursor this build
/// cannot read ([`crate::source::github::cursor_in_window`]); every other as it is.
fn window_cursors(
    spec: &SourceConfig,
    cursors: BTreeMap<String, String>,
    exclusion: &Exclusion,
) -> Result<BTreeMap<String, String>> {
    if spec.kind != "github" {
        return Ok(cursors);
    }
    let scheme = source::scheme(spec)?;
    Ok(cursors
        .into_iter()
        .filter_map(|(stream, cursor)| {
            let held = source::github::cursor_in_window(&stream, &cursor, &scheme, exclusion)?;
            Some((stream, held))
        })
        .collect())
}

/// Warns, by stream of the source `source`, of the messages it delivered again unchanged since
/// an earlier window (`repeated`) and of the records it sent more than once in this fetch
/// (`copies`), neither of which the window holds again.
fn warn_of_repeats(
    source: &str,
    repeated: BTreeMap<String, usize>,
    copies: BTreeMap<String, usize>,
    warnings: &mut Vec<String>,
) {
    for (stream, count) in repeated {
        warnings.push(format!(
            "source {source} stream {stream}: {count} message(s) were delivered again unchanged since an earlier window and are not new"
        ));
    }
    for (stream, count) in copies {
        warnings.push(format!(
            "source {source} stream {stream}: {count} record(s) repeated a version of a message the source sent more than once in this fetch and are not written again"
        ));
    }
}

/// Warns, by stream of the source `source`, of the messages written before their item was read
/// from that no earlier window delivered and that nothing new of their item came with
/// (`history`), which the window does not hold.
fn warn_of_history(source: &str, history: BTreeMap<String, usize>, warnings: &mut Vec<String>) {
    for (stream, count) in history {
        warnings.push(format!(
            "source {source} stream {stream}: {count} message(s) were written before their item was read from, and no earlier window delivered them, so they are not new and are not stored"
        ));
    }
}

/// The manifest entry of `stream`, whose error the window says as `error`.
pub(super) fn stream_manifest<'r>(
    stream: &str,
    outcome: &StreamResult,
    error: Option<String>,
    cursors: &BTreeMap<String, String>,
    discovered: &[source::DiscoveredStream],
    records: impl Iterator<Item = &'r Record> + Clone,
) -> StreamManifest {
    let matching = records.filter(|record| record.stream == stream);
    let label = matching.clone().find_map(|record| record.label.clone());
    let records = matching.count();
    let owner = discovered
        .iter()
        .find(|candidate| candidate.stream == stream)
        .map(|candidate| candidate.owner.clone());
    StreamManifest {
        status: match outcome.status {
            StreamStatus::Ok => Status::Ok,
            StreamStatus::Error => Status::Error,
        },
        error,
        cursor_used: cursors.get(stream).cloned(),
        cursor_next: outcome.cursor.clone(),
        records,
        label,
        owner,
    }
}
