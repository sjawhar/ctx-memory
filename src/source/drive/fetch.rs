//! Drive listings: each stream lists the files changed since its cursor, by time, through the
//! Drive MCP server's `search_files`.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde_json::Value;

use crate::record::Record;
use crate::source::{
    cursor_time, emit_stream_with_stop, seen_cursor, slice_end, window_start, FetchRequest,
    Message, ResolveRequest, SeenCursor, Warning, MAX_SLICE_DAYS, PROTOCOL_VERSION,
};

use super::super::content_net::{self, Hit};
use super::api::{Answer, DriveApi};
use super::records::{file_timestamp, record_from_file, required_file_string, Bounds, Place, Read};
use super::DriveConfig;

/// Everything the user can see.
pub(super) const STREAM_DRIVE: &str = "drive";
/// Meet transcripts and notes, which Drive files under the Meet artifacts folder.
pub(super) const STREAM_MEET: &str = "meet";
/// The kind Drive names a folder.
const FOLDER: &str = "application/vnd.google-apps.folder";
/// Drive entries that point at content instead of holding it.
const REFERENCE_MIMES: [&str; 2] = [FOLDER, "application/vnd.google-apps.shortcut"];
/// How long before the time its cursor names a stream lists again. Google's search can name a
/// file some minutes after its modified time, so a listing that asked from that time alone could
/// step over a file changed just before it; the cursor names the revisions the last listing saw
/// in this stretch, and a listing skips them.
pub(super) const OVERLAP: Duration = Duration::hours(1);

fn shared_stream(drive: &str) -> String {
    format!("shared-drive:{drive}")
}

pub(super) fn fetch_streams(config: &DriveConfig) -> Vec<String> {
    let mut streams = Vec::new();
    if config.changes {
        streams.push(STREAM_DRIVE.to_owned());
    }
    if config.meet {
        streams.push(STREAM_MEET.to_owned());
    }
    streams.extend(
        config
            .shared_drives
            .iter()
            .map(|drive| shared_stream(drive)),
    );
    streams
}

pub(super) fn emit_fetch_hello(
    request: &FetchRequest,
    config: &DriveConfig,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: super::OPS.to_vec(),
        verbatim: true,
        streams: fetch_streams(config),
        unlisted: false,
    })
}

pub(super) fn emit_resolve_hello(
    request: &ResolveRequest,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    sink(Message::Hello {
        protocol: PROTOCOL_VERSION,
        scheme: request.source.scheme.clone(),
        ops: super::OPS.to_vec(),
        verbatim: false,
        streams: Vec::new(),
        unlisted: false,
    })
}

/// What every stream of one fetch reads with.
struct Run<'a, C: ?Sized> {
    request: &'a FetchRequest,
    config: &'a DriveConfig,
    api: &'a C,
}

/// One stream's records, warnings, and the cursor that follows them.
#[derive(Default)]
struct Collected {
    records: Vec<Record>,
    /// The revisions of the window this stream stored or withheld, `<id>@<modifiedTime>`
    /// ([`revision`]): a stream read after it leaves them alone.
    handled: BTreeSet<String>,
    warnings: Vec<Warning>,
    cursor: String,
    /// Whether the read stopped before the window end: a listing whose slice ends before the
    /// window does, or a Meet stream that found no folder to read.
    stopped: bool,
    /// The addresses holding a permission on each shared drive this stream asked about, or
    /// `None` when Drive refused to list them: each drive is asked once a stream.
    drive_members: BTreeMap<String, Option<Vec<String>>>,
}

/// The fields of a file Drive's listing gives whose address names someone who takes part in
/// it: its owner and whoever last modified it.
const PEOPLE_FIELDS: [&str; 2] = ["owner", "lastModifyingUserEmail"];

