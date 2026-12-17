//! Fetch execution, staging, and durable window completion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use fs2::FileExt as _;

use crate::atomic::write_replace;
use crate::backfill;
use crate::config::{DataDir, SourceConfig, StateDir};
use crate::context::Context;
use crate::cursor::{self, AdvanceOutcome};
use crate::delta::{self, Delta};
use crate::eligibility::Eligibility;
use crate::exclude::Exclusion;
use crate::fetch_index::{FetchIndex, Opened};
use crate::lag;
use crate::lease::{self, Lease};
use crate::record::Record;
use crate::redact::one_line;
use crate::render;
use crate::replay::{self, Taken};
use crate::source::{self, SourceOutcome, StreamResult, StreamStatus};
use crate::store::{self, Store};
use crate::windows::{
    self, Manifest, SourceManifest, SourcedRecord, Status, StreamManifest, Window,
};
use sources::{prepare_source, run_sources, SourceRun};
use window_records::{eligible_records, window_records, WindowRecords};

/// Parameters controlling one fetch execution.
#[derive(Clone, Debug)]
pub struct FetchOptions {
    pub window_end: DateTime<Utc>,
    pub only: Vec<String>,
    /// Seed the GitHub watch list from the windows after the marker before the sources run.
    pub watch_waiting: bool,
    /// Seed the GitHub watch list with the items this file names before the sources run.
    pub watch_items: Option<PathBuf>,
    /// Seed the GitHub watch list with the open pull requests of this repository, `owner/name`,
    /// whose pending review requests name the person, before the sources run.
    pub seed_open_requests: Option<String>,
}

/// The published window, source results, and cursor movement from a fetch execution.
#[derive(Debug)]
pub struct FetchOutcome {
    pub published: Published,
    pub errored: Vec<(String, String)>,
    pub cursors: AdvanceOutcome,
}

/// Runs every selected configured source into one complete staged window, then moves the cursor
/// of every stream that stored its messages.
///
/// The fetch index ([`crate::fetch_index`]) is read from the share before the sources run and
/// written back once the cursors moved. Its standard error names how the index was found, how
/// long each source ran, each warning and error the window does not carry whole
/// ([`log_only`]), how far behind each source's furthest-behind stream is ([`crate::lag`]),
/// whether the index was kept, and ends with how long each phase took.
///
/// # Errors
///
/// Returns an error when the fetch runs as a Cloud Run job with no lease bucket, another fetch
/// holds the state lock, state artifacts cannot be persisted, or an invalid selected source is
/// requested. Source failures are retained in the returned outcome and its manifest. A fetch
/// index that cannot be written back is said on standard error and fails nothing.
pub fn fetch(context: &Context, options: &FetchOptions) -> Result<FetchOutcome> {
    let started = Instant::now();
    let (_lock, lease) = become_the_writer(context)?;
    let state = context.state()?;
    let data = context.data()?;
    validate_selection(&context.config.sources, &options.only)?;
    let mut source_run = source::FetchRun::default();
    let exclusion = Exclusion::configured(&context.config)?;
    seed::requested(context, data, options, &mut source_run, &exclusion)?;
    let eligibility = Eligibility::configured(&context.config)?;
    let cursors = load_cursors(data)?;
    // Read before the window is staged, so a file this build cannot read stops the fetch with
    // nothing staged.
    let mut backfills = backfill::load(&data.backfill())?;
    let staged = windows::stage(&data.windows(), options.window_end)?;
    let mut lags = load_lags(data);
    let indexing = Instant::now();
    let mut index = open_index(data, state)?;
    let indexed = indexing.elapsed();
    let schemes = source::configured_schemes(&context.config.sources)?;
    let generated_at = Utc::now();
    let mut collected = Collected::default();
    let reads = begin_backfills(context, data, options, &mut backfills)?;

    let sourcing = Instant::now();
    let prepared = reads
        .into_iter()
        .map(|(spec, span)| {
            prepare_source(&context.tree, data, spec, &span, &cursors, &exclusion)
                .map(|prepared| (prepared, span))
        })
        .collect::<Result<Vec<_>>>()?;
    check_lease(lease.as_ref(), "fetching the sources")?;
    let results = run_sources(&prepared, &schemes, source_run)?;
    let mut behind = Vec::new();
    for ((source, span), (result, elapsed)) in prepared.iter().zip(results) {
        let spec = source.spec;
        let lag = report_source(&spec.id, elapsed, &result, &mut lags, options.window_end);
        behind.extend(lag.map(|lag| (spec.id.as_str(), lag)));
        collected.warnings.extend(span.warning(&spec.id, &result));
        collect_source_result(
            spec,
            result,
            &mut collected,
            data,
            &mut index,
            &exclusion,
            &eligibility,
        )?;
    }
    let sourced = sourcing.elapsed();
    let writer = Publisher {
        context,
        data,
        index: Some(&index),
        lease: lease.as_ref(),
        exclusion: &exclusion,
        schemes,
        owners: delta::Owners::discover(&context.tree, &context.config.sources),
    };

    let Collected {
        records,
        sources,
        warnings,
        errored,
    } = collected;
    let exit_status = if errored.is_empty() {
        Status::Ok
    } else {
        Status::Error
    };
    let manifest = Manifest {
        version: 1,
        window: staged.id.to_string(),
        generated_at,
        window_end: options.window_end,
        sources,
        warnings,
        exit_status,
        replay_of: None,
        replay_cohort: None,
    };
    let publishing = Instant::now();
    let (published, mut parts) = writer.publish(staged, &records, manifest)?;
    let cursors_started = Instant::now();
    // The streams that stored their messages move their own cursors; a failed stream holds only
    // its own, so the next fetch re-reads only what this one did not store.
    check_lease(lease.as_ref(), "moving the cursors")?;
    let cursors = cursor::advance(&data.cursors(), &published.window.id, &published.manifest)?;
    // A source whose backfill reads are all stored reads the configured backfill next time.
    if backfills.finish(&published.manifest) {
        backfill::write(&data.backfill(), &backfills)?;
    }
    keep_lags(data, &lags, &behind);
    parts.cursors = cursors_started.elapsed().as_secs_f64();
    let keeping = Instant::now();
    keep_index(index, data, lease.as_ref());
    parts.keep = keeping.elapsed().as_secs_f64();
    let published_in = publishing.elapsed();
    release_the_lease(lease);
    parts.report(indexed, sourced, published_in, started);
    Ok(FetchOutcome {
        published,
        errored,
        cursors,
    })
}

