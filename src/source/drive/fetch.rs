//! Drive feed and backfill fetching.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context as _, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::Value;

use crate::record::Record;
use crate::source::{
    emit_stream_with_stop, slice_cursor, slice_end, token_cursor, window_start, FetchRequest,
    Message, ResolveRequest, SliceCursor, TokenCursor, Warning, MAX_SLICE_DAYS, PROTOCOL_VERSION,
};

use super::super::content_net::{self, Hit};
use super::api::{Corpus, DriveApi, Permissions};
use super::records::{file_timestamp, record_from_file, required_file_string, Bounds, Place, Read};
use super::DriveConfig;

/// Everything the user can see, through the Drive changes feed.
pub(super) const STREAM_CHANGES: &str = "drive";
/// Meet transcripts and notes, which Drive files under the Meet artifacts folder.
pub(super) const STREAM_MEET: &str = "meet";
/// Drive entries that point at content instead of holding it.
const REFERENCE_MIMES: [&str; 2] = [
    "application/vnd.google-apps.folder",
    "application/vnd.google-apps.shortcut",
];
/// The most changed files one run reads from the changes feed. A longer feed is read over
/// several runs, a page at a time: the cursor names the page the next run starts at.
pub(super) const MAX_CHANGED_FILES: usize = 500;

fn shared_stream(drive: &str) -> String {
    format!("shared-drive:{drive}")
}

