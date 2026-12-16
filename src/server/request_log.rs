//! The request log: one JSON line on standard output for every request any door takes, so who
//! reads and writes the graph, and how, can be counted.
//!
//! Cloud Run parses a line of JSON into the entry's `jsonPayload`, takes `time` as the entry's
//! timestamp and `severity` as its severity. It logs the requests that reach the
//! identity-token door itself, but never one that comes through the Tailscale sidecar, which
//! reaches this process on loopback; this log covers every door alike.
//!
//! A line says who called, which command and how it ended, never what the request carried: no
//! search query (only its length), no record text, no quote, no identity token. A record path
//! is the one thing a caller wrote that a line carries, as one line of plain text with any
//! credential of a shape the server refuses taken out, beside the session id the caller says it
//! is, which is only the caller's word ([`crate::session_id`]). Standard error keeps the lines
//! an alert matches.
//!
//! A request is logged when its answer is ready, or, when hyper drops it unanswered because
//! its caller hung up, at that moment. A request never waits for standard output: a thread of
//! its own writes the lines, and a collector that stops reading costs lines, not answers.

use std::io::Write as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, SyncSender, TrySendError};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use axum::body::HttpBody as _;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use chrono::{SecondsFormat, Utc};
use serde::Serialize;

use super::identity::Caller;
use crate::protocol::{
    CHANGE_ROUTE, DELETE_ROUTE, MARKER_ROUTE, PAGE_ROUTE, PROTOCOL_ROUTE, PUT_BATCH_ROUTE,
    PUT_ROUTE, READY_ROUTE,
};
use crate::redact::one_line;
use crate::session_id;

/// The door a request came through.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Door {
    /// The loopback port behind the Tailscale sidecar.
    Tailnet,
    /// The ingress port, where a caller brings a Google identity token.
    IdentityToken,
    /// The loopback port of a machine with one person on it, where every request is that
    /// person.
    Local,
}

/// What a handler learns about its request that its line reports and its answer does not show:
/// who called, which command, and the parts of it a line may carry.
///
/// The request log puts one on each request it times, and a handler reads it as an
/// [`axum::Extension`]. The two share it, so a request dropped before its answer is ready still
/// logs what its handler had learned.
#[derive(Clone, Debug, Default)]
pub struct Note(Arc<Mutex<Facts>>);

#[derive(Debug, Default)]
struct Facts {
    caller: Option<String>,
    session: Option<String>,
    command: Option<String>,
    path: Option<String>,
    paths: Vec<String>,
    query_chars: Option<usize>,
    exit_code: Option<u8>,
    refusals: Vec<String>,
    /// The write was deferred, by a rollout's handover or a remote that kept failing its push:
    /// `503` with `Retry-After`, nothing wrong with this server.
    deferred: bool,
    /// The answer is `/v1/ready`'s `503` while this copy still builds its index: a copy starting
    /// as it should, nothing wrong with this server.
    starting: bool,
    /// When the request reached the server, before anything identified its caller: `None`
    /// only for a note no request carries.
    arrived: Option<Instant>,
}

/// Put on an answer by a deferred write, so its line says `deferred` and files it as a
/// warning: `503` with `Retry-After`, nothing wrong with this server.
#[derive(Clone, Copy, Debug)]
pub struct Deferred;

/// Put on `/v1/ready`'s `503` while this copy still builds its index, so its line files it as a
/// warning: a copy starting as it should, nothing wrong with this server. A startup probe asks
/// it at every start, and an alert on server errors would otherwise fire at each one.
#[derive(Clone, Copy, Debug)]
pub struct Starting;

impl Note {
    /// The caller, once identified.
    pub fn caller(&self, caller: &Caller) {
        self.facts().caller = Some(caller.email.clone());
    }

    /// The session the caller says it is, from [`session_id::HEADER`]: one value that
    /// [fits](session_id::fits) it, with any credential taken out as a path's is. A request
    /// without one, with several, or with one that does not fit names none. Nothing but the
    /// line reads it: it is the caller's word, and decides nothing.
    fn session(&self, headers: &HeaderMap) {
        let mut values = headers.get_all(session_id::HEADER).iter();
        let session = match (values.next(), values.next()) {
            (Some(value), None) => value
                .to_str()
                .ok()
                .filter(|session| session_id::fits(session))
                .map(one_line),
            _ => None,
        };
        self.facts().session = session;
    }