/// Closes to every user but the fetch's own each file of its own state that an earlier build or
/// a source left open: the sources' state, the cursors and the lags, which can name what the
/// deployment excludes and which no session reads. A file it cannot close it says on standard
/// error, and fails nothing: the ingest runner starts no session whose user could read it. The
/// fetch closes them before it reads the cursors ([`load_cursors`]), and again once the sources
/// ran, before it publishes the window ([`Publisher::publish`]).
fn close_own_state(data: &DataDir) {
    for path in [data.source_states(), data.cursors(), data.lag()] {
        for (file, error) in crate::atomic::close_to_others(&path) {
            eprintln!(
                "ctx fetch: could not close {} to other users: {error}",
                file.display()
            );
        }
    }
}

/// The cursors the sources are given, once the fetch's own state is closed to other users
/// ([`close_own_state`]).
fn load_cursors(data: &DataDir) -> Result<cursor::Cursors> {
    close_own_state(data);
    cursor::load(&data.cursors())
}

/// Says how long the source `id` ran, notes how each of its streams ended ([`crate::lag`]),
/// and returns its stream with the largest lag, which the fetch says once its window is
/// published.
fn report_source(
    id: &str,
    elapsed: std::time::Duration,
    result: &SourceRun,
    lags: &mut lag::Lags,
    window_end: DateTime<Utc>,
) -> Option<lag::Lag> {
    eprintln!("ctx fetch: source {id}: {:.1} s", elapsed.as_secs_f64());
    lags.note_run(id, &result.outcome, window_end)
}

/// Opens the fetch index and reads into it the windows it lacks, saying in one line how the
/// kept index was found and how many windows it lacked.
fn open_index(data: &DataDir, state: &StateDir) -> Result<FetchIndex> {
    let copying = Instant::now();
    let mut index = FetchIndex::open(data, state)?;
    let copy = copying.elapsed();
    let catching_up = Instant::now();
    // What the windows the kept index has not read delivered — a window whose write-back
    // failed, or one a run with an older kept index published — counts as delivered too.
    let caught_up = index.catch_up(data)?;
    let catch_up = catching_up.elapsed();
    let opened = match index.opened() {
        Opened::Kept { bytes } => format!("kept, {bytes} bytes"),
        Opened::Rebuilt { why } => format!("rebuilt ({why})"),
    };
    eprintln!("ctx fetch: index: {opened}, {caught_up} window(s) caught up");
    eprintln!(
        "ctx fetch: index timing: copy {:.1} s, catch-up {:.1} s",
        copy.as_secs_f64(),
        catch_up.as_secs_f64()
    );
    Ok(index)
}