pub(super) fn fetch_streams(config: &DriveConfig) -> Vec<String> {
    let mut streams = Vec::new();
    if config.changes {
        streams.push(STREAM_CHANGES.to_owned());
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

/// One stream's records, warnings, and the cursor that follows them.
#[derive(Default)]
struct Collected {
    records: Vec<Record>,
    withheld_revisions: BTreeSet<(String, String)>,
    warnings: Vec<Warning>,
    cursor: String,
    /// Whether the read stopped before the window end: the changes feed at
    /// `MAX_CHANGED_FILES`, a listing whose slice ends before the window does, or a Meet stream
    /// that found no folder to read.
    stopped: bool,
    /// The addresses holding a permission on each shared drive this stream asked about, or
    /// `None` when Drive refused to list them: each drive is asked once a stream.
    drive_members: BTreeMap<String, Option<Vec<String>>>,
}

/// The fields of a file whose `emailAddress` names someone who takes part in it: its owners,
/// whoever last modified it, whoever shared it with the caller, and its permissions.
const PEOPLE_FIELDS: [&str; 4] = ["owners", "lastModifyingUser", "sharingUser", "permissions"];

impl Collected {
    fn handled_in_window_revisions(&self) -> impl Iterator<Item = (&str, &str)> {
        self.records
            .iter()
            .filter(|record| !record.context)
            .filter_map(|record| {
                let (_, id) = record.pointer.split_once(':')?;
                Some((id, record.raw.get("modifiedTime")?.as_str()?))
            })
            .chain(
                self.withheld_revisions
                    .iter()
                    .map(|(id, modified)| (id.as_str(), modified.as_str())),
            )
    }

    /// Reads `file` into a record of `stream` and keeps it, with the warnings reading it raised,
    /// unless the content net (`config.net`) withholds it: then neither is kept, so the window
    /// holds nothing of the file, not even a warning naming it, and the drop is logged by its
    /// pointer ([`content_net::withheld`]). Before anything is exported or downloaded, a file is
    /// withheld when its metadata (its name, its description or any other field the listing
    /// gives) names a key or term, or an excluded address takes part in it
    /// ([`Collected::address_hit`]); after, when its export, read up to Drive's own export limit
    /// though the record keeps `max_export_bytes` of it, its downloaded text, or its record names
    /// one. A file that is neither a Google document nor a text file of at most
    /// `max_export_bytes`, or whose export or download Drive refuses, is stored as its metadata
    /// alone, which the net checks.
    fn read<C: DriveApi + ?Sized>(
        &mut self,
        file: &Value,
        stream: &str,
        request: &FetchRequest,
        api: &C,
        config: &DriveConfig,
        bounds: Bounds,
    ) -> Result<()> {
        let pointer = || {
            format!(
                "{}:{}",
                request.source.scheme,
                file.get("id").and_then(Value::as_str).unwrap_or_default()
            )
        };
        let net = &config.net;
        let hit = match net.hit_in_value(file) {
            Some(hit) => Some(hit),
            None => self.address_hit(file, api, config)?,
        };
        if let Some(hit) = hit {
            self.withhold(file, bounds, &hit, &pointer());
            return Ok(());
        }
        let mut warnings = Vec::new();
        let read = record_from_file(
            file,
            stream,
            &request.source.scheme,
            api,
            config.max_export_bytes,
            net,
            bounds,
            &mut warnings,
        )?;
        let record = match read {
            Read::Kept(record) => record,
            Read::Withheld(hit) => {
                self.withhold(file, bounds, &hit, &pointer());
                return Ok(());
            }
        };
        if let Some(hit) = net.hit_in_record(&record) {
            self.withhold(file, bounds, &hit, &record.pointer);
            return Ok(());
        }
        self.records.push(*record);
        self.warnings.extend(warnings);
        Ok(())
    }

    fn withhold(&mut self, file: &Value, bounds: Bounds, hit: &Hit, pointer: &str) {
        content_net::withheld(hit, pointer);
        if let Some((id, modified)) = file
            .get("id")
            .and_then(Value::as_str)
            .zip(file.get("modifiedTime").and_then(Value::as_str))
        {
            if file_timestamp(file, "modifiedTime")
                .is_ok_and(|modified| bounds.place(modified) != Place::After)
            {
                self.withheld_revisions
                    .insert((id.to_owned(), modified.to_owned()));
            }
        }
    }

    /// Why the net withholds `file` by who takes part in it, while it names an address: one is
    /// among the file's [`PEOPLE_FIELDS`]; or, when the listing gives no `permissions`, as Drive
    /// lists a shared-drive file or one the caller may only view, among the file's own
    /// permissions or, for a shared-drive file, its drive's members, which Drive is asked for.
    /// [`Hit::PermissionsUnread`] when Drive refuses to list those for a reason that is the file
    /// or drive itself, as it answers a caller who may only view the file: the file is withheld,
    /// since no address could be checked, and a drive's refusal is kept for the stream's other
    /// files.
    ///
    /// # Errors
    ///
    /// Returns an error when the listing fails for any other reason (a spent limit after the
    /// client's retries, a server error, the network, the token), so the stream ends before the
    /// file and its cursor stays, as a failed export ends it.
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
            .filter_map(|field| file.get(field))
            .flat_map(|people| match people {
                Value::Array(people) => people.as_slice(),
                person => std::slice::from_ref(person),
            })
            .filter_map(|person| person.get("emailAddress").and_then(Value::as_str))
            .any(|address| net.is_excluded_address(address));
        if listed {
            return Ok(Some(Hit::Address));
        }
        if file.get("permissions").is_some() {
            return Ok(None);
        }
        let id = file.get("id").and_then(Value::as_str).unwrap_or_default();
        let Some(own) = permission_addresses(api, id)? else {
            return Ok(Some(Hit::PermissionsUnread));
        };
        let drive = match file.get("driveId").and_then(Value::as_str) {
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
    let listed = api
        .permissions(id)
        .with_context(|| format!("listing the permissions of drive:{id}"))?;
    Ok(match listed {
        Permissions::Listed(permissions) => Some(
            permissions
                .iter()
                .filter_map(|permission| permission.get("emailAddress").and_then(Value::as_str))
                .map(str::to_owned)
                .collect(),
        ),
        Permissions::Refused => None,
    })
}

pub(super) fn fetch_with_api<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
    sink: &mut dyn FnMut(Message) -> Result<()>,
) -> Result<()> {
    let mut meet = config.meet.then(|| collect_meet(request, config, api));
    let mut covered = meet
        .iter()
        .filter_map(|collected| collected.as_ref().ok())
        .flat_map(Collected::handled_in_window_revisions)
        .collect::<BTreeSet<_>>();
    let mut shared = config
        .shared_drives
        .iter()
        .map(|drive| {
            let feed = Feed::shared(drive);
            let collected = collect_changes(request, config, api, &covered, &feed);
            (feed, collected)
        })
        .collect::<Vec<_>>();
    covered.extend(
        shared
            .iter()
            .filter_map(|(_, collected)| collected.as_ref().ok())
            .flat_map(Collected::handled_in_window_revisions),
    );
    let mut user = config
        .changes
        .then(|| collect_changes(request, config, api, &covered, &Feed::user()));
    keep_in_window_then_newest_revisions(
        meet.iter_mut()
            .chain(shared.iter_mut().map(|(_, collected)| collected))
            .chain(user.iter_mut())
            .filter_map(|collected| collected.as_mut().ok()),
    );
    if let Some(collected) = user {
        emit(STREAM_CHANGES, collected, sink)?;
    }
    if let Some(collected) = meet {
        emit(STREAM_MEET, collected, sink)?;
    }
    for (feed, collected) in shared {
        emit(&feed.stream, collected, sink)?;
    }
    Ok(())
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

struct Feed<'a> {
    corpus: Corpus<'a>,
    stream: Cow<'a, str>,
}

impl<'a> Feed<'a> {
    const fn user() -> Self {
        Self {
            corpus: Corpus::User,
            stream: Cow::Borrowed(STREAM_CHANGES),
        }
    }

    fn shared(drive: &'a str) -> Self {
        Self {
            corpus: Corpus::Drive(drive),
            stream: Cow::Owned(shared_stream(drive)),
        }
    }
}

fn is_covered(file: &Value, covered: &BTreeSet<(&str, &str)>) -> bool {
    file.get("id")
        .and_then(Value::as_str)
        .zip(file.get("modifiedTime").and_then(Value::as_str))
        .is_some_and(|revision| covered.contains(&revision))
}

fn collect_changes<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
    covered: &BTreeSet<(&str, &str)>,
    feed: &Feed<'_>,
) -> Result<Collected> {
    let Some(cursor) = request.cursors.get(&*feed.stream).map(String::as_str) else {
        let start = window_start(None, request.window_end, request.backfill_hours)?;
        return list_changes(request, config, api, covered, feed, start, None);
    };
    if let Some(slice) = SliceCursor::parse(cursor) {
        return list_changes(
            request,
            config,
            api,
            covered,
            feed,
            slice.through,
            Some(slice.token),
        );
    }
    let (token, stored_through) = match TokenCursor::parse(cursor) {
        // A bare time, which an earlier build wrote, carries no token yet.
        TokenCursor::Time(time) => {
            return list_changes(request, config, api, covered, feed, time, None);
        }
        TokenCursor::Token {
            token,
            stored_through,
        } => (token, stored_through),
    };
    if let Some(collected) =
        follow_changes(request, config, api, covered, feed, token, stored_through)?
    {
        return Ok(collected);
    }
    // Drive refused the token, so the feed it opened is gone. Only the time the cursor carries
    // says how far back a listing must reach; without it a listing of the backfill window would
    // step over everything older than it.
    let Some(stored_through) = stored_through else {
        bail!(
            "Drive refused changes token {token}, and the cursor names no time through which Drive is stored; give the stream a time to list from with an [[ingest.rewind]] entry in ctx.toml, no later than the end of the window that set its cursor (ctx cursor show)"
        );
    };
    let mut collected = list_changes(request, config, api, covered, feed, stored_through, None)?;
    collected.warnings.insert(
        0,
        Warning::new(format!(
            "Drive refused changes token {token}; listing from {} again under a new token",
            stored_through.to_rfc3339_opts(SecondsFormat::Secs, true)
        )),
    );
    Ok(collected)
}

/// Follows the changes feed from `token` a page at a time, stopping after the page that brings
/// the files it read to `MAX_CHANGED_FILES`; the cursor names the page the next run starts at.
/// `None` when Drive refuses `token` itself.
///
/// A file the feed names after the window end is left for the next run: the cursor names the
/// page that holds it, so that page is read again then and every page before it is not. A file
/// dated later than any clock has reached is not such a file, and is stored now (see
/// [`Place::Skewed`]). A run that stops inside the feed keeps the time the cursor carried; one
/// that reads to its end stores Drive through the window's end.
fn follow_changes<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
    covered: &BTreeSet<(&str, &str)>,
    feed: &Feed<'_>,
    token: &str,
    stored_through: Option<DateTime<Utc>>,
) -> Result<Option<Collected>> {
    let resume_at = |page_token: &str| {
        stored_through.map_or_else(
            || page_token.to_owned(),
            |stored| token_cursor(page_token, stored),
        )
    };
    let mut collected = Collected::default();
    let mut page_token = token.to_owned();
    let mut read = 0_usize;
    loop {
        let Some(page) = api.changes(feed.corpus, &page_token)? else {
            if page_token == token {
                return Ok(None);
            }
            bail!("Drive refused page token {page_token:?}, which its own changes feed named");
        };
        let bounds = Bounds::read_now(request.window_end);
        let mut held = 0_usize;
        for file in &page.files {
            if is_reference(file) {
                continue;
            }
            if bounds.place(file_timestamp(file, "modifiedTime")?) == Place::After {
                held += 1;
                continue;
            }
            if is_covered(file, covered) {
                continue;
            }
            collected.read(file, &feed.stream, request, api, config, bounds)?;
            read += 1;
        }
        if held > 0 {
            collected.warnings.push(Warning::new(format!(
                "{held} Drive file(s) changed after the window ended; the cursor is held at their page for the next fetch"
            )));
            collected.cursor = resume_at(&page_token);
            return Ok(Some(collected));
        }
        if !page.more {
            collected.cursor = token_cursor(&page.next_page_token, request.window_end);
            return Ok(Some(collected));
        }
        if page.next_page_token == page_token {
            bail!("the Drive changes feed repeated page token {page_token:?}");
        }
        page_token = page.next_page_token;
        if read >= MAX_CHANGED_FILES {
            collected.warnings.push(Warning::new(format!(
                "more than {MAX_CHANGED_FILES} Drive files changed since the last fetch; the next fetch reads on from where this one stopped"
            )));
            collected.cursor = resume_at(&page_token);
            collected.stopped = true;
            return Ok(Some(collected));
        }
    }
}

