//! The write endpoints: the server is the only writer of records.
//!
//! One writer lock covers the whole sequence, so two callers cannot interleave. Every write
//! is pulled onto the newest `main`, checked the way `ctx sweep` and `ctx cite verify` check
//! it, committed under the caller's own name, and pushed. A push that loses a race with a
//! merge is rebased once and checked again before it is pushed a second time. A batch is one
//! write: its records are checked together and land in one commit, or none of them does.

use std::borrow::Cow;
use std::sync::Arc;

use anyhow::Result;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::de::DeserializeOwned;

use super::command;
use super::identity::Caller;
use super::request_log::Note;
use super::{dropped, Deadline, Listener, Shared};
use crate::context::Context;
use crate::marker;
use crate::protocol::{
    ChangeRequest, Committed, DeleteFile, DeleteRequest, Finding, MarkerRequest, MarkerResponse,
    PageRequest, PageResponse, PutBatchRequest, PutRequest, RecordFile, Refused, StampedChange,
    ThreadStamp, CHANGE_ROUTE, DELETE_ROUTE, MARKER_ROUTE, PAGED_SINCE, PAGE_ROUTE,
    PUT_BATCH_ROUTE, PUT_ROUTE, VERSION_HEADER,
};
use crate::redact::credentials_in;

use self::response::{
    bad_request, deferred, failed, fetch_stopped, log_failure, not_written, remote_failed, stale,
    too_old, unauthorized, unheld,
};
use self::stamp::{Checked, Contradicted, Covers, Stamped};
use self::transaction::{apply, ApplyError};

mod noop;
mod response;
mod stamp;
mod transaction;
// The server's findings cache names the structure a write is checked against.
pub(super) mod validation;

/// What one write did.
enum Applied {
    Committed(Committed),
    /// A change sent again after it landed: it commits nothing, since each record it changes
    /// already holds what this very write, sent before, wrote. Its answer is a commit's.
    Resent(Committed),
    /// A stamped change committed, and the server wrote its thread's ledger entry.
    Stamped(Committed, crate::ledger::Entry),
    Refused(Vec<Finding>),
    Conflict(String),
    /// Each of these records the write guards changed since its writer read it.
    Stale(Vec<String>),
    /// This copy may not write: another copy holds the write lease.
    Unheld(Unheld),
    /// The request's deadline passed while it waited for the tree, so it did nothing.
    Expired,
}

/// What one change under the write lease did — the marker moved, a page or a thread's ledger
/// entry was written — and this is the answer.
enum Moved {
    Done(Response),
    /// This copy may not write: another copy holds the write lease.
    Unheld(Unheld),
    /// The request's deadline passed while it waited for the tree, so it did nothing.
    Expired,
}

/// Why a write found it may not take the write lease, before it changed anything.
struct Unheld {
    why: String,
    /// The seconds a caller waits before it asks again, when this is a rollout's handover
    /// ([`Shared::deferral`]); `None` when it is a write that failed.
    pause: Option<u64>,
}

impl Unheld {
    fn of(shared: &Shared, error: &anyhow::Error) -> Self {
        Self {
            why: format!("{error:#}"),
            pause: shared.deferral(error),
        }
    }
}

/// The answer to a write that may not take the write lease: deferred during a rollout's
/// handover, failed otherwise.
fn refuse(shared: &Shared, route: &str, refusal: &Unheld) -> Response {
    match refusal.pause {
        Some(pause) => deferred(shared, route, &refusal.why, pause),
        None => unheld(shared, route, &refusal.why),
    }
}

/// What the caller asked to change.
enum Change {
    /// Write each record whole, in one commit: one record, or a batch whose links are checked
    /// against the tree with every record of the batch in it.
    Put(Vec<RecordFile>),
    Delete {
        path: String,
    },
    /// Delete records and write records, in one commit, checked against the tree they leave:
    /// a record a page links goes together with the page's put that takes the link out. A
    /// stamped change writes its thread's ledger entry once it is committed.
    Together {
        deletes: Vec<DeleteFile>,
        puts: Vec<RecordFile>,
        thread: Option<Stamped>,
    },
}

/// One file a change names, as its caller wrote it.
struct Named<'change> {
    /// The path as the caller wrote it, not yet made a record path.
    path: &'change str,
    /// The whole text a put writes there, or `None` for a delete.
    content: Option<&'change str>,
    /// The hash its writer expects the file to hold, or `None` when the write guards nothing.
    expect: Option<&'change str>,
}