    /// The ctx command the request runs, by its fixed name, never by text the caller wrote.
    pub fn command(&self, name: String) {
        self.facts().command = Some(name);
    }

    /// The record the request names.
    pub fn path(&self, path: &str) {
        self.facts().path = Some(one_line(path));
    }

    /// The records a batch names, each as [`Note::path`] gives one.
    pub fn paths<'path>(&self, paths: impl IntoIterator<Item = &'path str>) {
        self.facts().paths = paths.into_iter().map(one_line).collect();
    }

    /// The text a search looks for, of which a line carries only the length.
    pub fn query(&self, query: &str) {
        self.facts().query_chars = Some(query.chars().count());
    }

    /// The exit code of the command that ran.
    pub fn exit_code(&self, code: u8) {
        self.facts().exit_code = Some(code);
    }

    /// The kinds of the findings that refused a write, in the order the answer gives them.
    pub fn refused<'kind>(&self, kinds: impl IntoIterator<Item = &'kind str>) {
        self.facts().refusals = kinds.into_iter().map(str::to_owned).collect();
    }

    /// The write was deferred rather than failed.
    fn deferred(&self) {
        self.facts().deferred = true;
    }

    /// The answer is a copy still starting.
    fn starting(&self) {
        self.facts().starting = true;
    }

    /// When the request reached the server, before its caller was identified: a write's
    /// retries are bounded by how long its caller has been waiting.
    #[must_use]
    pub fn arrived(&self) -> Option<Instant> {
        self.facts().arrived
    }

    /// The facts, whatever a holder that panicked left: each field is written whole.
    fn facts(&self) -> MutexGuard<'_, Facts> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One line of the request log. The fields are written in this order.
#[derive(Serialize)]
struct Line<'facts> {
    time: String,
    severity: &'static str,
    door: Door,
    caller: Option<&'facts str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    session: Option<&'facts str>,
    command: Option<&'facts str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'facts str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    paths: Option<&'facts [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    query_chars: Option<usize>,
    result: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    refusals: Option<&'facts [String]>,
    status: Option<u16>,
    duration_ms: u64,
    response_bytes: Option<u64>,
}

/// The answer a request got: its status, and how many bytes its body holds when that is known.
type Answer = (StatusCode, Option<u64>);

/// Times one request, lets it be answered, and logs it.
pub async fn log(State(door): State<Door>, mut request: Request, next: Next) -> Response {
    let note = Note::default();
    note.session(request.headers());
    let started = Instant::now();
    note.facts().arrived = Some(started);
    request.extensions_mut().insert(note.clone());
    let mut pending = Pending {
        door,
        route: route_command(request.uri().path()),
        head: request.method() == Method::HEAD,
        started,
        note,
        logged: false,
    };
    let response = next.run(request).await;
    // axum takes the body off an answer to HEAD after this layer has seen it: none is sent.
    let bytes = if pending.head {
        Some(0)
    } else {
        response.body().size_hint().exact()
    };
    if response.extensions().get::<Deferred>().is_some() {
        pending.note.deferred();
    }
    if response.extensions().get::<Starting>().is_some() {
        pending.note.starting();
    }
    pending.log(Some((response.status(), bytes)));
    response
}

/// A request not yet logged. hyper drops a request whose caller hung up before its answer was
/// ready, and with it this, which then logs the request as unanswered. A write runs on after
/// that, and how it ended is in its commit or its `write failed:` line.
struct Pending {
    door: Door,
    route: Option<&'static str>,
    head: bool,
    started: Instant,
    note: Note,
    logged: bool,
}

impl Pending {
    fn log(&mut self, answer: Option<Answer>) {
        self.logged = true;
        let elapsed = self.started.elapsed().as_millis();
        let facts = self.note.facts();
        queue(&line(self.door, &facts, self.route, answer, elapsed));
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if !self.logged {
            self.log(None);
        }
    }
}