/// Writes the fetch index back to the share for the next run, while this copy still holds the
/// lease, and says in one line whether it did. A run whose index was not kept costs the next
/// run the reading of the windows the kept index lacks, and nothing else, so it fails nothing.
fn keep_index(index: FetchIndex, data: &DataDir, lease: Option<&Lease>) {
    match keep_under(index, data, |before| check_lease(lease, before)) {
        Ok(bytes) => eprintln!("ctx fetch: index kept: {bytes} bytes"),
        Err(error) => eprintln!(
            "ctx fetch: index not kept: {}",
            one_line(&format!("{error:#}"))
        ),
    }
}

/// Reads how far behind each stream is ([`crate::lag`]). A file this build cannot read is said
/// on standard error and fails nothing: the lag is a reading, so each stream's clock starts
/// again at this window rather than the fetch stopping.
fn load_lags(data: &DataDir) -> lag::Lags {
    lag::load(&data.lag()).unwrap_or_else(|error| {
        eprintln!(
            "ctx fetch: lag unreadable: {}; each stream's lag counts from this window",
            one_line(&format!("{error:#}"))
        );
        lag::Lags::default()
    })
}

/// Writes how far behind each stream is for the next fetch, once the cursors moved, then says
/// each source's lag in `behind`, in the order the sources ran: a fetch that publishes no window
/// says none, as it writes no timing line. A file not written leaves the next fetch the readings
/// before this one's, and fails nothing.
fn keep_lags(data: &DataDir, lags: &lag::Lags, behind: &[(&str, lag::Lag)]) {
    if let Err(error) = lag::write(&data.lag(), lags) {
        eprintln!(
            "ctx fetch: lag not kept: {}",
            one_line(&format!("{error:#}"))
        );
    }
    for (source, lag) in behind {
        eprintln!(
            "ctx fetch: lag: source {source} {} s (stream {})",
            lag.seconds, lag.stream
        );
    }
}

/// Writes the fetch index back to the share, asking `may_write` whether this copy may still
/// write before it touches the share, where it first removes the copies earlier saves left,
/// and again once its own copy is written, immediately before the rename that publishes it: a
/// copy can outlast the lease. A refusal at either leaves the share's index as it was.
fn keep_under(
    index: FetchIndex,
    data: &DataDir,
    mut may_write: impl FnMut(&str) -> Result<()>,
) -> Result<u64> {
    may_write("keeping the fetch index")?;
    index.keep(data, || may_write("publishing the fetch index"))
}

/// A window this process published: its manifest and its delta.
#[derive(Debug)]
pub struct Published {
    pub window: Window,
    pub manifest: Manifest,
    pub delta: Delta,
}

#[derive(Default)]
struct PublishTiming {
    window: f64,
    previous: f64,
    delta: f64,
    complete: f64,
    index: f64,
    cursors: f64,
    keep: f64,
}

impl PublishTiming {
    fn report(
        &self,
        indexed: std::time::Duration,
        sourced: std::time::Duration,
        published: std::time::Duration,
        started: Instant,
    ) {
        eprintln!(
            "ctx fetch: publish timing: window {:.1} s, previous {:.1} s, delta {:.1} s, complete {:.1} s, index {:.1} s, cursors {:.1} s, keep {:.1} s",
            self.window, self.previous, self.delta, self.complete, self.index, self.cursors, self.keep
        );
        eprintln!(
            "ctx fetch: timing: index {:.1} s, sources {:.1} s, publish {:.1} s, total {:.1} s",
            indexed.as_secs_f64(),
            sourced.as_secs_f64(),
            published.as_secs_f64(),
            started.elapsed().as_secs_f64()
        );
    }
}