impl Change {
    /// Each file the change names, in the order the caller named them.
    fn files(&self) -> Vec<Named<'_>> {
        fn put(record: &RecordFile) -> Named<'_> {
            Named {
                path: &record.path,
                content: Some(&record.content),
                expect: record.expect_sha256.as_deref(),
            }
        }
        match self {
            Self::Put(records) => records.iter().map(put).collect(),
            Self::Delete { path } => vec![Named {
                path,
                content: None,
                expect: None,
            }],
            Self::Together { deletes, puts, .. } => deletes
                .iter()
                .map(|delete| Named {
                    path: &delete.path,
                    content: None,
                    expect: Some(&delete.expect_sha256),
                })
                .chain(puts.iter().map(put))
                .collect(),
        }
    }

    const fn verb(&self) -> &'static str {
        match self {
            Self::Put(_) => "put",
            Self::Delete { .. } => "delete",
            Self::Together { .. } => "change",
        }
    }

    /// The thread stamp a change carries, if any.
    const fn stamp(&self) -> Option<&Stamped> {
        match self {
            Self::Together {
                thread: Some(stamped),
                ..
            } => Some(stamped),
            Self::Put(_) | Self::Delete { .. } | Self::Together { .. } => None,
        }
    }
}

/// One file a write changes: its record path, as [`record_path`](crate::tree::record_path)
/// made it, the whole text a put writes there, or `None` for a delete, and the
/// [`sha256_hex`](crate::protocol::sha256_hex) or [`ABSENT`](crate::protocol::ABSENT) its
/// writer expects it to hold now, or `None` when the write guards nothing.
#[derive(Clone)]
struct Edit<'change> {
    path: String,
    content: Option<Cow<'change, str>>,
    expect: Option<&'change str>,
    kept: Vec<&'static str>,
}

/// Answers `POST /v1/records/put`.
pub async fn put(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (caller, request, deadline) =
        match admit::<PutRequest>(&listener, PUT_ROUTE, &headers, &body, &note).await {
            Ok(admitted) => admitted,
            Err(refused) => return *refused,
        };
    note.path(&request.path);
    let change = Change::Put(vec![RecordFile {
        path: request.path,
        content: request.content,
        expect_sha256: request.expect_sha256,
    }]);
    write(
        listener,
        caller,
        PUT_ROUTE,
        change,
        request.session,
        deadline,
        &note,
    )
    .await
}

/// Answers `POST /v1/records/put-batch`: several records in one commit, or none of them.
pub async fn put_batch(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (caller, request, deadline) =
        match admit::<PutBatchRequest>(&listener, PUT_BATCH_ROUTE, &headers, &body, &note).await {
            Ok(admitted) => admitted,
            Err(refused) => return *refused,
        };
    note.paths(request.records.iter().map(|record| record.path.as_str()));
    let change = Change::Put(request.records);
    write(
        listener,
        caller,
        PUT_BATCH_ROUTE,
        change,
        request.session,
        deadline,
        &note,
    )
    .await
}

/// Answers `POST /v1/records/delete`.
pub async fn delete(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (caller, request, deadline) =
        match admit::<DeleteRequest>(&listener, DELETE_ROUTE, &headers, &body, &note).await {
            Ok(admitted) => admitted,
            Err(refused) => return *refused,
        };
    note.path(&request.path);
    let change = Change::Delete { path: request.path };
    write(
        listener,
        caller,
        DELETE_ROUTE,
        change,
        request.session,
        deadline,
        &note,
    )
    .await
}

/// Answers `POST /v1/records/change`: records deleted and records put in one commit, or none of
/// them. Each delete names the hash of the record its writer read.
///
/// A change stamped with its thread writes the thread's ledger entry: after the commit for one
/// that puts or deletes, and at once, under the write lease, for one with no puts. A stamp that
/// cannot be an entry is the caller's error and writes nothing.
pub async fn change(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let (caller, request, deadline) =
        match admit::<ChangeRequest>(&listener, CHANGE_ROUTE, &headers, &body, &note).await {
            Ok(admitted) => admitted,
            Err(refused) => return *refused,
        };
    note.paths(
        request
            .deletes
            .iter()
            .map(|delete| delete.path.as_str())
            .chain(request.puts.iter().map(|record| record.path.as_str())),
    );
    let files = request.deletes.len() + request.puts.len();
    let thread = match request.thread.map(|stamp| stamp::checked(stamp, files)) {
        None => None,
        Some(Err(why)) => return bad_request(&listener.shared, CHANGE_ROUTE, &why),
        Some(Ok(Checked::Written(stamped))) => Some(stamped),
        Some(Ok(Checked::Recorded(stamp, covers))) => {
            return write_outcome(
                &listener,
                caller,
                stamp,
                covers,
                request.session,
                deadline,
                &note,
            )
            .await
        }
    };
    let change = Change::Together {
        deletes: request.deletes,
        puts: request.puts,
        thread,
    };
    write(
        listener,
        caller,
        CHANGE_ROUTE,
        change,
        request.session,
        deadline,
        &note,
    )
    .await
}

