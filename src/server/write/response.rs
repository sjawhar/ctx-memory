//! HTTP failure answers and their stable operational log line.

use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;

use crate::protocol::{Stale, STALE_RECORD};
use crate::redact::one_line;

use super::Shared;

/// What a `write failed:` line says when the caller was not identified. Why it was not quotes
/// what the caller sent — an identity token's key id, an email — so the line says only that.
const UNIDENTIFIED: &str = "the caller was not identified";

pub(super) fn unauthorized(shared: &Shared, route: &str, error: &anyhow::Error) -> Response {
    log_failure(route, StatusCode::UNAUTHORIZED, UNIDENTIFIED);
    super::command::error_response(shared, StatusCode::UNAUTHORIZED, &format!("{error:#}"))
}

pub(super) fn bad_request(shared: &Shared, route: &str, message: &str) -> Response {
    not_written(shared, route, StatusCode::BAD_REQUEST, message)
}

/// The answer to a client whose protocol version is older than what it asked needs: `409`,
/// naming the version the client speaks, the one this server speaks and the one `what` needs,
/// so the caller is told the two releases differ rather than that it named something wrongly.
pub(super) fn too_old(
    shared: &Shared,
    route: &str,
    client: u32,
    what: &str,
    since: u32,
) -> Response {
    let message = format!(
        "this client speaks ctx protocol {client} and the server protocol {}: {what} needs \
         protocol {since} or later. Roll the client to the server's release",
        crate::protocol::VERSION
    );
    not_written(shared, route, StatusCode::CONFLICT, &message)
}

/// Another copy of the server holds the write lease, so this copy wrote nothing. A caller
/// that tries again reaches the copy that holds it, or this one once it has taken it over.
pub(super) fn unheld(shared: &Shared, route: &str, message: &str) -> Response {
    not_written(shared, route, StatusCode::SERVICE_UNAVAILABLE, message)
}

pub(super) fn failed(shared: &Shared, route: &str, message: &str) -> Response {
    not_written(shared, route, StatusCode::INTERNAL_SERVER_ERROR, message)
}

/// The answer to a guarded put whose records changed since the writer read them: `409` with a
/// [`Stale`] body naming each, and one [`WRITE_STALE`] line on standard error.
pub(super) fn stale(shared: &Shared, route: &str, paths: Vec<String>) -> Response {
    let it = if paths.len() == 1 { "it" } else { "them" };
    let error = format!(
        "{STALE_RECORD}: {} changed since the writer read {it}; read {it} again with ctx record \
         show and write {it} again",
        paths.join(", ")
    );
    eprintln!("{}", stale_line(route, &paths));
    let body = Stale {
        code: STALE_RECORD.to_owned(),
        error: shared.hide_paths(&error),
        paths,
    };
    (StatusCode::CONFLICT, Json(body)).into_response()
}

/// What every line about a stale write starts with. It is not [`WRITE_FAILED`]: nothing failed.
/// The writer read a record that changed since, and reads it again and writes again, as writers
/// that share records do all the time, so an alert on failed writes does not match it.
const WRITE_STALE: &str = "write stale: ";

/// The line [`stale`] prints, `write stale: <route> 409 <paths>`: the stale paths and nothing
/// the write carried, one line as [`one_line`] makes it.
fn stale_line(route: &str, paths: &[String]) -> String {
    format!(
        "{WRITE_STALE}{route} {} {}",
        StatusCode::CONFLICT.as_u16(),
        one_line(&paths.join(", "))
    )
}

/// The answer to a write that did not happen, with why, logged as [`log_failure`] says. The
/// log line keeps the server's paths, which its operator reads; the answer does not.
pub(super) fn not_written(
    shared: &Shared,
    route: &str,
    status: StatusCode,
    message: &str,
) -> Response {
    log_failure(route, status, message);
    super::command::error_response(shared, status, message)
}

/// What every line about a write that did not happen starts with. An alert matches it.
const WRITE_FAILED: &str = "write failed: ";

/// Says on standard error that a write did not happen, in the one form an alert matches:
/// `write failed: <route> <status> <reason>`. The request log on standard output records every
/// request too, but as data to count, not as a line an alert matches.
pub(super) fn log_failure(route: &str, status: StatusCode, reason: &str) {
    eprintln!("{}", failure_line(route, status, reason));
}

/// The line [`log_failure`] prints. The reason says why the write failed, never what it
/// carried, as [`one_line`] makes it. git's own errors reach here with the installation token
/// already taken out of them.
pub(super) fn failure_line(route: &str, status: StatusCode, reason: &str) -> String {
    format!(
        "{WRITE_FAILED}{route} {} {}",
        status.as_u16(),
        one_line(reason)
    )
}

