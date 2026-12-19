//! `/v1/command`: run one allowlisted read command and answer with what it printed.

use std::cell::Cell;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use clap::CommandFactory as _;
use serde_json::json;

use super::identity::Allowed;
use super::request_log::Note;
use super::{abandoned, dropped, window_count, Deadline, Following, Listener, Shared};
use crate::cli::{self, Remote};
use crate::context::Context;
use crate::context_source::{self, Scope, WindowContext};
use crate::eligibility::report::Inputs;
use crate::git::Repo;
use crate::output::{Outcome, Sink};
use crate::protocol::{self, Captured, CommandRequest, Draft};
use crate::redact::one_line;
use crate::remote::{flags_of, global_flag, Global};
use crate::tree::Doc;
use crate::unit::ContextAccess;

/// The first words of the commands a remote caller may run.
///
/// Whether one of them runs is [`cli::Command::remote`]'s answer for the parsed command; this
/// list is what turns a first word no remote caller may use into a refusal before clap is
/// asked, rather than clap's usage error. `record` is here for `record show`: `record put` and
/// `record rm` parse as writes and are refused.
const ALLOWED: &[&str] = &[
    "rules", "sweep", "search", "dossier", "open", "resolve", "cite", "delta", "marker", "pending",
    "record", "eligible", "thread",
];

/// Runs one command against a loaded tree and captures what it would have printed. A
/// `thread --unit` says of the context source what `unit_context` allows.
///
/// It reports through [`cli::run_reported`], the policy the binary itself uses, so a remote
/// caller sees the same text, on the same stream, with the same exit code as a local run.
#[must_use]
pub fn run_captured(
    argv: &[String],
    drafts: Vec<Draft>,
    context: &Context,
    unit_context: ContextAccess,
) -> Captured {
    let drafts: Vec<Doc> = drafts
        .into_iter()
        .map(|draft| Doc::from_text(PathBuf::from(draft.path), draft.content))
        .collect();
    captured(argv, move |parsed, sink| {
        cli::run_loaded_with(parsed, context, &drafts, unit_context, sink)
    })
}