/// Lists the files changed since `start`, a slice at a time when the window end is more than
/// [`MAX_SLICE_DAYS`] away: such a run lists one slice and names its end.
///
/// The changes token the stream follows afterwards is taken before the first slice is listed
/// (`carried` is that token, once a run has), carried in the cursor across the slices, and named
/// by the run whose slice reaches the window end. Its feed then names a file changed during the
/// catch-up whose modified time is behind the slices — uploaded or shared with an old time —
/// which no slice lists.
///
/// The run whose slice reaches the window end lists with no upper bound: a token taken by that
/// run opens a feed that never names a file changed between the window's end and that read.
/// The window must not carry such a file, so the run leaves it out and names the window's end,
/// still carrying the token, as Gmail does; the next run lists from there and names the token
/// once no file follows the window. A file dated later than any clock has reached did not change
/// after the window, and is stored now (see [`Place::Skewed`]).
fn list_changes<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
    covered: &BTreeSet<(&str, &str)>,
    feed: &Feed<'_>,
    start: DateTime<Utc>,
    carried: Option<&str>,
) -> Result<Collected> {
    let end = slice_end(start, request.window_end);
    let token = match carried {
        Some(carried) => carried.to_owned(),
        None => api.start_page_token(feed.corpus)?,
    };
    let mut collected = Collected::default();
    let files = if end < request.window_end {
        collected.warnings.push(Warning::new(format!(
            "Drive is stored through {}, more than {MAX_SLICE_DAYS} days before the window end; this fetch lists it through {} and the next lists on from there",
            start.to_rfc3339_opts(SecondsFormat::Secs, true),
            end.to_rfc3339_opts(SecondsFormat::Secs, true)
        )));
        collected.cursor = slice_cursor(None, end, &token);
        collected.stopped = true;
        api.files(feed.corpus, &window_query(start, end))?
    } else {
        collected.cursor = token_cursor(&token, request.window_end);
        api.files(feed.corpus, &since_query(start))?
    };
    let bounds = Bounds::read_now(request.window_end);
    let mut after_window = 0_usize;
    for file in &files {
        if is_reference(file) {
            continue;
        }
        // Only the listing with no upper bound names such a file.
        if bounds.place(file_timestamp(file, "modifiedTime")?) == Place::After {
            after_window += 1;
            continue;
        }
        if is_covered(file, covered) {
            continue;
        }
        collected.read(file, &feed.stream, request, api, config, bounds)?;
    }
    if after_window > 0 {
        collected.warnings.push(Warning::new(format!(
            "{after_window} Drive file(s) changed after the window ended; the cursor names the window end, carrying the changes token, and the next fetch lists from there"
        )));
        collected.cursor = slice_cursor(None, request.window_end, &token);
    }
    Ok(collected)
}