/// What every line about a deferred write starts with: one deferred by a rollout's handover,
/// by a remote that kept failing its push or did not take it in time, or by one that did not
/// answer the write's first fetch in time. It is not [`WRITE_FAILED`]: the write did not happen,
/// but the caller is told when to ask again and this server is not at fault, so an alert on
/// failed writes does not match it.
const WRITE_DEFERRED: &str = "write deferred: ";

/// The seconds a caller is asked to wait, in `Retry-After`, before it sends again a write whose
/// pushes the remote kept failing on its own side or did not take within their time limit, or
/// whose first fetch the remote did not answer within it.
///
/// The client sends a deferred write again until 180 seconds have passed since its first try,
/// requests included, so at this pause it tries up to five more times, each with the server's
/// own retries, spread across those three minutes: during the outage this answers, the remote
/// took some pushes and failed others, minutes apart.
const REMOTE_PAUSE: u64 = 30;

/// Another copy of the server still holds the write lease while this new copy takes over
/// from it, so this copy wrote nothing. The answer is `503` with `Retry-After`, the seconds
/// until this copy may take the lease over, and the line on standard error is
/// `write deferred: <route> 503 a handover: … <reason>`.
pub(super) fn deferred(shared: &Shared, route: &str, message: &str, pause: u64) -> Response {
    let why = format!("a handover: this copy may take the write lease over in {pause} s");
    defer(shared, route, &why, message, pause)
}

/// Every push of the write failed on the remote's side or was stopped at its time limit, and
/// the remote does not hold the commit, so nothing was published and the clone is back where
/// the write found it. The line on standard error is `write deferred: <route> 503 the remote
/// failed every push on its own side or did not take it within git's 25 s limit; … <reason>`,
/// where the reason says which: what git printed for the push, or `timed out`
/// ([`remote_deferral`]).
pub(super) fn remote_failed(shared: &Shared, route: &str, message: &str) -> Response {
    remote_deferral(
        shared,
        route,
        "every push on its own side or did not take it",
        message,
    )
}

/// A fetch the write made before it published anything — its first pull's, the one that puts
/// the clone back the way the remote has it, or the one before a rebase — was stopped at git's
/// time limit for a call to the remote, so nothing of the write is on the remote. The line on
/// standard error is `write deferred: <route> 503 the remote failed to answer the write's fetch
/// within git's 25 s limit; … <reason>` ([`remote_deferral`]).
pub(super) fn fetch_stopped(shared: &Shared, route: &str, message: &str) -> Response {
    remote_deferral(shared, route, "to answer the write's fetch", message)
}

/// A write deferred because the remote did not take it, or did not answer it, in time: `503`
/// with `Retry-After` of [`REMOTE_PAUSE`] seconds, and a `write deferred:` line whose reason is
/// `the remote failed <failed> within git's 25 s limit; ask again in 30 s: <message>`. Every such
/// reason starts `the remote failed `, the words the alert on a remote that does not take a
/// write matches: the same remote, slow or down, and the same remedy.
fn remote_deferral(shared: &Shared, route: &str, failed: &str, message: &str) -> Response {
    let why = format!(
        "the remote failed {failed} within git's {} s limit; ask again in {REMOTE_PAUSE} s",
        crate::git::NETWORK_TIMEOUT.as_secs()
    );
    defer(shared, route, &why, message, REMOTE_PAUSE)
}

/// The answer to a deferred write: `503` with `Retry-After: <pause>` and `message`, and one
/// `write deferred:` line on standard error that says `why` and then `message`.
fn defer(shared: &Shared, route: &str, why: &str, message: &str, pause: u64) -> Response {
    let status = StatusCode::SERVICE_UNAVAILABLE;
    eprintln!("{}", deferred_line(route, status, why, message));
    let mut response = super::command::error_response(shared, status, message);
    response
        .headers_mut()
        .insert(axum::http::header::RETRY_AFTER, HeaderValue::from(pause));
    // The request log files this answer as `deferred`, a warning, not as a server error.
    response
        .extensions_mut()
        .insert(super::super::request_log::Deferred);
    response
}

/// The line [`defer`] prints, one line as [`one_line`] makes it.
fn deferred_line(route: &str, status: StatusCode, why: &str, reason: &str) -> String {
    format!(
        "{WRITE_DEFERRED}{route} {} {}",
        status.as_u16(),
        one_line(&format!("{why}: {reason}"))
    )
}