/// Runs `argv` with `run`, reported as [`cli::run_reported`] reports any command, and captures
/// what it printed.
fn captured(
    argv: &[String],
    run: impl FnOnce(&cli::Cli, &mut Sink<'_>) -> anyhow::Result<Outcome>,
) -> Captured {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let exit_code = cli::run_reported(
        std::iter::once("ctx").chain(argv.iter().map(String::as_str)),
        &mut Sink::new(&mut stdout, &mut stderr),
        run,
    );
    Captured {
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        exit_code,
    }
}

/// What a `thread --unit` of `key` may say of the context source, for the caller `email`, read
/// before the command takes the tree for its unit: the program runs without the tree, as
/// `/v1/context` runs it, so a slow context source holds up no other request. A caller
/// `context_source.callers` does not name gets no answer. `None` when the request's deadline
/// passed while it waited for the tree.
///
/// # Errors
///
/// Returns an error when the tree cannot be taken or `context_source.callers` cannot be read.
fn unit_context(
    shared: &Shared,
    key: &str,
    email: &str,
    deadline: Option<Deadline>,
) -> anyhow::Result<Option<ContextAccess>> {
    let prepared = {
        let context = shared.tree()?;
        if deadline.is_some_and(Deadline::passed) {
            return Ok(None);
        }
        let Some(source) = &context.config.context_source else {
            return Ok(Some(ContextAccess::Given(None)));
        };
        if !Allowed::callers(&source.callers)?.admits(email) {
            return Ok(Some(ContextAccess::Withheld));
        }
        context_source::scope::prepare(
            &context,
            Scope::Thread(key),
            context_source::Limits::default(),
        )
    };
    let label = Scope::Thread(key).label();
    let answer = match prepared {
        Ok(Some(prepared)) => context_source::read(prepared),
        Ok(None) => WindowContext::empty(&label),
        // The unit itself says what is wrong with a thread it cannot read; the context of one
        // is only unavailable.
        Err(error) => {
            let mut answer = WindowContext::empty(&label);
            answer.unavailable = Some(one_line(&format!("{error:#}")));
            answer
        }
    };
    Ok(Some(ContextAccess::Given(Some(answer))))
}

/// Answers `POST /v1/command`. What the request log says of it goes in `note`.
pub async fn command(
    State(listener): State<Listener>,
    Extension(note): Extension<Note>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let shared = &listener.shared;
    let caller = match listener.caller(&headers).await {
        Ok(caller) => {
            note.caller(&caller);
            caller
        }
        Err(error) => {
            return error_response(shared, StatusCode::UNAUTHORIZED, &format!("{error:#}"))
        }
    };
    let arrived = note.arrived().unwrap_or_else(Instant::now);
    let deadline = match deadline_of(&headers, arrived) {
        Ok(deadline) => deadline,
        Err(why) => return error_response(shared, StatusCode::BAD_REQUEST, &why),
    };
    let request: CommandRequest = match serde_json::from_slice(&body) {
        Ok(request) => request,
        Err(error) => {
            return error_response(
                shared,
                StatusCode::BAD_REQUEST,
                &format!("invalid request: {error}"),
            )
        }
    };
    let parsed = cli::parse_argv(&request.argv).ok();
    describe(&request.argv, parsed.as_ref(), &note);
    if let Err(message) = allowed(&request.argv, parsed.as_ref()) {
        return error_response(shared, StatusCode::BAD_REQUEST, &message);
    }
    let record_text = parsed.as_ref().is_some_and(shows_a_record);
    let unit = parsed.as_ref().and_then(|parsed| match &parsed.command {
        cli::Command::Thread {
            unit: Some(key), ..
        } => Some(key.clone()),
        _ => None,
    });
    // Held until this handler ends: hyper drops the handler of a request whose client hung up,
    // and with it this, which tells the command its client has gone.
    let (waiting, _present) = Waiting::until(deadline);
    // The index this copy builds as it comes up is read by `resolve`, `cite verify` and the
    // mentions an answer carries, and a command that took the tree and then waited for that
    // build would hold it, so every later command waited too. The wait is here instead,
    // before the tree is taken. A command whose client gave up in either wait is dropped.
    shared.index_ready().await;
    if waiting.gave_up() {
        return dropped(shared, protocol::COMMAND_ROUTE);
    }
    let running = Arc::clone(shared);
    let ran = tokio::task::spawn_blocking(move || {
        run_held(
            &running,
            request,
            parsed.as_ref(),
            unit.as_deref(),
            &caller.email,
            &waiting,
        )
    })
    .await;
    match ran {
        Ok(Ok(Ran::Dropped)) => dropped(shared, protocol::COMMAND_ROUTE),
        Ok(Ok(Ran::Stopped)) => abandoned(shared, protocol::COMMAND_ROUTE),
        // What the command printed can quote the server's own paths, in an error or in its
        // output alike, so both streams go out with those named by their placeholders. The one
        // exception is what a `record show` that succeeded printed: that is a record of the
        // tree, which a cycle writes back whole, so a placeholder in it would change the
        // record. It names nothing the tree does not already hold.
        Ok(Ok(Ran::Answered(captured))) => {
            note.exit_code(captured.exit_code);
            (
                StatusCode::OK,
                Json(Captured {
                    stdout: if record_text && captured.exit_code == 0 {
                        captured.stdout
                    } else {
                        shared.hide_paths(&captured.stdout)
                    },
                    stderr: shared.hide_paths(&captured.stderr),
                    exit_code: captured.exit_code,
                }),
            )
                .into_response()
        }
        Ok(Err(error)) => error_response(
            shared,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("{error:#}"),
        ),
        Err(error) => error_response(
            shared,
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("running the command failed: {error}"),
        ),
    }
}

/// The deadline of one command: the one its request names ([`Deadline::of`]), or, when it names
/// none, [`protocol::REQUEST_TIMEOUT`] after it `arrived`. A client older than the deadline
/// header names none, and stops waiting after that time all the same, so a command run past it
/// runs for nobody.
///
/// # Errors
///
/// Returns why the request names no one deadline, which the caller is answered with.
fn deadline_of(headers: &HeaderMap, arrived: Instant) -> Result<Option<Deadline>, String> {
    Ok(Deadline::of(headers, arrived)?
        .or_else(|| Deadline::after(arrived, protocol::REQUEST_TIMEOUT)))
}

/// Whether the client of one command still waits for its answer. It stops waiting when the
/// command's deadline passes, or when it hangs up, which drops the handler's [`Present`].
#[derive(Clone)]
struct Waiting {
    deadline: Option<Deadline>,
    gone: Arc<AtomicBool>,
}

impl Waiting {
    /// A client that waits until `deadline`, and the guard its handler holds while it runs.
    fn until(deadline: Option<Deadline>) -> (Self, Present) {
        let gone = Arc::new(AtomicBool::new(false));
        let present = Present(Arc::clone(&gone));
        (Self { deadline, gone }, present)
    }

    /// Whether the client has stopped waiting.
    fn gave_up(&self) -> bool {
        self.deadline.is_some_and(Deadline::passed) || self.gone.load(Ordering::SeqCst)
    }
}

/// Held by a command's handler, and dropped with it: hyper drops the handler of a request
/// whose client hung up, and then this says the client has gone. A handler that answers drops
/// it too, once the command is over and nothing asks any more.
struct Present(Arc<AtomicBool>);

impl Drop for Present {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// How a command the server took up ended.
enum Ran {
    /// Its client gave up while it waited for the tree, so it did nothing.
    Dropped,
    /// It stopped part-way, because its client gave up while it ran.
    Stopped,
    /// It ran to its end, and printed this.
    Answered(Captured),
}

/// Runs one command once it holds the tree, unless its client gave up while it waited.
///
/// A `thread --unit` of `unit` first reads what the context source may say of it for the
/// caller `email` ([`unit_context`]), before it takes the tree. A command that reads no record
/// of the tree ([`reads_no_record`]) takes what it reads of it and gives the tree back before it
/// reads the share, which can take minutes, so no write and no other command waits for that. It
/// asks `waiting` before each window it reads, and stops once its client gave up. Every other
/// command holds the tree to its end.
fn run_held(
    shared: &Shared,
    request: CommandRequest,
    parsed: Option<&cli::Cli>,
    unit: Option<&str>,
    email: &str,
    waiting: &Waiting,
) -> anyhow::Result<Ran> {
    let access = match unit {
        Some(key) => match unit_context(shared, key, email, waiting.deadline)? {
            Some(access) => access,
            None => return Ok(Ran::Dropped),
        },
        None => ContextAccess::Withheld,
    };
    let tree = shared.tree()?;
    if waiting.gave_up() {
        return Ok(Ran::Dropped);
    }
    let Some(inputs) = parsed.and_then(|parsed| reads_no_record(parsed, &tree)) else {
        return Ok(Ran::Answered(run_captured(
            &request.argv,
            request.drafts,
            &tree,
            access,
        )));
    };
    drop(tree);
    let stopped = Cell::new(false);
    let gave_up = || {
        let gone = waiting.gave_up();
        if gone {
            stopped.set(true);
        }
        gone
    };
    let captured = captured(&request.argv, |parsed, sink| {
        cli::run_eligible_from(parsed, inputs, &gave_up, sink)
    });
    Ok(if stopped.get() {
        Ran::Stopped
    } else {
        Ran::Answered(captured)
    })
}

/// What `parsed` reads of the loaded tree, when it reads no record of it, so it runs with the
/// tree given back; `None` for a command that reads the tree.
///
/// `ctx eligible` reads the rule and the read-time exclusion the tree's `ctx.toml` configures,
/// and then the windows of its data directory: every window of a range, which over a whole
/// share took minutes. The windows are the fetch's, which writes them under its own lease and
/// never under this copy's tree, so holding the tree while they are read kept nothing still.
fn reads_no_record(parsed: &cli::Cli, context: &Context) -> Option<anyhow::Result<Inputs>> {
    parsed
        .command
        .reads_no_record()
        .then(|| Inputs::of(context))
}

/// What the request log says of a command: its name, the record a `record show`, `record put`
/// or `record rm` names, and the length of what a search looks for, never its words.
fn describe(argv: &[String], parsed: Option<&cli::Cli>, note: &Note) {
    match parsed.map(|parsed| &parsed.command) {
        // An external subcommand's name is whatever the caller wrote.
        Some(cli::Command::External(_)) => {}
        Some(command) => {
            note.command(command.name());
            match command {
                cli::Command::Search { query, .. } => note.query(query),
                cli::Command::Dossier { entity, .. } => note.query(entity),
                cli::Command::Record {
                    command:
                        cli::RecordCommand::Show { path }
                        | cli::RecordCommand::Put {
                            path: Some(path), ..
                        }
                        | cli::RecordCommand::Rm { path, .. },
                } => note.path(path),
                _ => {}
            }
        }
        None => {
            if let Some(name) = refused_name(argv) {
                note.command(name);
            }
        }
    }
}

/// The name of a command clap refused, made of names clap holds and nothing the caller wrote:
/// its first word, when a remote caller may run that command, and the subcommand after it when
/// clap knows one by that word, so `record show x --bogus` is `record show`. No path or query
/// length is read from an argv clap refused.
fn refused_name(argv: &[String]) -> Option<String> {
    let mut words = argv
        .iter()
        .map(String::as_str)
        .filter(|word| global_flag(word).is_none());
    let first = words.next().filter(|word| ALLOWED.contains(word))?;
    let commands = cli::Cli::command();
    let group = commands.find_subcommand(first)?;
    let subcommand = words
        .next()
        .and_then(|word| group.find_subcommand(word))
        .map(|subcommand| format!("{first} {}", subcommand.get_name()));
    Some(subcommand.unwrap_or_else(|| first.to_owned()))
}

/// Whether a parsed command is a `record show`, whose output, when it succeeds, is a record of
/// the tree.
fn shows_a_record(parsed: &cli::Cli) -> bool {
    matches!(
        parsed.command,
        cli::Command::Record {
            command: cli::RecordCommand::Show { .. }
        }
    )
}

/// What `/healthz` answers with.
#[derive(Clone, Debug)]
pub struct Health {
    head: String,
    windows: usize,
    /// Empty when this copy can still take the remote's work and its own writes.
    wedged: String,
}

/// Answers `GET /healthz`.
///
/// A copy whose clone cannot be the start of a write answers 503, not 200: a rebase left in
/// progress, a clone and a remote that have each moved on, or a clone `ctx` made that holds a
/// commit the remote does not have. From those states every write fails or would publish what
/// nobody checked, and the follow loop stops seeing merges, while the process is alive and
/// answering: a probe that only looked at the process would leave a copy serving a tree that
/// is going stale. The check is local — the follow loop is what talks to the remote — so a
/// probe costs no network call.
///
/// How the follow loop is doing is in `following`: `ok`, and while it fails, `since` and
/// `error`. A failing loop keeps the answer 200. It fails when the remote or GitHub cannot be
/// reached or will not mint a token, and a restart fixes neither: a copy that cannot reach
/// the remote at start cannot clone at all, so restarting it would stop it serving the tree it
/// has. The field is what a monitor reads.
///
/// Every answer says the protocol version the server speaks in `protocol`, as every answer of
/// the server names it in a header ([`protocol::VERSION`]), whatever its status: a wedged copy
/// still speaks one.
///
/// The probe is open to anyone who reaches the port, so what it says about a failure is fixed
/// words. Why the loop or the check fails — a URL, a repository, what GitHub or git answered —
/// goes to the server's log.
///
/// A check that fails answers 503 as well, as an unusable clone does: a clone git cannot open,
/// for any reason but there being no repository at all, is one no write can start from and no
/// merge reaches.
///
/// A probe never waits for the tree lock. A write or a follow pass holds it for as long as
/// git takes: each call to the remote up to its limit (`git::NETWORK_TIMEOUT`), and local work
/// such as a commit, a rebase or a fast-forward with no limit, as long as the disk takes. A
/// probe that waited behind it could time out and restart a copy that was only busy. While the
/// lock is held the probe answers from the last check it made, with `"busy": true`. The server
/// makes the first check before it binds a port, so there is always one to answer from.
pub async fn healthz(State(listener): State<Listener>) -> Response {
    let shared = listener.shared.clone();
    let following = following_json(&shared.following());
    let health = tokio::task::spawn_blocking(move || -> anyhow::Result<(Health, bool)> {
        let Some(context) = shared.try_tree()? else {
            return Ok((shared.last_health(), true));
        };
        let health = check_health(&context)?;
        shared.remember_health(health.clone());
        Ok((health, false))
    })
    .await;
    match health {
        Ok(Ok((health, busy))) if health.wedged.is_empty() => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "busy": busy,
                "head": health.head,
                "windows": health.windows,
                "following": following,
                "protocol": protocol::VERSION,
            })),
        )
            .into_response(),
        Ok(Ok((health, busy))) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "busy": busy,
                "head": health.head,
                "windows": health.windows,
                "error": health.wedged,
                "following": following,
                "protocol": protocol::VERSION,
            })),
        )
            .into_response(),
        Ok(Err(error)) => {
            eprintln!(
                "the health check failed: {}",
                one_line(&format!("{error:#}"))
            );
            unchecked(&following)
        }
        Err(error) => {
            eprintln!("the health check stopped: {}", one_line(&error.to_string()));
            unchecked(&following)
        }
    }
}