/// What a fetch and a replay both publish a staged window with.
struct Publisher<'a> {
    context: &'a Context,
    data: &'a DataDir,
    /// The fetch index a fetch notes each window it publishes in; a replay keeps none.
    index: Option<&'a FetchIndex>,
    lease: Option<&'a Lease>,
    exclusion: &'a Exclusion,
    schemes: crate::pointer::Schemes,
    owners: delta::Owners,
}

impl Publisher<'_> {
    /// Writes `records` and `manifest` into `staged`, computes and writes its delta against the
    /// window before it, publishes the window and notes what it delivered in the fetch index.
    fn publish(
        &self,
        staged: Window,
        records: &[SourcedRecord],
        manifest: Manifest,
    ) -> Result<(Published, PublishTiming)> {
        let mut timing = PublishTiming::default();
        let started = Instant::now();
        check_lease(self.lease, "writing the window")?;
        close_own_state(self.data);
        write_window(&staged, records, &manifest)?;
        timing.window = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let previous = windows::previous(&self.data.windows(), &staged.id)?;
        timing.previous = started.elapsed().as_secs_f64();
        let started = Instant::now();
        let snapshot = delta::open_snapshot(&self.context.tree, manifest.generated_at);
        let delta = delta::compute(
            &self.context.tree,
            &self.schemes,
            &self.owners,
            self.exclusion,
            &staged,
            previous.as_ref(),
            manifest.generated_at,
            self.context.embedding()?.embedder(),
        )?;
        // Write delta.json, delta.md, and open-snapshot.json before completing the staged window.
        delta::write(&staged, &snapshot, &delta)?;
        timing.delta = started.elapsed().as_secs_f64();
        let started = Instant::now();
        // The compute can wait on Vertex AI for a long time, long enough for this copy to lose
        // the lease; a copy that lost it publishes nothing, so the window stays staged.
        check_lease(self.lease, "publishing the window")?;
        let window = windows::complete(staged, &self.data.windows())?;
        timing.complete = started.elapsed().as_secs_f64();
        let started = Instant::now();
        // The index learns what this window delivered only once the window is published: a
        // message whose delivered version the index holds is one no later fetch delivers as new,
        // so a run that stopped before publishing must leave nothing there. An index write that
        // fails here leaves the window unread, and the next fetch reads it first.
        if let Some(index) = self.index {
            index.index_window(&window)?;
        }
        timing.index = started.elapsed().as_secs_f64();
        Ok((
            Published {
                window,
                manifest,
                delta,
            },
            timing,
        ))
    }
}

/// Fails unless this copy still holds the fetch lease, when it took one, naming what it was about
/// to do.
fn check_lease(lease: Option<&Lease>, before: &str) -> Result<()> {
    lease
        .map_or(Ok(()), Lease::check)
        .with_context(|| format!("before {before}"))
}

/// Makes this process the one writer of the data directory a fetch writes: the state
/// directory's lock, which keeps one machine single, and, where a lease bucket is set, the
/// fetch lease, which keeps the fetch job single across machines. Both are taken before anything
/// is staged, so a run that may not write writes nothing at all.
fn become_the_writer(context: &Context) -> Result<(File, Option<Lease>)> {
    // Cloud Scheduler can start the fetch job while its last execution still runs, and the two
    // executions share the data directory but not the `flock` below, which is per machine. With
    // no lease bucket neither would take a lease, so a fetch that runs as a Cloud Run job does
    // not start, and writes nothing. Cloud Run names the job it runs in `CLOUD_RUN_JOB`.
    if lease::bucket().is_none() && std::env::var_os("CLOUD_RUN_JOB").is_some() {
        bail!(
            "ctx fetch as a Cloud Run job needs CTX_LEASE_BUCKET: two executions can run at \
             once, and the fetch lease is what keeps one of them the only writer"
        );
    }
    let lock = acquire_lock(context.state()?)?;
    let lease = lease::for_role("fetch")?;
    Ok((lock, lease))
}

/// Lets the next run start at once rather than wait out the takeover window; a failure here
/// costs that run the wait and nothing else.
fn release_the_lease(lease: Option<Lease>) {
    if let Some(lease) = lease {
        if let Err(error) = lease.release() {
            eprintln!(
                "releasing the fetch lease: {}",
                one_line(&format!("{error:#}"))
            );
        }
    }
}