/// The command a route always runs, which names the command of a request its handler never
/// saw, such as one axum refused for its size. `/v1/command` runs whatever its body says.
fn route_command(path: &str) -> Option<&'static str> {
    match path {
        "/healthz" => Some("healthz"),
        PROTOCOL_ROUTE => Some("protocol"),
        READY_ROUTE => Some("ready"),
        PUT_ROUTE | PUT_BATCH_ROUTE => Some("record put"),
        // A change is what `ctx record rm --put` sends: a delete with the puts that unlink it.
        DELETE_ROUTE | CHANGE_ROUTE => Some("record rm"),
        MARKER_ROUTE => Some("marker advance"),
        PAGE_ROUTE => Some("marker page"),
        _ => None,
    }
}

fn line<'facts>(
    door: Door,
    facts: &'facts Facts,
    route: Option<&'static str>,
    answer: Option<Answer>,
    elapsed_ms: u128,
) -> Line<'facts> {
    let status = answer.map(|(status, _)| status);
    Line {
        time: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        severity: match status {
            Some(_) if facts.deferred || facts.starting => "WARNING",
            Some(status) => severity(status),
            None => "WARNING",
        },
        door,
        caller: facts.caller.as_deref(),
        session: facts.session.as_deref(),
        command: facts.command.as_deref().or(route),
        path: facts.path.as_deref(),
        paths: (!facts.paths.is_empty()).then_some(facts.paths.as_slice()),
        query_chars: facts.query_chars,
        result: status.map_or_else(
            || "unanswered".to_owned(),
            |status| {
                if facts.deferred && status == StatusCode::SERVICE_UNAVAILABLE {
                    "deferred".to_owned()
                } else {
                    result(status, facts.exit_code)
                }
            },
        ),
        refusals: (!facts.refusals.is_empty()).then_some(facts.refusals.as_slice()),
        status: status.map(|status| status.as_u16()),
        duration_ms: u64::try_from(elapsed_ms).unwrap_or(u64::MAX),
        response_bytes: answer.and_then(|(_, bytes)| bytes),
    }
}

/// The severity Cloud Logging files a line under: a server error is an error, a request the
/// server refused is a warning, and so is one it dropped because its caller's deadline passed
/// (`504`): that caller had given up, and the server is not at fault.
fn severity(status: StatusCode) -> &'static str {
    if status == StatusCode::GATEWAY_TIMEOUT {
        "WARNING"
    } else if status.is_server_error() {
        "ERROR"
    } else if status.is_client_error() {
        "WARNING"
    } else {
        "INFO"
    }
}

/// How a request ended, in a word: `ok`, the exit code of a command that failed, or the class
/// of the status.
fn result(status: StatusCode, exit_code: Option<u8>) -> String {
    if status.is_success() {
        return match exit_code {
            Some(code) if code != 0 => format!("exit-{code}"),
            _ => "ok".to_owned(),
        };
    }
    let class = match status {
        StatusCode::BAD_REQUEST => "bad-request",
        StatusCode::UNAUTHORIZED => "unidentified",
        StatusCode::NOT_FOUND => "not-found",
        StatusCode::METHOD_NOT_ALLOWED => "method-not-allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "too-large",
        StatusCode::UNPROCESSABLE_ENTITY => "refused",
        StatusCode::INTERNAL_SERVER_ERROR => "server-error",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        StatusCode::GATEWAY_TIMEOUT => "expired",
        _ => return format!("http-{}", status.as_u16()),
    };
    class.to_owned()
}

/// How many lines may wait for standard output. A collector that stops reading fills the pipe,
/// then this queue, and after that each new line is dropped: the server answers on.
const QUEUE_LINES: usize = 1024;

/// What the writer thread is handed.
enum Entry {
    /// A line, newline included.
    Line(Vec<u8>),
    /// Said back once every line queued before it is written.
    Flush(mpsc::Sender<()>),
}

/// The queue of the thread that writes the lines, started with the first line; `None` when
/// the thread could not start, which is said once.
static WRITER: LazyLock<Option<SyncSender<Entry>>> = LazyLock::new(start_writer);

/// Whether a line was refused by standard output, which is said once.
static UNWRITTEN: AtomicBool = AtomicBool::new(false);