/// Answers `GET /v1/protocol` ([`protocol::PROTOCOL_ROUTE`]): the protocol version the server
/// speaks, in `protocol`, and nothing else. Like `/healthz` it takes no identity and touches no
/// tree, so a caller reads the version whatever state the copy is in. It is the one a caller on
/// Cloud Run reads: on a `run.app` URL Cloud Run's front end answers `/healthz` itself.
pub async fn protocol_version() -> Json<serde_json::Value> {
    Json(json!({ "protocol": protocol::VERSION }))
}

/// What `following.error` says while the follow loop fails.
const FOLLOW_FAILING: &str = "the follow loop is failing; the server's log says why";

/// What `/healthz` says when the check itself failed.
const CHECK_FAILED: &str = "the health check failed; the server's log says why";

/// The answer to a probe whose check failed: 503, as for a clone no write can start from.
fn unchecked(following: &serde_json::Value) -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        Json(json!({
            "ok": false,
            "error": CHECK_FAILED,
            "following": following,
            "protocol": protocol::VERSION,
        })),
    )
        .into_response()
}

/// The follow loop's state, as `/healthz` reports it.
fn following_json(following: &Following) -> serde_json::Value {
    match following.failing_since {
        None => json!({ "ok": true }),
        Some(since) => json!({
            "ok": false,
            "since": since.to_rfc3339(),
            "error": FOLLOW_FAILING,
        }),
    }
}