/// Writes the ledger entry of a stamped change with no puts, under the write lease, once the
/// store agrees with it ([`stamp::write_outcome`]): nothing is committed.
async fn write_outcome(
    listener: &Listener,
    caller: Caller,
    stamp: ThreadStamp,
    covers: Covers,
    session: Option<String>,
    deadline: Option<Deadline>,
    note: &Note,
) -> Response {
    let shared = &listener.shared;
    let findings = match stamp::credential_findings(&stamp, "the thread stamp") {
        Ok(findings) => findings,
        Err(error) => return failed(shared, CHANGE_ROUTE, &format!("{error:#}")),
    };
    if !findings.is_empty() {
        return refused(shared, CHANGE_ROUTE, findings, note);
    }
    let answering = Arc::clone(shared);
    under_lease(
        shared,
        caller,
        CHANGE_ROUTE,
        session,
        deadline,
        move |context, by| {
            let written =
                stamp::write_outcome(context, stamp, covers, by, || answering.hold_lease())?;
            Ok(match written {
                Ok(ledger) => (
                    StatusCode::OK,
                    Json(StampedChange {
                        commit: None,
                        changes: Vec::new(),
                        ledger,
                    }),
                )
                    .into_response(),
                Err(Contradicted::Caller(why)) => bad_request(&answering, CHANGE_ROUTE, &why),
                Err(Contradicted::Stale(why)) => {
                    not_written(&answering, CHANGE_ROUTE, StatusCode::CONFLICT, &why)
                }
                Err(Contradicted::Unheld(why)) => unheld(&answering, CHANGE_ROUTE, &why),
            })
        },
    )
    .await
}

/// The answer to a write its checks refused, with the refusal codes `note` carries to the request
/// log and its `write failed:` line. A finding quotes what a check said, which can name the
/// server's own files, so those are named by their placeholders.
fn refused(shared: &Shared, route: &str, findings: Vec<Finding>, note: &Note) -> Response {
    let kinds: Vec<&str> = findings
        .iter()
        .map(|finding| finding.kind.as_str())
        .collect();
    note.refused(kinds.iter().copied());
    log_failure(
        route,
        StatusCode::UNPROCESSABLE_ENTITY,
        &format!("refused: {}", kinds.join(", ")),
    );
    let findings: Vec<Finding> = findings
        .into_iter()
        .map(|finding| Finding {
            path: shared.hide_paths(&finding.path),
            detail: shared.hide_paths(&finding.detail),
            kind: finding.kind,
        })
        .collect();
    (StatusCode::UNPROCESSABLE_ENTITY, Json(Refused { findings })).into_response()
}

/// Answers `POST /v1/marker/advance`.
///
/// The marker is on the share every copy reads, and only the holder of the write lease moves
/// it. The lease is checked once the tree is this request's: a write can hold the tree for as
/// long as git takes, and a check made before that wait could be stale by the time the marker
/// moves. A window the caller names wrongly is answered 400; a marker the server cannot read
/// or write is its own trouble, answered 500.
///
/// A client older than paging ([`PAGED_SINCE`]) means by a move past a window to pass all of
/// it. Such a move past a window with pages left is answered `409` rather than refused as the
/// caller's mistake ([`too_old`]); every other move means what it did, and answers it as before.
pub async fn marker_advance(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match admit_speaking::<MarkerRequest>(&listener, MARKER_ROUTE, &headers, &body, &note, 0).await
    {
        Ok((caller, client, MarkerRequest { session, window }, deadline)) => {
            let shared = Arc::clone(&listener.shared);
            under_lease(
                &listener.shared,
                caller,
                MARKER_ROUTE,
                session,
                deadline,
                move |context, by| match marker::advance(context, &window, by) {
                    Ok(marker) => {
                        Ok((StatusCode::OK, Json(MarkerResponse { marker })).into_response())
                    }
                    Err(error) if client < PAGED_SINCE && passes_pages_left(&error) => Ok(too_old(
                        &shared,
                        MARKER_ROUTE,
                        client,
                        "a move of the marker past a window with pages left",
                        PAGED_SINCE,
                    )),
                    Err(error) => Err(error),
                },
            )
            .await
        }
        Err(refused) => *refused,
    }
}