impl Collected {
    /// Reads `file`, whose revision is `revision`, into a record of `stream` and keeps it, with
    /// the warnings reading it raised, unless the content net (`config.net`) withholds it: then
    /// neither is kept, so the window holds nothing of the file, not even a warning naming it,
    /// and the drop is logged by its pointer ([`content_net::withheld`]). Before any text is read,
    /// a file is withheld when its metadata (its title, its description or any other field the
    /// listing gives) names a key or term, or an excluded address takes part in it
    /// ([`Collected::address_hit`]); after, when its text, all of it Drive gives though the
    /// record keeps `max_export_bytes` of it, its downloaded text, or its record names one. A
    /// file that is neither a Google document, a PDF nor a text file of at most
    /// `max_export_bytes`, or whose text Drive refuses to give, is stored as its metadata alone,
    /// which the net checks.
    fn read<C: DriveApi + ?Sized>(
        &mut self,
        run: &Run<'_, C>,
        file: &Value,
        revision: String,
        stream: &str,
        bounds: Bounds,
    ) -> Result<()> {
        let scheme = &run.request.source.scheme;
        let pointer = || {
            format!(
                "{scheme}:{}",
                file.get("id").and_then(Value::as_str).unwrap_or_default()
            )
        };
        let net = &run.config.net;
        let hit = match net.hit_in_value(file) {
            Some(hit) => Some(hit),
            None => self.address_hit(file, run.api, run.config)?,
        };
        if let Some(hit) = hit {
            content_net::withheld(&hit, &pointer());
            self.handled.insert(revision);
            return Ok(());
        }
        let mut warnings = Vec::new();
        let read = record_from_file(
            file,
            stream,
            scheme,
            run.api,
            run.config.max_export_bytes,
            net,
            bounds,
            &mut warnings,
        )?;
        let record = match read {
            Read::Kept(record) => record,
            Read::Withheld(hit) => {
                content_net::withheld(&hit, &pointer());
                self.handled.insert(revision);
                return Ok(());
            }
        };
        if let Some(hit) = net.hit_in_record(&record) {
            content_net::withheld(&hit, &record.pointer);
            self.handled.insert(revision);
            return Ok(());
        }
        if !record.context {
            self.handled.insert(revision);
        }
        self.records.push(*record);
        self.warnings.extend(warnings);
        Ok(())
    }

    /// Why the net withholds `file` by who takes part in it, while it names an address: one is
    /// among the file's [`PEOPLE_FIELDS`]; or among the file's own permissions or, for a
    /// shared-drive file, its drive's members, which Drive is asked for, since a listing gives
    /// neither. [`Hit::PermissionsUnread`] when Drive refuses to list those for a reason that is
    /// the file or drive itself, as it answers a caller who may only view the file: the file is
    /// withheld, since no address could be checked, and a drive's refusal is kept for the
    /// stream's other files.
    ///
    /// # Errors
    ///
    /// Returns an error when the listing fails for any other reason (a spent limit after the
    /// client's retries, a server error, the network, the token), so the stream ends before the
    /// file and its cursor stays, as a failed read ends it.
    fn address_hit<C: DriveApi + ?Sized>(
        &mut self,
        file: &Value,
        api: &C,
        config: &DriveConfig,
    ) -> Result<Option<Hit>> {
        let net = &config.net;
        if !net.has_addresses() {
            return Ok(None);
        }
        let listed = PEOPLE_FIELDS
            .iter()
            .filter_map(|field| file.get(field).and_then(Value::as_str))
            .any(|address| net.is_excluded_address(address));
        if listed {
            return Ok(Some(Hit::Address));
        }
        let id = file.get("id").and_then(Value::as_str).unwrap_or_default();
        let Some(own) = permission_addresses(api, id)? else {
            return Ok(Some(Hit::PermissionsUnread));
        };
        let drive = match file.get("sharedDriveId").and_then(Value::as_str) {
            Some(drive) => {
                if !self.drive_members.contains_key(drive) {
                    let members = permission_addresses(api, drive)?;
                    self.drive_members.insert(drive.to_owned(), members);
                }
                match self.drive_members.get(drive) {
                    Some(Some(members)) => members.as_slice(),
                    _ => return Ok(Some(Hit::PermissionsUnread)),
                }
            }
            None => &[],
        };
        Ok(own
            .iter()
            .chain(drive)
            .any(|address| net.is_excluded_address(address))
            .then_some(Hit::Address))
    }
}

