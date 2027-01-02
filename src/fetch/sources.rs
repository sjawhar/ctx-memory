//! Preparation and ordered execution of the fetch's source lanes.

use std::collections::BTreeMap;
use std::fs;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context as _, Result};

use crate::config::{DataDir, SourceConfig};
use crate::cursor::Cursors;
use crate::exclude::Exclusion;
use crate::source::{
    self, FetchRequest, Request as SourceRequest, Session, SourceOutcome, SourceRef,
};

use super::{source_exclude, Span};

pub(super) fn run_sources(
    prepared: &[(Prepared<'_>, Span)],
    schemes: &crate::pointer::Schemes,
    source_run: &mut source::FetchRun,
) -> Result<Vec<(SourceRun, Duration)>> {
    let mut lanes: BTreeMap<&str, Vec<(usize, &Prepared<'_>)>> = BTreeMap::new();
    for (index, (source, _)) in prepared.iter().enumerate() {
        lanes
            .entry(&source.spec.kind)
            .or_default()
            .push((index, source));
    }
    let joined = std::thread::scope(|scope| {
        let mut source_run = Some(source_run);
        let handles = lanes
            .iter()
            .map(|(kind, lane)| {
                let mut run = if source::FetchRun::owns(kind) {
                    source_run.take()
                } else {
                    None
                };
                scope.spawn(move || {
                    let mut results = Vec::with_capacity(lane.len());
                    for &(index, source) in lane {
                        let started = Instant::now();
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            run_prepared(source, schemes, run.as_deref_mut())
                        }))
                        .map_err(|panic| source_panic(&source.spec.id, &*panic))?;
                        results.push((index, result, started.elapsed()));
                    }
                    Ok::<_, anyhow::Error>(results)
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .zip(lanes.values())
            .map(|(handle, lane)| {
                let id = lane
                    .first()
                    .map_or("unknown", |(_, source)| source.spec.id.as_str());
                handle.join().map_err(|panic| source_panic(id, &*panic))?
            })
            .collect::<Vec<_>>()
    });
    let mut results = std::iter::repeat_with(|| None)
        .take(prepared.len())
        .collect::<Vec<_>>();
    for lane in joined {
        for (index, result, elapsed) in lane? {
            let slot = results
                .get_mut(index)
                .context("source lane returned an invalid index")?;
            *slot = Some((result, elapsed));
        }
    }
    results
        .into_iter()
        .map(|result| result.context("source lane returned no result"))
        .collect()
}

fn source_panic(id: &str, panic: &(dyn std::any::Any + Send)) -> anyhow::Error {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&str>().copied())
        .unwrap_or("non-string panic");
    anyhow!("source {id} panicked: {message}")
}

pub(super) struct Prepared<'a> {
    pub(super) spec: &'a SourceConfig,
    request: SourceRequest,
    cursors: BTreeMap<String, String>,
    discovered: Vec<source::DiscoveredStream>,
}

pub(super) fn prepare_source<'a>(
    tree: &crate::tree::Tree,
    data: &DataDir,
    spec: &'a SourceConfig,
    span: &Span,
    cursors: &Cursors,
    exclusion: &Exclusion,
) -> Result<Prepared<'a>> {
    let scheme = source::scheme(spec)?;
    let discovered = spec
        .discover_field
        .as_deref()
        .map_or_else(Vec::new, |field| source::discover_streams(tree, field));
    let requested_cursors = cursors
        .sources
        .get(&spec.id)
        .map_or_else(BTreeMap::new, |streams| {
            streams
                .iter()
                .map(|(stream, entry)| (stream.clone(), entry.cursor.clone()))
                .collect()
        });
    let state_dir = data.source_state(&spec.id);
    fs::create_dir_all(&state_dir).with_context(|| format!("creating {}", state_dir.display()))?;
    let request = SourceRequest::Fetch(FetchRequest {
        protocol: source::PROTOCOL_VERSION,
        source: SourceRef {
            id: spec.id.clone(),
            kind: spec.kind.clone(),
            scheme,
        },
        config: source::config_json(spec)?,
        window_end: span.window_end,
        backfill_hours: span.backfill_hours,
        cursors: requested_cursors.clone(),
        discovered: discovered.clone(),
        state_dir,
        exclude: source_exclude(spec, exclusion),
    });
    Ok(Prepared {
        spec,
        request,
        cursors: requested_cursors,
        discovered,
    })
}

fn run_prepared(
    prepared: &Prepared<'_>,
    schemes: &crate::pointer::Schemes,
    run: Option<&mut source::FetchRun>,
) -> SourceRun {
    let request = &prepared.request;
    let mut session = Session::new(request, schemes);
    let outcome = if let Some(run) = run {
        run.run(request, &mut |message| session.accept(message).map(|_| ()))
    } else {
        source::open(prepared.spec, request.source().scheme.as_str()).and_then(|source| {
            source.run(request, &mut |message| session.accept(message).map(|_| ()))
        })
    };
    let outcome = session.finish(outcome);
    SourceRun {
        cursors: prepared.cursors.clone(),
        discovered: prepared.discovered.clone(),
        outcome,
    }
}

pub(super) struct SourceRun {
    pub(super) cursors: BTreeMap<String, String>,
    pub(super) discovered: Vec<source::DiscoveredStream>,
    pub(super) outcome: SourceOutcome,
}

impl SourceRun {
    /// Whether a stream of this run had no cursor, and so read the backfill.
    pub(super) fn read_backfill(&self) -> bool {
        self.outcome
            .streams
            .keys()
            .any(|stream| !self.cursors.contains_key(stream))
    }
}