/// Parameters of one `ctx fetch --replay` run.
#[derive(Clone, Debug)]
pub struct ReplayOptions {
    /// The cohort file ([`crate::replay`]).
    pub cohort: PathBuf,
    /// The most messages a run keeps, past the first origin window that keeps one, which it
    /// takes whole however many it keeps.
    pub max_messages: usize,
    /// The most origin windows that keep a message a run takes.
    pub max_windows: usize,
}

/// What one replay run did.
#[derive(Debug)]
pub struct ReplayOutcome {
    /// The windows it wrote, oldest first: one for each origin window that kept a message.
    pub windows: Vec<Published>,
    /// The origin windows it took, in the cohort's order, those that kept no message among them.
    pub replayed: Vec<String>,
    /// How many cohort lines of those origin windows the deployment excludes.
    pub excluded: usize,
    /// The origin windows of the cohort that no run has replayed yet.
    pub remaining: usize,
}

/// Delivers again, as new messages in new windows, the messages of the next whole origin windows
/// of a cohort file that no run has replayed ([`crate::replay`]), and notes each origin window
/// it took in the cohort's progress file.
///
/// A message the deployment excludes is left out, and the store is not asked for it. Each other
/// message is written as the store holds it now ([`Store::get`]), not as its origin window held
/// it: a message that changed since is delivered as it is now, and indexing the new window does
/// not make an older version current again. It is new even when the store already delivered it
/// unchanged. One window is written for each origin window that keeps a message, as a fetch
/// writes one, with its delta, and it sorts after every window and after the marker. No source
/// is contacted and no cursor moves. A window a run published counts as replayed in every later
/// run of the same cohort, even when that run stopped before it could note it.
///
/// # Errors
///
/// Returns an error, and writes nothing, when another fetch holds the lock or the lease, the
/// cohort or its progress file cannot be read or belong to different cohorts, or a kept message
/// of the run is one the store does not hold. Returns an error when a window cannot be written.
pub fn replay(context: &Context, options: &ReplayOptions) -> Result<ReplayOutcome> {
    let (_lock, lease) = become_the_writer(context)?;
    let state = context.state()?;
    let data = context.data()?;
    let cohort = replay::Cohort::read(&options.cohort)?;
    let progress_path = data.replay(replay::cohort_name(&options.cohort)?);
    let mut progress = replay::load(&progress_path, &cohort.sha256)?;
    let exclusion = Exclusion::configured(&context.config)?;
    let store = Store::load(data, state)?;
    let completed = windows::after(&data.windows(), None)?;
    if note_published(&completed, &cohort.sha256, &mut progress)? {
        check_lease(lease.as_ref(), "noting the replayed windows")?;
        replay::write(&progress_path, &progress)?;
    }
    // Every kept message of the run is looked up before any window is staged, so a message the
    // store does not hold stops the run with nothing written.
    let planned = cohort
        .batch(
            &progress,
            options.max_messages,
            options.max_windows,
            |pointer| !exclusion.matches(pointer),
        )
        .into_iter()
        .map(|taken| Ok((replay_records(&store, &taken)?, taken)))
        .collect::<Result<Vec<_>>>()?;
    let window_end = replay_window_end(data, completed.last())?;
    let writer = Publisher {
        context,
        data,
        index: None,
        lease: lease.as_ref(),
        exclusion: &exclusion,
        schemes: source::configured_schemes(&context.config.sources)?,
        owners: delta::Owners::discover(&context.tree, &context.config.sources),
    };
    let mut written = Vec::new();
    let mut replayed = Vec::new();
    let mut excluded = 0;
    for (records, taken) in planned {
        let origin = taken.origin.window.to_string();
        if !records.is_empty() {
            let staged = windows::stage(&data.windows(), window_end)?;
            let manifest = Manifest {
                version: 1,
                window: staged.id.to_string(),
                generated_at: Utc::now(),
                window_end,
                sources: replay_sources(context, &records),
                warnings: Vec::new(),
                exit_status: Status::Ok,
                replay_of: Some(origin.clone()),
                replay_cohort: Some(cohort.sha256.clone()),
            };
            written.push(writer.publish(staged, &records, manifest)?.0);
        }
        check_lease(lease.as_ref(), "noting the replayed window")?;
        progress.replayed.insert(origin.clone());
        replay::write(&progress_path, &progress)?;
        excluded += taken.excluded;
        replayed.push(origin);
    }
    release_the_lease(lease);
    Ok(ReplayOutcome {
        windows: written,
        replayed,
        excluded,
        remaining: cohort.remaining(&progress),
    })
}