/// Checks the loaded tree's clone and counts its windows.
pub(super) fn check_health(context: &Context) -> anyhow::Result<Health> {
    let repo = Repo::open_optional(&context.tree.root)?;
    let head = repo
        .as_ref()
        .and_then(|repo| repo.head().ok())
        .unwrap_or_default();
    let wedged = match repo {
        Some(repo) => repo.wedged()?.unwrap_or_default().to_owned(),
        None => String::new(),
    };
    Ok(Health {
        head,
        windows: window_count(context)?,
        wedged,
    })
}

/// What a remote caller whose `cite verify` names no file is answered, with `400`.
const WHOLE_TREE_VERIFY: &str = "cite verify with no file checks every record and holds this \
                                 server's tree for minutes; name the records to check: ctx cite \
                                 verify <path>…";

/// Checks a command is one a remote caller may run, before the tree is touched. `parsed` is
/// what clap made of `argv`, when it parses.
///
/// A command that does not parse passes this check: `run_captured` reports the parse error
/// the way the command line does, with the same text and the same exit code.
///
/// The name alone does not decide it. A caller the server admits holds no write lease and
/// owns none of the files a write touches, so only a command [`cli::Command::remote`] calls a
/// read runs here: `delta` reads, `delta --write` replaces the newest window's files and is
/// refused.
fn allowed(argv: &[String], parsed: Option<&cli::Cli>) -> Result<(), String> {
    if argv.is_empty() {
        return Err("argv is empty".to_owned());
    }
    if flags_of(argv).any(|argument| global_flag(argument) == Some(Global::Memory)) {
        return Err("--memory names the server's own tree and cannot be set remotely".to_owned());
    }
    let first = command_name(argv).ok_or_else(|| "argv names no command".to_owned())?;
    if !ALLOWED.contains(&first) {
        return Err(format!("{first} is not a remote command"));
    }
    let Some(parsed) = parsed else {
        return Ok(());
    };
    match parsed.command.remote() {
        // A verify that names no file checks every record and holds the one tree lock every
        // command, write and follow pass takes for minutes, while the server already checks the
        // quotes of each record a write changes. The whole-tree check is the server's own
        // nightly audit (`ctx serve --cite-audit-hour`).
        Remote::Forward
            if matches!(
                &parsed.command,
                cli::Command::Cite {
                    command: cli::CiteCommand::Verify { files, .. }
                } if files.is_empty()
            ) =>
        {
            Err(WHOLE_TREE_VERIFY.to_owned())
        }
        Remote::Forward => Ok(()),
        Remote::Put { .. }
        | Remote::PutBatch { .. }
        | Remote::Rm { .. }
        | Remote::Change { .. }
        | Remote::MarkerAdvance { .. }
        | Remote::MarkerPage { .. } => Err(format!(
            "{} writes, and has its own endpoint: records go to /v1/records/put, \
             /v1/records/put-batch, /v1/records/delete and /v1/records/change, the marker to \
             /v1/marker/advance and a page of the window after it to /v1/marker/page",
            parsed.command.name()
        )),
        Remote::Context { .. } => Err(
            "context has its own endpoint, GET /v1/windows/{id}/context, which only the callers \
             context_source.callers names may read"
                .to_owned(),
        ),
        Remote::Protocol => Err(
            "protocol asks the server's own /v1/protocol, which names the server's protocol \
             version"
                .to_owned(),
        ),
        Remote::Settle(_) => Err(
            "settle runs on its caller, which reads and writes through the server's own routes"
                .to_owned(),
        ),
        Remote::Local => Err(format!(
            "`{}` is not a remote command: a remote caller holds no write lease, and this one \
             changes files the fetch job owns or is the server's own work",
            argv.join(" ")
        )),
    }
}

