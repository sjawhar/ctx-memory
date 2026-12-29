//! Context-source reads scoped to a window, thread or record.
//!
//! The caller is identified by the rule of the port, as every other request is, and must then
//! be one of the `callers` the tree's `[context_source]` names: the context of a window is
//! for the cycle that handles it. A tree with no context source answers an empty list. A
//! context source that fails answers 200 with `unavailable`, never an error status, because
//! the cycle goes on without context ([`crate::context_source`]).

use std::sync::Arc;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};

use super::command::error_response;
use super::identity::Allowed;
use super::request_log::Note;
use super::{dropped, Deadline, Listener};
use crate::context_source::{self, Refused, Scope, WindowContext};
use crate::protocol::{CONTEXT_ROUTE, SCOPED_CONTEXT_ROUTE};
use crate::redact::one_line;

/// How a request for a window's context ends, once the caller is known.
enum Ended {
    Answered(WindowContext),
    Forbidden(String),
    Refused(Refused),
    /// Its deadline passed while it waited for the tree, so it read nothing.
    Expired,
}

/// What a caller may narrow a call to: fewer subjects and seconds than the limits; and, on a
/// record, tracked or raised read, what it asks of each item beside its state
/// ([`context_source::Asks`]): `since`, an RFC 3339 time, and `later`.
#[derive(serde::Deserialize)]
pub struct Asked {
    max_subjects: Option<usize>,
    seconds: Option<u64>,
    #[serde(default)]
    since: Option<String>,
    #[serde(default)]
    later: Option<bool>,
}

impl Asked {
    fn limits(&self) -> context_source::Limits {
        context_source::Limits::capped(self.max_subjects, self.seconds)
    }

    /// What the read asks beside the states, or why `since` is no RFC 3339 time.
    fn asks(&self) -> Result<context_source::Asks, String> {
        let since = match self.since.as_deref() {
            None => None,
            Some(since) => Some(
                chrono::DateTime::parse_from_rfc3339(since)
                    .map_err(|_| "since must be an RFC 3339 time".to_owned())?
                    .with_timezone(&chrono::Utc),
            ),
        };
        Ok(context_source::Asks {
            since,
            later: self.later.unwrap_or(false),
        })
    }
}

/// What `GET /v1/context` is about: exactly one of a thread, a record, a record read for what it
/// tracks, and a record read for where it was raised.
#[derive(serde::Deserialize)]
pub struct AskedScope {
    thread: Option<String>,
    record: Option<String>,
    tracked: Option<String>,
    raised: Option<String>,
}

/// Answers `GET /v1/windows/{id}/context`.
pub async fn window_context(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    Path(window): Path<String>,
    Query(asked): Query<Asked>,
    headers: HeaderMap,
) -> Response {
    if asked.since.is_some() || asked.later.is_some() {
        return error_response(
            &listener.shared,
            StatusCode::BAD_REQUEST,
            "since and later are for a record, tracked record or raised record",
        );
    }
    serve_context(
        listener,
        note,
        Scope::Window(window),
        asked.limits(),
        context_source::Asks::default(),
        headers,
        CONTEXT_ROUTE,
    )
    .await
}

/// Answers `GET /v1/context?thread=<pointer>`, `?record=<path>`, `?tracked=<path>` and
/// `?raised=<path>`.
pub async fn scoped_context(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    Query(asked): Query<Asked>,
    Query(named): Query<AskedScope>,
    headers: HeaderMap,
) -> Response {
    let scope = match (named.thread, named.record, named.tracked, named.raised) {
        (Some(thread), None, None, None) if !thread.is_empty() => Scope::Thread(thread),
        (None, Some(record), None, None) if !record.is_empty() => Scope::Record(record),
        (None, None, Some(record), None) if !record.is_empty() => Scope::Tracked(record),
        (None, None, None, Some(record)) if !record.is_empty() => Scope::Raised(record),
        _ => return error_response(
            &listener.shared,
            StatusCode::BAD_REQUEST,
            "context needs exactly one nonempty thread, record, tracked record or raised record",
        ),
    };
    let asks = match asked.asks() {
        Ok(asks)
            if matches!(scope, Scope::Thread(_)) && asks != context_source::Asks::default() =>
        {
            return error_response(
                &listener.shared,
                StatusCode::BAD_REQUEST,
                "since and later are for a record, tracked record or raised record",
            )
        }
        Ok(asks) => asks,
        Err(why) => return error_response(&listener.shared, StatusCode::BAD_REQUEST, &why),
    };
    serve_context(
        listener,
        note,
        scope,
        asked.limits(),
        asks,
        headers,
        SCOPED_CONTEXT_ROUTE,
    )
    .await
}