/// Notes in `progress` the origin window of each of `completed` that replays the cohort whose
/// SHA-256 is `cohort`, and answers whether that added one. The published windows are what the
/// runs did, whatever the progress file says: a run that stopped between publishing a window and
/// noting it must not deliver that origin window again.
fn note_published(
    completed: &[Window],
    cohort: &str,
    progress: &mut replay::Progress,
) -> Result<bool> {
    let mut added = false;
    for window in completed {
        let manifest = window.manifest()?;
        if manifest.replay_cohort.as_deref() == Some(cohort) {
            if let Some(origin) = manifest.replay_of {
                added |= progress.replayed.insert(origin);
            }
        }
    }
    Ok(added)
}

/// The window end a replay run stages its windows at: now, or a second after the newest window
/// or the window the marker holds when either ends later, so every replay window sorts after
/// both and `ctx pending` lists it.
fn replay_window_end(data: &DataDir, newest: Option<&Window>) -> Result<DateTime<Utc>> {
    let (_, held) = crate::marker::held(data)?;
    let mut end = Utc::now();
    for id in newest
        .map(|window| &window.id)
        .into_iter()
        .chain(held.as_ref())
    {
        end = end.max(id.time()? + chrono::Duration::seconds(1));
    }
    Ok(end)
}

/// The records the kept messages of one origin window are replayed as: each as the store holds
/// it now, from the source that delivered that version, and as a new message, ordered as a
/// fetch's window reads, by source, then time, then pointer.
fn replay_records(store: &Store, taken: &Taken<'_>) -> Result<Vec<SourcedRecord>> {
    let mut records = taken
        .kept
        .iter()
        .map(|pointer| {
            let (source, mut record) = store.get_sourced(pointer)?.ok_or_else(|| {
                anyhow!(
                    "replay of {}: the store holds no message {pointer}",
                    taken.origin.window
                )
            })?;
            // The store keeps a version as the first window that delivered it held it, which
            // may have been as context for a reply; replayed, it is a new message.
            record.context = false;
            Ok(SourcedRecord { source, record })
        })
        .collect::<Result<Vec<_>>>()?;
    records.sort_by(|left, right| {
        (
            left.source.as_str(),
            left.record.ts,
            left.record.pointer.as_str(),
        )
            .cmp(&(
                right.source.as_str(),
                right.record.ts,
                right.record.pointer.as_str(),
            ))
    });
    Ok(records)
}

/// The manifest entry of each source of a replay window's `records`: read, with every stream
/// that holds a record, and no cursor, because a replay reads no source. A source `ctx.toml` no
/// longer configures still delivered its messages; its kind is then unknown, and the entry names
/// the messages' pointer scheme in its place.
fn replay_sources(
    context: &Context,
    records: &[SourcedRecord],
) -> BTreeMap<String, SourceManifest> {
    let read = StreamResult {
        status: StreamStatus::Ok,
        cursor: None,
        error: None,
        stopped: false,
    };
    let mut by_source = BTreeMap::<&str, Vec<&Record>>::new();
    for sourced in records {
        by_source
            .entry(sourced.source.as_str())
            .or_default()
            .push(&sourced.record);
    }
    by_source
        .into_iter()
        .map(|(id, own)| {
            let spec = context.config.sources.iter().find(|spec| spec.id == id);
            let discovered = spec
                .and_then(|spec| spec.discover_field.as_deref())
                .map_or_else(Vec::new, |field| {
                    source::discover_streams(&context.tree, field)
                });
            let streams = own
                .iter()
                .map(|record| record.stream.as_str())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .map(|stream| {
                    // A replay reads no source, so no stream of its window failed.
                    let manifest = stream_manifest(
                        stream,
                        &read,
                        None,
                        &BTreeMap::new(),
                        &discovered,
                        own.iter().copied(),
                    );
                    (stream.to_owned(), manifest)
                })
                .collect();
            let kind = spec.map_or_else(
                || {
                    own.first()
                        .and_then(|record| record.pointer.split_once(':'))
                        .map_or_else(String::new, |(scheme, _)| scheme.to_owned())
                },
                |spec| spec.kind.clone(),
            );
            (
                id.to_owned(),
                SourceManifest {
                    kind,
                    status: Status::Ok,
                    error: None,
                    streams,
                },
            )
        })
        .collect()
}