/// Whether `error` refused a move of the marker past a window with pages left.
fn passes_pages_left(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<marker::Refused>()
        .is_some_and(marker::Refused::pages_left)
}

/// Answers `POST /v1/marker/page`: records a page of the window after the marker, beside the
/// marker and under the same lease, as [`marker_advance`] moves the marker. A window or a page
/// the caller names wrongly is answered 400, and a client older than paging ([`PAGED_SINCE`])
/// `409`.
pub async fn marker_page(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match admit_speaking::<PageRequest>(&listener, PAGE_ROUTE, &headers, &body, &note, PAGED_SINCE)
        .await
    {
        Ok((
            caller,
            _,
            PageRequest {
                ends_at,
                session,
                window,
            },
            deadline,
        )) => {
            under_lease(
                &listener.shared,
                caller,
                PAGE_ROUTE,
                session,
                deadline,
                move |context, by| {
                    let page = marker::page(context, &window, &ends_at, by)?;
                    Ok((StatusCode::OK, Json(PageResponse { page })).into_response())
                },
            )
            .await
        }
        Err(refused) => *refused,
    }
}

/// How each write route starts: the caller is identified, the deadline it names read and the
/// body read, or the request is answered here. The caller goes in `note` for the request log.
async fn admit<Body: DeserializeOwned>(
    listener: &Listener,
    route: &str,
    headers: &HeaderMap,
    body: &[u8],
    note: &Note,
) -> Result<(Caller, Body, Option<Deadline>), Box<Response>> {
    let caller = identify(listener, route, headers, note).await?;
    let shared = &listener.shared;
    let deadline = deadline_of(shared, route, headers, note)?;
    Ok((caller, read_body(shared, route, body)?, deadline))
}

/// [`admit`] for a marker route, whose meaning depends on the protocol version the client
/// speaks: once the caller is identified, the version it names is read ([`client_protocol`]),
/// and a client older than `since` is answered `409` before its body is read, since that body
/// may mean something else to it. Answers the caller, its version, the body and the deadline.
async fn admit_speaking<Body: DeserializeOwned>(
    listener: &Listener,
    route: &str,
    headers: &HeaderMap,
    body: &[u8],
    note: &Note,
    since: u32,
) -> Result<(Caller, u32, Body, Option<Deadline>), Box<Response>> {
    let caller = identify(listener, route, headers, note).await?;
    let shared = &listener.shared;
    let client =
        client_protocol(headers).map_err(|why| Box::new(bad_request(shared, route, &why)))?;
    if client < since {
        return Err(Box::new(too_old(shared, route, client, route, since)));
    }
    let deadline = deadline_of(shared, route, headers, note)?;
    Ok((caller, client, read_body(shared, route, body)?, deadline))
}

/// The deadline a request names ([`Deadline::of`]), counted from when it reached the server as
/// `note` has it, or its `400` when it names one that is not milliseconds.
fn deadline_of(
    shared: &Shared,
    route: &str,
    headers: &HeaderMap,
    note: &Note,
) -> Result<Option<Deadline>, Box<Response>> {
    let arrived = note.arrived().unwrap_or_else(std::time::Instant::now);
    Deadline::of(headers, arrived).map_err(|why| Box::new(bad_request(shared, route, &why)))
}

/// Identifies a writer and checks its optional actor claim before any part of the write starts.
async fn identify(
    listener: &Listener,
    route: &str,
    headers: &HeaderMap,
    note: &Note,
) -> Result<Caller, Box<Response>> {
    let caller = listener
        .caller(headers)
        .await
        .map_err(|error| Box::new(unauthorized(&listener.shared, route, &error)))?;
    note.caller(&caller);
    let mut claims = headers.get_all(crate::protocol::ACTOR_HEADER).iter();
    if let Some(claim) = claims.next() {
        if claim.as_bytes() != caller.email.as_bytes() || claims.next().is_some() {
            return Err(Box::new(not_written(
                &listener.shared,
                route,
                StatusCode::FORBIDDEN,
                "Ctx-Actor must be a single email matching the authenticated caller",
            )));
        }
    }
    Ok(caller)
}