/// The addresses holding a permission on the file or shared drive `id`, or `None` when Drive
/// refused to list them for a reason that is the file or drive itself.
///
/// # Errors
///
/// Returns an error when the listing fails for any other reason.
fn permission_addresses<C: DriveApi + ?Sized>(api: &C, id: &str) -> Result<Option<Vec<String>>> {
    let answer: Answer = api
        .permissions(id)
        .with_context(|| format!("listing the permissions of drive:{id}"))?;
    Ok(answer.ok().map(|listed| {
        listed
            .get("permissions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|permission| permission.get("emailAddress").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }))
}

pub(super) fn fetch_with_api<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let run = Run {
        request,
        config,
        api,
    };
    let mut covered = BTreeSet::new();
    let mut meet = config.meet.then(|| collect_meet(&run, &covered));
    covered.extend(handled(meet.iter()));
    let mut shared = config
        .shared_drives
        .iter()
        .map(|drive| {
            let stream = shared_stream(drive);
            let scope = format!("'{}' in ancestors", quoted(drive));
            let collected = position(request, &stream)
                .and_then(|position| list(&run, &covered, &stream, Some(&scope), &position));
            (stream, collected)
        })
        .collect::<Vec<_>>();
    covered.extend(handled(shared.iter().map(|(_, collected)| collected)));
    let mut user = config.changes.then(|| {
        position(request, STREAM_DRIVE)
            .and_then(|position| list(&run, &covered, STREAM_DRIVE, None, &position))
    });
    keep_in_window_then_newest_revisions(
        meet.iter_mut()
            .chain(shared.iter_mut().map(|(_, collected)| collected))
            .chain(user.iter_mut())
            .filter_map(|collected| collected.as_mut().ok()),
    );
    if let Some(collected) = user {
        emit(STREAM_DRIVE, collected, sink)?;
    }
    if let Some(collected) = meet {
        emit(STREAM_MEET, collected, sink)?;
    }
    for (stream, collected) in shared {
        emit(&stream, collected, sink)?;
    }
    Ok(())
}

/// The revisions the streams that read without error stored or withheld for the window.
fn handled<'a>(
    collections: impl Iterator<Item = &'a Result<Collected>> + 'a,
) -> impl Iterator<Item = String> + 'a {
    collections
        .filter_map(|collected| collected.as_ref().ok())
        .flat_map(|collected| collected.handled.iter().cloned())
}

/// Emits one stream, marked `stopped` when its read stopped before the window end.
fn emit(
    stream: &str,
    collected: Result<Collected>,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let stopped = collected.as_ref().is_ok_and(|read| read.stopped);
    emit_stream_with_stop(
        stream,
        collected.map(|read| (read.warnings, read.records, read.cursor)),
        stopped,
        sink,
    )
}

fn keep_in_window_then_newest_revisions<'a>(collections: impl Iterator<Item = &'a mut Collected>) {
    let mut collections = collections.collect::<Vec<_>>();
    let mut keep = Vec::new();
    {
        let mut latest = BTreeMap::<&str, ((bool, DateTime<Utc>), usize)>::new();
        for record in collections.iter().flat_map(|collected| &collected.records) {
            let index = keep.len();
            keep.push(true);
            let rank = (!record.context, record.ts);
            if let Some((previous_rank, previous)) = latest.get_mut(record.pointer.as_str()) {
                if rank > *previous_rank {
                    if let Some(previous) = keep.get_mut(*previous) {
                        *previous = false;
                    }
                    *previous_rank = rank;
                    *previous = index;
                } else if let Some(current) = keep.last_mut() {
                    *current = false;
                }
            } else {
                latest.insert(&record.pointer, (rank, index));
            }
        }
    }
    let mut keep = keep.into_iter();
    for collected in &mut collections {
        collected.records.retain(|_| keep.next() == Some(true));
    }
}

/// Where a stream stands before it lists.
struct Position<'a> {
    /// The time the stream is stored through.
    through: DateTime<Utc>,
    /// The time its listing asks from: [`OVERLAP`] before `through`, or, for a first fetch,
    /// the start of the backfill window.
    since: DateTime<Utc>,
    /// The revisions the last listing saw in its overlap, which this one skips.
    seen: BTreeSet<&'a str>,
}