pub(crate) fn acquire_lock(state: &StateDir) -> Result<File> {
    fs::create_dir_all(state.root())
        .with_context(|| format!("creating {}", state.root().display()))?;
    let path = state.fetch_lock();
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(file),
        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
            bail!("fetch already running")
        }
        Err(error) => Err(error).with_context(|| format!("locking {}", path.display())),
    }
}

fn validate_selection(sources: &[SourceConfig], only: &[String]) -> Result<()> {
    for source in only {
        if !sources.iter().any(|spec| spec.id == *source) {
            bail!("source {source} is not configured");
        }
    }
    Ok(())
}

/// Where one source's read in this fetch ends, and how many hours back its backfill reaches.
struct Span {
    window_end: DateTime<Utc>,
    backfill_hours: u32,
    /// Where a backfill read an earlier fetch did not store began, when the backfill reaches
    /// further back than configured to read it.
    unstored_since: Option<DateTime<Utc>>,
}

impl Span {
    /// The warning that names a backfill reaching further than configured. Only a stream with
    /// no cursor reads the backfill, so there is one only when such a stream ran.
    fn warning(&self, source: &str, run: &SourceRun) -> Option<String> {
        let start = self.unstored_since.filter(|_| run.read_backfill())?;
        Some(format!(
            "source {source}: its backfill reaches back to {}, where a read an earlier fetch did not store began",
            start.to_rfc3339_opts(SecondsFormat::AutoSi, true)
        ))
    }
}

/// Notes where each selected source's backfill starts, and writes it before any source runs, so
/// a fetch that stops before it publishes its window leaves the next one reading from there.
/// A source no longer configured keeps its start, as it keeps its cursors, for when it returns.
fn begin_backfills<'a>(
    context: &'a Context,
    data: &DataDir,
    options: &FetchOptions,
    backfills: &mut backfill::Backfills,
) -> Result<Vec<(&'a SourceConfig, Span)>> {
    let reads = context
        .config
        .sources
        .iter()
        .filter(|spec| options.only.is_empty() || options.only.contains(&spec.id))
        .map(|spec| {
            let reach = backfills.begin(
                &spec.id,
                options.window_end,
                context.config.ingest.backfill_hours,
            );
            let span = Span {
                window_end: options.window_end,
                backfill_hours: reach.hours,
                unstored_since: reach.unstored_since,
            };
            (spec, span)
        })
        .collect();
    backfill::write(&data.backfill(), backfills)?;
    Ok(reads)
}

/// What one fetch execution accumulates across its sources.
#[derive(Default)]
struct Collected {
    records: Vec<SourcedRecord>,
    sources: BTreeMap<String, SourceManifest>,
    warnings: Vec<String>,
    errored: Vec<(String, String)>,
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

fn collect_source_result(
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
    let WindowRecords {
        records,
        repeated,
        copies,
    } = window_records(&fetched, &held)?;
    warn_of_repeats(&spec.id, repeated, copies, &mut collected.warnings);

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
                stream_errors.remove(stream).flatten(),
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
/// as the source holds it ([`crate::source::github::cursor_in_window`]); every other as it is.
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
        .map(|(stream, cursor)| {
            let held = source::github::cursor_in_window(&stream, &cursor, &scheme, exclusion);
            (stream, held)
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

/// The manifest entry of `stream`, whose error the window says as `error`.
fn stream_manifest<'r>(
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

fn write_window(window: &Window, records: &[SourcedRecord], manifest: &Manifest) -> Result<()> {
    let mut jsonl = Vec::new();
    for record in records {
        serde_json::to_writer(&mut jsonl, record)
            .with_context(|| format!("serializing record {}", record.record.pointer))?;
        jsonl.push(b'\n');
    }
    write_replace(&window.dir.join("records.jsonl"), &jsonl)?;
    let manifest = serde_json::to_vec_pretty(manifest).context("serializing fetch manifest")?;
    write_replace(&window.dir.join("manifest.json"), &manifest)?;
    let rendered = render::window(records);
    write_replace(&window.dir.join("rendered.md"), rendered.as_bytes())
}

mod log_only;
mod seed;
mod sources;
#[cfg(test)]
mod tests;
mod window_records;