/// Lists the Meet folder for the window: its own files, and each meeting folder it holds. A
/// gap longer than [`MAX_SLICE_DAYS`] is listed a slice at a time, the cursor naming its end.
///
/// Meet files one folder per meeting, so the notes and the transcript of a meeting are one
/// level below the folder the configuration names.
fn collect_meet<C: DriveApi + ?Sized>(
    request: &FetchRequest,
    config: &DriveConfig,
    api: &C,
) -> Result<Collected> {
    let start = window_start(
        request.cursors.get(STREAM_MEET).map(String::as_str),
        request.window_end,
        request.backfill_hours,
    )?;
    let end = slice_end(start, request.window_end);
    let mut collected = Collected {
        cursor: end.to_rfc3339_opts(SecondsFormat::Secs, true),
        ..Collected::default()
    };
    let folders = api.files(
        Corpus::User,
        &format!(
            "name = '{}' and mimeType = 'application/vnd.google-apps.folder' and trashed = false",
            quoted(&config.meet_folder)
        ),
    )?;
    if folders.is_empty() {
        // Nothing of this window was read, so the cursor must not move past it: a folder that
        // is missing because Drive answered thinly would otherwise cost the whole window.
        collected.cursor = request
            .cursors
            .get(STREAM_MEET)
            .cloned()
            .unwrap_or_else(|| start.to_rfc3339_opts(SecondsFormat::Secs, true));
        collected.stopped = true;
        // The folder's name is a configured value, which can name what the deployment
        // excludes, so only the job log carries it.
        collected.warnings.push(
            Warning::new(
                "no Drive folder has the name meet_folder sets; no Meet transcripts or notes were fetched, and the cursor is held for the next fetch",
            )
            .with_detail(format!(
                "no Drive folder named {:?}; no Meet transcripts or notes were fetched, and the cursor is held for the next fetch",
                config.meet_folder
            )),
        );
        return Ok(collected);
    }
    for folder in &folders {
        let id = required_file_string(folder, "id")?;
        let entries = api.files(
            Corpus::User,
            &format!(
                "'{}' in parents and {}",
                quoted(id),
                window_query(start, end)
            ),
        )?;
        let bounds = Bounds::read_now(request.window_end);
        for entry in &entries {
            if is_folder(entry) {
                collect_meeting_folder(entry, api, config, request, &mut collected)?;
            } else if !is_reference(entry) {
                collected.read(entry, STREAM_MEET, request, api, config, bounds)?;
            }
        }
    }
    if end < request.window_end {
        collected.stopped = true;
        collected.warnings.push(Warning::new(format!(
            "the Meet folder is stored through {}, more than {MAX_SLICE_DAYS} days before the window end; this fetch lists it through {} and the next lists on from there",
            start.to_rfc3339_opts(SecondsFormat::Secs, true),
            collected.cursor
        )));
    }
    Ok(collected)
}