/// The body of one write, or its `400`.
fn read_body<Body: DeserializeOwned>(
    shared: &Shared,
    route: &str,
    body: &[u8],
) -> Result<Body, Box<Response>> {
    serde_json::from_slice(body).map_err(|error| {
        Box::new(bad_request(
            shared,
            route,
            &format!("invalid request: {error}"),
        ))
    })
}

/// The protocol version the client of one request speaks, as it names it in
/// [`VERSION_HEADER`]: 0 when it names none, as every client from before that header does.
/// Such a client still writes records and moves the marker past a window of one page, which mean
/// what they did; only what changed since its version is refused it.
///
/// # Errors
///
/// Returns why the request names no one version, which the client is answered with.
fn client_protocol(headers: &HeaderMap) -> std::result::Result<u32, String> {
    let mut named = headers.get_all(VERSION_HEADER).iter();
    let Some(value) = named.next() else {
        return Ok(0);
    };
    if named.next().is_some() {
        return Err(format!(
            "the request names more than one {VERSION_HEADER} header"
        ));
    }
    value
        .to_str()
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(|| format!("{VERSION_HEADER} is not a protocol version, a whole number"))
}

/// Changes what the share holds beside the tree — the marker, a page of the window after it, or
/// a thread's ledger entry — for a caller already identified: `change` does it on the tree,
/// under the write lease, as `by`. A request whose `deadline` passes while it waits for the
/// index or the tree does nothing ([`dropped`]).
async fn under_lease(
    shared: &Arc<Shared>,
    caller: Caller,
    route: &'static str,
    session: Option<String>,
    deadline: Option<Deadline>,
    change: impl FnOnce(&Context, &str) -> Result<Response> + Send + 'static,
) -> Response {
    // A local move names the session that made it; through the server the marker, the page and
    // the ledger entry name the signed-in caller and the session it says it is. All are on the
    // share every copy and the fetch job read, so a session holding a credential is refused as a
    // write's is, without repeating it.
    let session = session_label(session.as_deref());
    match session.as_deref().map(credentials_in).transpose() {
        Ok(Some(kinds)) if !kinds.is_empty() => {
            return bad_request(
                shared,
                route,
                &format!(
                    "the session holds what has the shape of {}; a credential never goes onto \
                     the share: take it out, and revoke it if it is real",
                    kinds.join(" and ")
                ),
            );
        }
        Ok(_) => {}
        Err(error) => return failed(shared, route, &format!("{error:#}")),
    }
    let by = who(&caller, session.as_deref());
    // A write checks its records, which reads the index this copy builds as it comes up, so
    // it waits for that build here rather than under the tree ([`Shared::index_ready`]).
    shared.index_ready().await;
    if deadline.is_some_and(Deadline::passed) {
        return dropped(shared, route);
    }
    // The answer, and the `write failed:` line of a change that did not happen, are made in the
    // blocking task: hyper drops a request whose caller hung up, not the task, and the line
    // must still come.
    let moving = Arc::clone(shared);
    let answered = tokio::task::spawn_blocking(move || {
        let moved = held_change(&moving, &by, deadline, change);
        answer_move(&moving, route, moved)
    })
    .await;
    answered.unwrap_or_else(|error| {
        failed(
            shared,
            route,
            &format!("the change under the write lease failed: {error}"),
        )
    })
}

/// Runs `change` as `by` under the write lease, once the tree is this request's and unless its
/// `deadline` passed while it waited for the tree.
fn held_change(
    shared: &Shared,
    by: &str,
    deadline: Option<Deadline>,
    change: impl FnOnce(&Context, &str) -> Result<Response>,
) -> Result<Moved> {
    let context = shared.tree()?;
    if deadline.is_some_and(Deadline::passed) {
        return Ok(Moved::Expired);
    }
    if let Err(error) = shared.hold_lease() {
        return Ok(Moved::Unheld(Unheld::of(shared, &error)));
    }
    Ok(Moved::Done(change(&context, by)?))
}

/// The answer to one change under the write lease, with its `write failed:` line when the
/// change did not happen.
fn answer_move(shared: &Shared, route: &str, moved: Result<Moved>) -> Response {
    match moved {
        Ok(Moved::Done(response)) => response,
        Ok(Moved::Unheld(refusal)) => refuse(shared, route, &refusal),
        Ok(Moved::Expired) => dropped(shared, route),
        Err(error) if error.downcast_ref::<marker::Refused>().is_some() => {
            bad_request(shared, route, &format!("{error:#}"))
        }
        Err(error) => failed(shared, route, &format!("{error:#}")),
    }
}