/// Answers a request for the context of `scope`, asking the program for what `asks` names; `route`
/// names it in the line of a request whose deadline passed.
async fn serve_context(
    listener: Listener,
    note: Note,
    scope: Scope,
    limits: context_source::Limits,
    asks: context_source::Asks,
    headers: HeaderMap,
    route: &'static str,
) -> Response {
    let label = scope.label();
    let shared = &listener.shared;
    note.command("context".to_owned());
    let caller = match listener.caller(&headers).await {
        Ok(caller) => caller,
        Err(error) => {
            return error_response(shared, StatusCode::UNAUTHORIZED, &format!("{error:#}"))
        }
    };
    note.caller(&caller);
    let arrived = note.arrived().unwrap_or_else(std::time::Instant::now);
    let deadline = match Deadline::of(&headers, arrived) {
        Ok(deadline) => deadline,
        Err(why) => return error_response(shared, StatusCode::BAD_REQUEST, &why),
    };
    // Scoped preparation reads the record index too. Wait without the tree, as commands and
    // writes do, then drop a request whose client gave up during that wait.
    shared.index_ready().await;
    if deadline.is_some_and(Deadline::passed) {
        return dropped(shared, route);
    }
    let running = Arc::clone(shared);
    let ended = tokio::task::spawn_blocking(move || -> anyhow::Result<Ended> {
        // The tree is held only to read the configuration and the window: the program runs
        // without it, so a slow context source holds up no other request.
        let prepared = {
            let context = running.tree()?;
            if deadline.is_some_and(Deadline::passed) {
                return Ok(Ended::Expired);
            }
            if let Some(source) = &context.config.context_source {
                if !Allowed::callers(&source.callers)?.admits(&caller.email) {
                    return Ok(Ended::Forbidden(caller.email));
                }
            }
            match context_source::scope::prepare(&context, scope.as_deref(), limits) {
                Ok(Some(mut prepared)) => {
                    if asks != context_source::Asks::default() {
                        prepared.asks = asks;
                        prepared.authors =
                            crate::eligibility::Eligibility::configured(&context.config)?
                                .github_agents();
                    }
                    Some(prepared)
                }
                Ok(None) => None,
                Err(error) => match error.downcast::<Refused>() {
                    Ok(refused) => return Ok(Ended::Refused(refused)),
                    Err(error) => return Err(error),
                },
            }
        };
        Ok(Ended::Answered(prepared.map_or_else(
            || WindowContext::empty(&scope.label()),
            context_source::read,
        )))
    })
    .await;
    match ended {
        Ok(Ok(Ended::Expired)) => dropped(shared, route),
        Ok(Ok(Ended::Answered(answer))) => (StatusCode::OK, Json(answer)).into_response(),
        Ok(Ok(Ended::Forbidden(email))) => error_response(
            shared,
            StatusCode::FORBIDDEN,
            &format!("{email} is not among the callers context_source.callers names"),
        ),
        Ok(Ok(Ended::Refused(refused @ Refused::Malformed(_)))) => {
            error_response(shared, StatusCode::BAD_REQUEST, &refused.to_string())
        }
        Ok(Ok(Ended::Refused(refused @ Refused::Missing(_)))) => {
            error_response(shared, StatusCode::NOT_FOUND, &refused.to_string())
        }
        // The server could not read what the request needs. Context is optional, so this is
        // an answer the cycle goes on from, said once in the log, not an error status.
        Ok(Err(error)) => unavailable(shared, &label, &format!("{error:#}")),
        Err(error) => unavailable(
            shared,
            &label,
            &format!("the context read stopped: {error}"),
        ),
    }
}

/// The answer when the server could not read what a scope needs. The scope's label is the
/// caller's text, so the log and the answer carry it cleaned and cut.
fn unavailable(shared: &super::Shared, scope: &str, detail: &str) -> Response {
    let label: String = one_line(scope).chars().take(64).collect();
    eprintln!(
        "context source: window {label}: unavailable: {}",
        one_line(&shared.hide_paths(detail))
    );
    let mut answer = WindowContext::empty(&label);
    answer.unavailable = Some("the server could not read this window's context".to_owned());
    (StatusCode::OK, Json(answer)).into_response()
}