/// Reads every artifact of one meeting's folder, whatever its own timestamp is.
fn collect_meeting_folder<C: DriveApi + ?Sized>(
    folder: &Value,
    api: &C,
    config: &DriveConfig,
    request: &FetchRequest,
    collected: &mut Collected,
) -> Result<()> {
    let id = required_file_string(folder, "id")?;
    let files = api.files(
        Corpus::User,
        &format!("'{}' in parents and trashed = false", quoted(id)),
    )?;
    let bounds = Bounds::read_now(request.window_end);
    for file in &files {
        if is_reference(file) {
            continue;
        }
        collected.read(file, STREAM_MEET, request, api, config, bounds)?;
    }
    Ok(())
}

/// A folder or a shortcut points at content rather than holding it.
fn is_reference(file: &Value) -> bool {
    file.get("mimeType")
        .and_then(Value::as_str)
        .is_some_and(|mime| REFERENCE_MIMES.contains(&mime))
}

fn is_folder(file: &Value) -> bool {
    file.get("mimeType").and_then(Value::as_str) == Some("application/vnd.google-apps.folder")
}

/// Quotes one value inside a Drive query string.
fn quoted(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

fn window_query(start: DateTime<Utc>, end: DateTime<Utc>) -> String {
    format!(
        "modifiedTime > '{}' and modifiedTime <= '{}' and trashed = false",
        start.to_rfc3339_opts(SecondsFormat::Secs, true),
        end.to_rfc3339_opts(SecondsFormat::Secs, true)
    )
}

/// Everything changed since `start`, with no upper bound.
fn since_query(start: DateTime<Utc>) -> String {
    format!(
        "modifiedTime > '{}' and trashed = false",
        start.to_rfc3339_opts(SecondsFormat::Secs, true)
    )
}