/// Reads the cursor of `stream`: a [`SeenCursor`], or any form an earlier build wrote while the
/// stream followed Drive's changes feed (`<token>@<rfc3339>`, `<rfc3339>#<token>`,
/// `<began>/<rfc3339>#<token>`) or listed by time (a bare RFC 3339 time, which a rewind hands a
/// stream too). Each older form names the time the stream was stored through, which it lists
/// from, the overlap before it included, with no revision seen: the files of that hour may be
/// stored once more, and none changed between the old cursor and this fetch is lost.
///
/// # Errors
///
/// Returns an error when the cursor names no time, as a bare changes token an earlier build wrote
/// does: no time tells how far back a listing must reach, and listing the backfill window would
/// step over everything older than it.
fn position<'a>(request: &'a FetchRequest, stream: &str) -> Result<Position<'a>> {
    let Some(cursor) = request.cursors.get(stream) else {
        let through = window_start(None, request.window_end, request.backfill_hours)?;
        return Ok(Position {
            through,
            since: through,
            seen: BTreeSet::new(),
        });
    };
    if let Some(SeenCursor { through, seen }) = SeenCursor::parse(cursor) {
        return Ok(Position {
            through,
            since: through - OVERLAP,
            seen,
        });
    }
    let Some(through) = cursor_time(cursor) else {
        bail!(
            "the cursor {cursor:?} names a Drive changes token and no time through which Drive is stored, and Drive's MCP server follows no changes feed; give the stream a time to list from with an [[ingest.rewind]] entry in ctx.toml, no later than the end of the window that set its cursor (ctx cursor show)"
        );
    };
    Ok(Position {
        through,
        since: through - OVERLAP,
        seen: BTreeSet::new(),
    })
}

/// Lists the Meet folder for the window: every file under the folder `meet_folder` names, in
/// the folder per meeting Meet files each meeting's notes and transcript in, or any deeper. A
/// gap longer than [`MAX_SLICE_DAYS`] is listed a slice at a time, the cursor naming its end.
/// When no folder has that title the stream reads nothing and its cursor stays.
fn collect_meet<C: DriveApi + ?Sized>(
    run: &Run<'_, C>,
    covered: &BTreeSet<String>,
) -> Result<Collected> {
    let position = position(run.request, STREAM_MEET)?;
    let folders = run.api.search(&format!(
        "title = '{}' and mimeType = '{FOLDER}' and trashed = false",
        quoted(&run.config.meet_folder)
    ))?;
    let ids = folders
        .iter()
        .filter(|folder| is_folder(folder))
        .filter_map(|folder| folder.get("id").and_then(Value::as_str))
        .collect::<BTreeSet<_>>();
    if ids.is_empty() {
        // Nothing of this window was read, so the cursor must not move past it: a folder that
        // is missing because Drive answered thinly would otherwise cost the whole window.
        let cursor = run.request.cursors.get(STREAM_MEET).cloned();
        // The folder's title is a configured value, which can name what the deployment
        // excludes, so only the job log carries it.
        return Ok(Collected {
            cursor: cursor.unwrap_or_else(|| seen_cursor(position.through, std::iter::empty())),
            stopped: true,
            warnings: vec![Warning::new(
                "no Drive folder has the title meet_folder sets; no Meet transcripts or notes were fetched, and the cursor is held for the next fetch",
            )
            .with_detail(format!(
                "no Drive folder titled {:?}; no Meet transcripts or notes were fetched, and the cursor is held for the next fetch",
                run.config.meet_folder
            ))],
            ..Collected::default()
        });
    }
    let under = ids
        .iter()
        .map(|id| format!("'{}' in ancestors", quoted(id)))
        .collect::<Vec<_>>();
    let scope = match under.as_slice() {
        [one] => one.clone(),
        _ => format!("({})", under.join(" or ")),
    };
    list(run, covered, STREAM_MEET, Some(&scope), &position)
}