/// The session a caller names, as one line of plain text, or `None` when it names none.
///
/// The session goes into a commit message, the marker and a thread's ledger entry. A line break
/// in it would start a line of its own, and a caller could add any trailer it liked —
/// `Signed-off-by`, `Co-authored-by` — under a commit the server made, so every control
/// character becomes a space.
fn session_label(session: Option<&str>) -> Option<String> {
    let label: String = session?
        .chars()
        .map(|letter| if letter.is_control() { ' ' } else { letter })
        .collect();
    let label = label.trim();
    (!label.is_empty()).then(|| label.to_owned())
}

/// Who a write on the share names as its writer: the signed-in caller, and the session it named
/// where it named one. The marker, a page and a thread's ledger entry all carry it.
fn who(caller: &Caller, session: Option<&str>) -> String {
    match session {
        Some(session) => format!("{} ({session})", caller.email),
        None => caller.email.clone(),
    }
}

/// Applies one write for a caller already identified.
///
/// The answer, its `write failed:` line and the refusal codes `note` carries to the request log
/// are made in the blocking task: hyper drops a request whose caller hung up, not the task, and
/// a write that fails after its caller left must still say so where an alert reads it. A write
/// whose deadline passes while it waits for the index or the tree does nothing ([`dropped`]).
async fn write(
    listener: Listener,
    caller: Caller,
    route: &'static str,
    change: Change,
    session: Option<String>,
    deadline: Option<Deadline>,
    note: &Note,
) -> Response {
    // When the request reached the server, before its caller was identified and before its
    // waits for the index and the tree: the client's request timeout runs from about then, and
    // the write's retries are bounded by it.
    let started = note.arrived().unwrap_or_else(std::time::Instant::now);
    let shared = &listener.shared;
    shared.index_ready().await;
    if deadline.is_some_and(Deadline::passed) {
        return dropped(shared, route);
    }
    let writing = Arc::clone(shared);
    let session = session_label(session.as_deref());
    let by = who(&caller, session.as_deref());
    let session = session.unwrap_or_else(|| "unknown".to_owned());
    let note = note.clone();
    let answered = tokio::task::spawn_blocking(move || {
        let applied = apply(&writing, &caller, &by, &change, &session, started, deadline);
        answer_write(&writing, route, applied, &note)
    })
    .await;
    answered.unwrap_or_else(|error| failed(shared, route, &format!("the write failed: {error}")))
}

/// The answer to one write, with its `write failed:` line when it did not happen.
fn answer_write(
    shared: &Shared,
    route: &str,
    applied: Result<Applied, ApplyError>,
    note: &Note,
) -> Response {
    match applied {
        Ok(Applied::Committed(committed) | Applied::Resent(committed)) => {
            (StatusCode::OK, Json(committed)).into_response()
        }
        // A stamped change whose records already held what it wrote committed nothing, so its
        // answer names the commit its entry does, which is none.
        Ok(Applied::Stamped(committed, ledger)) => (
            StatusCode::OK,
            Json(StampedChange {
                commit: ledger.commit.clone(),
                changes: committed.changes,
                ledger,
            }),
        )
            .into_response(),
        Ok(Applied::Refused(findings)) => refused(shared, route, findings, note),
        Ok(Applied::Conflict(why)) => not_written(shared, route, StatusCode::CONFLICT, &why),
        Ok(Applied::Stale(paths)) => stale(shared, route, paths),
        Ok(Applied::Unheld(refusal)) => refuse(shared, route, &refusal),
        Ok(Applied::Expired) => dropped(shared, route),
        Err(ApplyError::Caller(error)) => bad_request(shared, route, &format!("{error:#}")),
        Err(ApplyError::Server(error)) => failed(shared, route, &format!("{error:#}")),
        Err(ApplyError::Unheld(error)) => unheld(shared, route, &format!("{error:#}")),
        Err(ApplyError::Unknown(why)) => unheld(
            shared,
            route,
            &format!(
                "the write's outcome is unknown: {why}. If the commit reached the remote, the \
                 follow loop takes it within one pull interval; ask again before writing it twice"
            ),
        ),
        Err(ApplyError::RemoteFailed(why)) => remote_failed(shared, route, &why),
        Err(ApplyError::FetchStopped(why)) => fetch_stopped(shared, route, &why),
    }
}

#[cfg(test)]
mod tests;