/// Whether a line was dropped because the queue was full, which is said once.
static DROPPED: AtomicBool = AtomicBool::new(false);

fn start_writer() -> Option<SyncSender<Entry>> {
    let (writer, entries) = mpsc::sync_channel(QUEUE_LINES);
    let started = std::thread::Builder::new()
        .name("request-log".to_owned())
        .spawn(move || {
            let mut stdout = std::io::stdout();
            for entry in entries {
                match entry {
                    Entry::Line(text) => {
                        if let Err(error) = stdout.write_all(&text).and_then(|()| stdout.flush()) {
                            unwritten(&error.to_string());
                        }
                    }
                    Entry::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
    match started {
        Ok(_) => Some(writer),
        Err(error) => {
            unwritten(&format!("its thread did not start: {error}"));
            None
        }
    }
}

/// Hands `line` to the writer thread, without waiting.
fn queue(line: &Line<'_>) {
    let mut text = match serde_json::to_vec(line) {
        Ok(text) => text,
        Err(error) => return unwritten(&error.to_string()),
    };
    text.push(b'\n');
    let Some(writer) = WRITER.as_ref() else {
        return;
    };
    match writer.try_send(Entry::Line(text)) {
        Ok(()) => {}
        Err(TrySendError::Full(_)) => say_once(
            &DROPPED,
            "the request log is behind standard output: lines are dropped until it catches up",
        ),
        Err(TrySendError::Disconnected(_)) => unwritten("its thread has stopped"),
    }
}

/// Waits, for at most `wait`, for every line queued so far to reach standard output. The server
/// calls it once its listeners have stopped, so its last requests' lines are not lost when the
/// process exits; a collector that stopped reading costs the wait, not the shutdown.
pub fn flush(wait: Duration) {
    let Some(writer) = WRITER.as_ref() else {
        return;
    };
    let deadline = Instant::now() + wait;
    let (done, flushed) = mpsc::channel();
    let mut entry = Entry::Flush(done);
    loop {
        match writer.try_send(entry) {
            Ok(()) => break,
            Err(TrySendError::Full(back)) if Instant::now() < deadline => {
                entry = back;
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => return,
        }
    }
    let _ = flushed.recv_timeout(deadline.saturating_duration_since(Instant::now()));
}

fn unwritten(why: &str) {
    say_once(
        &UNWRITTEN,
        &format!(
            "the request log cannot be written to standard output, and later failures are not \
             reported: {}",
            one_line(why)
        ),
    );
}

/// Says `message` on standard error the first time `said` is set, from a thread of its own:
/// standard error can be as full as standard output — the same pipe, or another nobody reads
/// — and the request that met the failure must not wait on it. A message that cannot be
/// written is let be: `eprintln!` would panic.
fn say_once(said: &AtomicBool, message: &str) {
    if said.swap(true, Ordering::Relaxed) {
        return;
    }
    let message = message.to_owned();
    let _ = std::thread::Builder::new()
        .name("request-log-report".to_owned())
        .spawn(move || {
            let _ = writeln!(std::io::stderr().lock(), "{message}");
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printed(line: &Line<'_>) -> serde_json::Value {
        serde_json::to_value(line).unwrap_or_default()
    }

    fn facts(note: &Note) -> MutexGuard<'_, Facts> {
        note.facts()
    }

    /// A line names the caller, the command and the record path, and gives a search only the
    /// length of its query: the query's words are never in the facts a line is made from.
    #[test]
    fn a_search_is_logged_by_the_length_of_its_query() {
        let note = Note::default();
        note.caller(&Caller {
            name: "ada".to_owned(),
            email: "ada@example.com".to_owned(),
            via: crate::server::Via::Tailscale,
        });
        note.command("search".to_owned());
        note.query("renewal terms ünïcode");
        note.exit_code(0);
        let line = printed(&line(
            Door::Tailnet,
            &facts(&note),
            None,
            Some((StatusCode::OK, Some(345))),
            12,
        ));
        assert_eq!(
            line,
            serde_json::json!({
                "time": line.get("time").cloned().unwrap_or_default(),
                "severity": "INFO",
                "door": "tailnet",
                "caller": "ada@example.com",
                "command": "search",
                "query_chars": 21,
                "result": "ok",
                "status": 200,
                "duration_ms": 12,
                "response_bytes": 345,
            })
        );
        assert!(!line.to_string().contains("renewal"), "{line}");
    }

    /// A line names the session the caller says it is, from its one `X-Ctx-Session` value,
    /// with any credential taken out as a path's is. A value that does not fit the header's
    /// shape, or a second value beside the first, names none.
    #[test]
    fn a_line_names_the_session_the_caller_says_it_is() -> anyhow::Result<()> {
        use axum::http::HeaderValue;
        let session_of = |values: &[HeaderValue]| {
            let mut headers = HeaderMap::new();
            for value in values {
                headers.append(session_id::HEADER, value.clone());
            }
            let note = Note::default();
            note.session(&headers);
            let line = printed(&line(
                Door::Tailnet,
                &facts(&note),
                Some("healthz"),
                Some((StatusCode::OK, Some(0))),
                0,
            ));
            line.get("session").cloned()
        };
        let omp = HeaderValue::from_static("01a1b2c3-0000-7000-8000-000000000001");
        assert_eq!(
            session_of(std::slice::from_ref(&omp)),
            Some(serde_json::json!("01a1b2c3-0000-7000-8000-000000000001"))
        );
        let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        assert_eq!(
            session_of(&[HeaderValue::from_str(&token)?]),
            Some(serde_json::json!("[redacted]"))
        );
        for values in [
            vec![],
            vec![omp, HeaderValue::from_static("ctx-agent-x7k2p")],
            vec![HeaderValue::from_str("two words")?],
            vec![HeaderValue::from_str("line\tbreak")?],
            vec![HeaderValue::from_str(
                &"a".repeat(session_id::MAX_CHARS + 1),
            )?],
            vec![HeaderValue::from_bytes(b"caf\xe9")?],
        ] {
            assert_eq!(session_of(&values), None, "{values:?}");
        }
        Ok(())
    }

    /// A record path is one line of plain text with any credential taken out, as a
    /// `write failed:` line quotes it.
    #[test]
    fn a_path_is_one_line_with_no_credential() {
        let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let note = Note::default();
        note.path(&format!("decisions/{token}\n\u{1b}[2J.md"));
        let line = printed(&line(
            Door::IdentityToken,
            &facts(&note),
            Some("record put"),
            Some((StatusCode::BAD_REQUEST, Some(2))),
            0,
        ));
        assert_eq!(
            line.get("path"),
            Some(&serde_json::json!("decisions/[redacted] [2J.md"))
        );
        assert_eq!(line.get("command"), Some(&serde_json::json!("record put")));
        assert_eq!(line.get("door"), Some(&serde_json::json!("identity-token")));
        assert_eq!(line.get("severity"), Some(&serde_json::json!("WARNING")));
    }

    /// A batch put names each of its records, each as one line with any credential taken out,
    /// under the command a single put has.
    #[test]
    fn a_batch_names_each_record() {
        let token = format!("ghs_{}", "A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8");
        let leaky = format!("decisions/{token}.md");
        let note = Note::default();
        note.paths(["decisions/a.md", leaky.as_str()]);
        let line = printed(&line(
            Door::Tailnet,
            &facts(&note),
            route_command(PUT_BATCH_ROUTE),
            Some((StatusCode::OK, Some(2))),
            0,
        ));
        assert_eq!(
            line.get("paths"),
            Some(&serde_json::json!([
                "decisions/a.md",
                "decisions/[redacted].md"
            ]))
        );
        assert_eq!(line.get("path"), None);
        assert_eq!(line.get("command"), Some(&serde_json::json!("record put")));
    }

    /// A refused write gives its refusal codes; a command that ran and failed gives its exit
    /// code; a request dropped before its answer is unanswered; every other answer gives the
    /// class of its status.
    #[test]
    fn a_result_is_ok_a_refusal_an_exit_code_or_the_class_of_the_status() {
        let cases = [
            (StatusCode::OK, None, "ok"),
            (StatusCode::OK, Some(0), "ok"),
            (StatusCode::OK, Some(2), "exit-2"),
            (StatusCode::BAD_REQUEST, None, "bad-request"),
            (StatusCode::UNAUTHORIZED, None, "unidentified"),
            (StatusCode::NOT_FOUND, None, "not-found"),
            (StatusCode::METHOD_NOT_ALLOWED, None, "method-not-allowed"),
            (StatusCode::CONFLICT, None, "conflict"),
            (StatusCode::PAYLOAD_TOO_LARGE, None, "too-large"),
            (StatusCode::UNPROCESSABLE_ENTITY, None, "refused"),
            (StatusCode::INTERNAL_SERVER_ERROR, None, "server-error"),
            (StatusCode::SERVICE_UNAVAILABLE, None, "unavailable"),
            (StatusCode::GATEWAY_TIMEOUT, None, "expired"),
            (StatusCode::IM_A_TEAPOT, None, "http-418"),
        ];
        assert_eq!(
            severity(StatusCode::GATEWAY_TIMEOUT),
            "WARNING",
            "a request dropped for its passed deadline is no server error"
        );
        for (status, exit_code, expected) in cases {
            assert_eq!(result(status, exit_code), expected, "{status}");
        }
        let note = Note::default();
        note.refused(["gap", "credential", "credential"]);
        let refused = printed(&line(
            Door::Tailnet,
            &facts(&note),
            Some("record put"),
            Some((StatusCode::UNPROCESSABLE_ENTITY, None)),
            0,
        ));
        assert_eq!(
            refused.get("refusals"),
            Some(&serde_json::json!(["gap", "credential", "credential"]))
        );
        assert_eq!(
            refused.get("response_bytes"),
            Some(&serde_json::Value::Null)
        );
        let unanswered = printed(&line(
            Door::Tailnet,
            &facts(&note),
            Some("record put"),
            None,
            1500,
        ));
        for (field, value) in [
            ("result", serde_json::json!("unanswered")),
            ("status", serde_json::Value::Null),
            ("response_bytes", serde_json::Value::Null),
            ("severity", serde_json::json!("WARNING")),
            ("duration_ms", serde_json::json!(1500)),
        ] {
            assert_eq!(unanswered.get(field), Some(&value), "{unanswered}");
        }
        assert_eq!(
            severity(StatusCode::INTERNAL_SERVER_ERROR),
            "ERROR",
            "a server error is an error"
        );
        let deferred = Note::default();
        deferred.deferred();
        let line = printed(&line(
            Door::Tailnet,
            &facts(&deferred),
            Some("record put"),
            Some((StatusCode::SERVICE_UNAVAILABLE, None)),
            0,
        ));
        assert_eq!(line.get("result"), Some(&serde_json::json!("deferred")));
        assert_eq!(
            line.get("severity"),
            Some(&serde_json::json!("WARNING")),
            "a handover is no server error"
        );
    }

    /// `/v1/ready` is logged as `ready`, and its `503` while the copy still builds its index is a
    /// warning with the status's class, not a server error: a startup probe asks it at every
    /// start. The same `503` without the mark is filed as any other server error.
    #[test]
    fn a_ready_probe_of_a_starting_copy_is_a_warning() {
        assert_eq!(route_command(READY_ROUTE), Some("ready"));
        let starting = Note::default();
        starting.starting();
        let unavailable = Some((StatusCode::SERVICE_UNAVAILABLE, None));
        let marked = printed(&line(
            Door::IdentityToken,
            &facts(&starting),
            Some("ready"),
            unavailable,
            0,
        ));
        let unmarked = printed(&line(
            Door::IdentityToken,
            &facts(&Note::default()),
            Some("ready"),
            unavailable,
            0,
        ));
        for (field, value) in [
            ("command", serde_json::json!("ready")),
            ("result", serde_json::json!("unavailable")),
            ("severity", serde_json::json!("WARNING")),
        ] {
            assert_eq!(marked.get(field), Some(&value), "{marked}");
        }
        assert_eq!(
            unmarked.get("severity"),
            Some(&serde_json::json!("ERROR")),
            "{unmarked}"
        );
    }
}