/// The command's first word. A global flag may stand before it — `ctx --json pending` is what
/// a caller writes — so it is the first argument that is not one.
fn command_name(argv: &[String]) -> Option<&str> {
    flags_of(argv)
        .find(|argument| global_flag(argument).is_none())
        .map(String::as_str)
}

/// The body of every error answer the server gives: `{"error": <message>}`, with the server's
/// own directories named by their placeholders ([`Shared::hide_paths`]). This is where an
/// error leaves the server, so it is the one place they are taken out.
pub(super) fn error_response(shared: &Shared, status: StatusCode, message: &str) -> Response {
    (status, Json(json!({ "error": shared.hide_paths(message) }))).into_response()
}

/// The grammar this file's allowlist and the CLI let a remote caller send, kept for each protocol
/// version: a test-only module, since nothing but its snapshot check renders it.
#[cfg(test)]
mod grammar;

/// A command that reads the share does so without the tree, and one whose caller gave up stops.
#[cfg(test)]
mod tree_lock_tests;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use axum::http::{HeaderMap, HeaderValue};

    use super::{allowed, command_name, deadline_of, Deadline};
    use crate::{cli, protocol};

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    /// `allowed` for `words`, parsed as the server parses a request.
    fn answer(words: &[&str]) -> Result<(), String> {
        let argv = argv(words);
        allowed(&argv, cli::parse_argv(&argv).ok().as_ref())
    }

    /// A command whose request names no deadline, as a client older than the header sends it,
    /// is held to the request timeout every client waits: that client gives up then all the same.
    /// One that names a deadline is held to it.
    #[test]
    fn a_command_naming_no_deadline_is_held_to_the_request_timeout() -> Result<(), String> {
        let now = Instant::now();
        let ago = |wait: Duration| {
            now.checked_sub(wait)
                .ok_or_else(|| "the clock started too recently for this test".to_owned())
        };
        let passed = |headers: &HeaderMap, arrived: Instant| -> Result<bool, String> {
            Ok(deadline_of(headers, arrived)?.is_some_and(Deadline::passed))
        };
        let none = HeaderMap::new();
        let mut named = HeaderMap::new();
        named.insert(protocol::DEADLINE_HEADER, HeaderValue::from_static("1000"));

        assert!(
            passed(
                &none,
                ago(protocol::REQUEST_TIMEOUT + Duration::from_secs(1))?
            )?,
            "a command that named no deadline was still wanted past the request timeout"
        );
        assert!(!passed(&none, now)?);
        assert!(passed(&named, ago(Duration::from_secs(2))?)?);
        assert!(!passed(&named, now)?);
        Ok(())
    }

    /// A `cite verify` that names no file checks every record and holds the tree for minutes,
    /// so a remote caller is refused it and told to name the records; one that names a file
    /// runs as before.
    #[test]
    fn a_remote_cite_verify_naming_no_file_is_refused() {
        for words in [
            &["cite", "verify"][..],
            &["--json", "cite", "verify"],
            &["cite", "verify", "--json"],
            &["cite", "verify", "--live"],
            &["cite", "verify", "--"],
        ] {
            let refusal = answer(words)
                .err()
                .unwrap_or_else(|| format!("{words:?} was allowed"));
            assert!(
                refusal.contains("cite verify") && refusal.contains("ctx cite verify <path>"),
                "{words:?}: the refusal does not name cite verify and ask for paths: {refusal}"
            );
        }
        assert_eq!(answer(&["cite", "verify", "decisions/x.md"]), Ok(()));
        assert_eq!(
            answer(&["--json", "cite", "verify", "--", "decisions/x.md"]),
            Ok(())
        );
    }

    /// A word after `--` is the command's own, never a flag: a search for `--memory=x` is a
    /// search, not a caller naming the server's tree. Before `--`, `--memory` is still refused,
    /// and the command's name is still the first word that is no global flag.
    #[test]
    fn the_words_after_the_separator_are_not_read_as_flags() {
        assert_eq!(
            allowed(&argv(&["search", "--json", "--", "--memory=x"]), None),
            Ok(())
        );
        assert_eq!(
            allowed(&argv(&["--memory=x", "search"]), None),
            Err("--memory names the server's own tree and cannot be set remotely".to_owned())
        );
        assert_eq!(
            command_name(&argv(&["--content-net", "search"])),
            Some("search")
        );
    }
}