/// Lists the files of `stream` changed since `position`, narrowed by the query term `scope`
/// (a shared drive, or the Meet folders) when there is one, and reads each into a record.
///
/// A listing whose time is more than [`MAX_SLICE_DAYS`] before the window end lists one slice
/// and names its end; any other lists with no upper bound and names the window end. A file
/// changed after the window end is left out of the window, and the next run, which lists from
/// before the window's end, stores it in its own; one dated later than any clock has reached did
/// not change after the window, and is stored now (see [`Place::Skewed`]). A file whose revision
/// the cursor names as seen, or which a stream read before this one stored or withheld for the
/// window (`covered`), is not read again. The cursor names the time listed through and every
/// revision the listing saw from [`OVERLAP`] before it on, read or not, so the next listing,
/// which asks from there, skips them.
fn list<C: DriveApi + ?Sized>(
    run: &Run<'_, C>,
    covered: &BTreeSet<String>,
    stream: &str,
    scope: Option<&str>,
    position: &Position<'_>,
) -> Result<Collected> {
    let window_end = run.request.window_end;
    let end = slice_end(position.through, window_end);
    let sliced = end < window_end;
    let files = one_per_id(
        run.api
            .search(&query(scope, position.since, sliced.then_some(end)))?,
    );
    let bounds = Bounds::read_now(window_end);
    let kept_from = end - OVERLAP;
    let mut collected = Collected::default();
    let mut seen = BTreeSet::new();
    let mut after_window = 0_usize;
    for file in &files {
        if is_reference(file) {
            continue;
        }
        let modified = file_timestamp(file, "modifiedTime")?;
        if bounds.place(modified) == Place::After {
            after_window += 1;
            continue;
        }
        let revision = revision(required_file_string(file, "id")?, modified);
        if !position.seen.contains(revision.as_str()) && !covered.contains(&revision) {
            collected.read(run, file, revision.clone(), stream, bounds)?;
        }
        if modified >= kept_from {
            seen.insert(revision);
        }
    }
    collected.cursor = seen_cursor(end, seen.iter().map(String::as_str));
    let named = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
    if sliced {
        collected.stopped = true;
        let subject = if stream == STREAM_MEET {
            "the Meet folder"
        } else {
            "Drive"
        };
        collected.warnings.push(Warning::new(format!(
            "{subject} is stored through {}, more than {MAX_SLICE_DAYS} days before the window end; this fetch lists it through {} and the next lists on from there",
            named(position.through),
            named(end)
        )));
    }
    if after_window > 0 {
        collected.warnings.push(Warning::new(format!(
            "{after_window} Drive file(s) changed after the window ended; the next fetch lists them in its own window"
        )));
    }
    Ok(collected)
}

/// The query of a listing of what changed after `since`, up to `until` when given, narrowed by
/// `scope` when given.
fn query(scope: Option<&str>, since: DateTime<Utc>, until: Option<DateTime<Utc>>) -> String {
    let time = |time: DateTime<Utc>| time.to_rfc3339_opts(SecondsFormat::Secs, true);
    let scope = scope.map_or_else(String::new, |scope| format!("{scope} and "));
    let until = until.map_or_else(String::new, |until| {
        format!(" and modifiedTime <= '{}'", time(until))
    });
    format!(
        "{scope}modifiedTime > '{}'{until} and trashed = false",
        time(since)
    )
}

/// The files of a listing, one per id, in the order Google listed them: Google may name a file
/// on more than one page, at a later modified time when it changed while the listing paged on,
/// and the latest is kept.
fn one_per_id(files: Vec<Value>) -> Vec<Value> {
    let mut kept: Vec<Value> = Vec::with_capacity(files.len());
    let mut places = BTreeMap::<String, usize>::new();
    for file in files {
        let Some(id) = file.get("id").and_then(Value::as_str) else {
            kept.push(file);
            continue;
        };
        if let Some(earlier) = places.get(id).and_then(|place| kept.get_mut(*place)) {
            if file_timestamp(&file, "modifiedTime").ok()
                > file_timestamp(earlier, "modifiedTime").ok()
            {
                *earlier = file;
            }
            continue;
        }
        places.insert(id.to_owned(), kept.len());
        kept.push(file);
    }
    kept
}

/// A file's revision as a cursor names it: `<id>@<modifiedTime>`, the time written one way
/// whatever fraction of a second Google gave.
fn revision(id: &str, modified: DateTime<Utc>) -> String {
    format!(
        "{id}@{}",
        modified.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    )
}

/// A folder or a shortcut points at content rather than holding it.
fn is_reference(file: &Value) -> bool {
    file.get("mimeType")
        .and_then(Value::as_str)
        .is_some_and(|mime| REFERENCE_MIMES.contains(&mime))
}

fn is_folder(file: &Value) -> bool {
    file.get("mimeType").and_then(Value::as_str) == Some(FOLDER)
}

/// Quotes one value inside a Drive query string.
fn quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}
