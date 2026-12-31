//! Context-source reads scoped to a window, thread or record, and the one read that answers a
//! record's three scopes ([`record`]).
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
use crate::context_source::record::{self, RecordContext};
use crate::context_source::{self, Asks, Limits, Refused, Scope, WindowContext};
use crate::protocol::{CONTEXT_ROUTE, SCOPED_CONTEXT_ROUTE};
use crate::redact::one_line;

/// How a request for a window's context ends, once the caller is known.
enum Ended {
    Answered(Response),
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
    fn limits(&self) -> Limits {
        Limits::capped(self.max_subjects, self.seconds)
    }

    /// What the read asks beside the states, or why `since` is no RFC 3339 time.
    fn asks(&self) -> Result<Asks, String> {
        let since = match self.since.as_deref() {
            None => None,
            Some(since) => Some(
                chrono::DateTime::parse_from_rfc3339(since)
                    .map_err(|_| "since must be an RFC 3339 time".to_owned())?
                    .with_timezone(&chrono::Utc),
            ),
        };
        Ok(Asks {
            since,
            later: self.later.unwrap_or(false),
        })
    }
}

/// What `GET /v1/context` is about: exactly one of a thread, a record, a record read for what it
/// tracks, a record read for where it was raised, and a record read for these last three at once.
#[derive(serde::Deserialize)]
pub struct AskedScope {
    thread: Option<String>,
    record: Option<String>,
    tracked: Option<String>,
    raised: Option<String>,
    scopes: Option<String>,
}

/// What a request reads.
enum Reads {
    /// One scope, answered as a [`WindowContext`].
    One(Scope),
    /// The record, tracked and raised scopes of the record at a path, answered as a
    /// [`RecordContext`].
    Record(String),
}

impl Reads {
    fn names_nothing(&self) -> bool {
        match self {
            Self::One(
                Scope::Window(name)
                | Scope::Thread(name)
                | Scope::Record(name)
                | Scope::Tracked(name)
                | Scope::Raised(name),
            )
            | Self::Record(name) => name.is_empty(),
        }
    }

    fn label(&self) -> String {
        match self {
            Self::One(scope) => scope.label(),
            Self::Record(path) => Scope::Record(path.as_str()).label(),
        }
    }

    /// Reads from the tree what the program is asked, and gives the rest of the read, which runs
    /// the program and needs no tree.
    fn prepare(
        &self,
        context: &crate::context::Context,
        limits: Limits,
        asks: Asks,
    ) -> anyhow::Result<Box<dyn FnOnce() -> Response>> {
        let label = self.label();
        Ok(match self {
            Self::One(scope) => {
                let prepared = context_source::scope::prepare(context, scope.as_deref(), limits)?
                    .map(|prepared| prepared.asking(context, asks))
                    .transpose()?;
                Box::new(move || {
                    let answer =
                        prepared.map_or_else(|| WindowContext::empty(&label), context_source::read);
                    Json(answer).into_response()
                })
            }
            Self::Record(path) => {
                let prepared = record::prepare(context, path, limits, asks)?;
                Box::new(move || {
                    let answer =
                        prepared.map_or_else(|| RecordContext::empty(&label), record::read);
                    Json(answer).into_response()
                })
            }
        })
    }

    /// The answer when the server could not read what the request needs: a scope says so, and
    /// each scope of a record is left to its own read, which may still have what it needs. The
    /// label is the caller's text, so the answer carries it cleaned and cut.
    fn unread(&self) -> Response {
        match self {
            Self::One(scope) => {
                let mut answer = WindowContext::empty(&shown(&scope.label()));
                answer.unavailable =
                    Some("the server could not read this window's context".to_owned());
                Json(answer).into_response()
            }
            Self::Record(_) => Json(RecordContext::default()).into_response(),
        }
    }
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
        Reads::One(Scope::Window(window)),
        asked.limits(),
        Asks::default(),
        headers,
        CONTEXT_ROUTE,
    )
    .await
}

/// Answers `GET /v1/context?thread=<pointer>`, `?record=<path>`, `?tracked=<path>`,
/// `?raised=<path>` and `?scopes=<path>`.
pub async fn scoped_context(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    Query(asked): Query<Asked>,
    Query(named): Query<AskedScope>,
    headers: HeaderMap,
) -> Response {
    let mut named = [
        named.thread.map(|thread| Reads::One(Scope::Thread(thread))),
        named.record.map(|path| Reads::One(Scope::Record(path))),
        named.tracked.map(|path| Reads::One(Scope::Tracked(path))),
        named.raised.map(|path| Reads::One(Scope::Raised(path))),
        named.scopes.map(Reads::Record),
    ]
    .into_iter()
    .flatten();
    let reads =
        match (named.next(), named.next()) {
            (Some(reads), None) if !reads.names_nothing() => reads,
            _ => return error_response(
                &listener.shared,
                StatusCode::BAD_REQUEST,
                "context needs exactly one nonempty thread, record, tracked record, raised record \
                 or record's scopes",
            ),
        };
    let asks = match asked.asks() {
        Ok(asks) if matches!(reads, Reads::One(Scope::Thread(_))) && asks != Asks::default() => {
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
        reads,
        asked.limits(),
        asks,
        headers,
        SCOPED_CONTEXT_ROUTE,
    )
    .await
}

/// Answers a request for what `reads` names, asking the program for what `asks` names; `route`
/// names it in the line of a request whose deadline passed.
async fn serve_context(
    listener: Listener,
    note: Note,
    reads: Reads,
    limits: Limits,
    asks: Asks,
    headers: HeaderMap,
    route: &'static str,
) -> Response {
    let reads = Arc::new(reads);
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
    let asked = Arc::clone(&reads);
    let ended = tokio::task::spawn_blocking(move || -> anyhow::Result<Ended> {
        // The tree is held only to read the configuration and the window: the program runs
        // without it, so a slow context source holds up no other request.
        let read = {
            let context = running.tree()?;
            if deadline.is_some_and(Deadline::passed) {
                return Ok(Ended::Expired);
            }
            if let Some(source) = &context.config.context_source {
                if !Allowed::callers(&source.callers)?.admits(&caller.email) {
                    return Ok(Ended::Forbidden(caller.email));
                }
            }
            match asked.prepare(&context, limits, asks) {
                Ok(read) => read,
                Err(error) => match error.downcast::<Refused>() {
                    Ok(refused) => return Ok(Ended::Refused(refused)),
                    Err(error) => return Err(error),
                },
            }
        };
        Ok(Ended::Answered(read()))
    })
    .await;
    match ended {
        Ok(Ok(Ended::Expired)) => dropped(shared, route),
        Ok(Ok(Ended::Answered(answer))) => answer,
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
        Ok(Err(error)) => unavailable(shared, &reads, &format!("{error:#}")),
        Err(error) => unavailable(
            shared,
            &reads,
            &format!("the context read stopped: {error}"),
        ),
    }
}

/// The answer when the server could not read what a request needs, said once in the log.
fn unavailable(shared: &super::Shared, reads: &Reads, detail: &str) -> Response {
    eprintln!(
        "context source: window {}: unavailable: {}",
        shown(&reads.label()),
        one_line(&shared.hide_paths(detail))
    );
    reads.unread()
}

/// A scope's label, which holds the caller's text, on one line and cut.
fn shown(label: &str) -> String {
    one_line(label).chars().take(64).collect()
}
