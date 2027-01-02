//! Remote mode: `ctx` talks to the one server that holds the graph.
//!
//! An agent anywhere reads through `/v1/command` and writes through the record endpoints, so
//! no session needs a clone, a store, or a source credential. Who the caller is depends on
//! where it runs: a Kubernetes pod impersonates a service account, anything else inside Google
//! Cloud takes an identity token from the metadata server, and a dev box reaches the server
//! over the tailnet, where Tailscale itself says who is calling.

use std::cell::Cell;
use std::io::Write as _;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::cli::{CiteCommand, Cli, Command, Remote};
use crate::config::UserConfig;
use crate::credentials;
use crate::marker;
use crate::output::{self, Outcome, Sink};
use crate::protocol::{
    self, Captured, ChangeRequest, CommandRequest, Committed, DeleteFile, DeleteRequest, Draft,
    MarkerRequest, MarkerResponse, PageRequest, PageResponse, PutBatchRequest, PutRequest,
    RecordFile, Refused, Stale, ABSENT, CHANGE_ROUTE, COMMAND_ROUTE, DELETE_ROUTE, MARKER_ROUTE,
    PAGE_ROUTE, PUT_BATCH_ROUTE, PUT_ROUTE, STALE_RECORD,
};
use crate::redact;
use crate::session_id;

pub mod failure;
pub use self::failure::{Cause, Failure, Status};

/// The default endpoint of Google's IAM credentials API.
const IAM_CREDENTIALS: &str = "https://iamcredentials.googleapis.com";

/// A flag `ctx` takes whatever command it is running, and may be written before the command
/// name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Global {
    /// `--memory <path>` or `--memory=<path>`: which tree to act on.
    Memory,
    /// `--json`: emit the output envelope instead of prose.
    Json,
    /// `--content-net`: apply the deployment's content exclusions.
    ContentNet,
}

/// The global flag this one argument is.
///
/// Two places act on these flags and have to agree about them: the client, which moves the
/// flags that travel after the command name, and the server, which reads the command name out
/// of the argv it is handed and refuses a tree named there. Written out twice, the two drifted
/// — the server's own guard caught `--memory` but not `--memory=<path>` — so they read it here.
#[must_use]
pub fn global_flag(argument: &str) -> Option<Global> {
    match argument.split_once('=').map_or(argument, |(name, _)| name) {
        "--memory" => Some(Global::Memory),
        "--json" if argument == "--json" => Some(Global::Json),
        "--content-net" if argument == "--content-net" => Some(Global::ContentNet),
        _ => None,
    }
}

/// The arguments a flag may be read out of: those before the first `--`. After it clap reads
/// every word as the command's own, so `search -- --memory=x` searches for that text and names
/// no tree. The client and the server read flags only here, as they read each one with
/// [`global_flag`].
pub fn flags_of(argv: &[String]) -> impl Iterator<Item = &String> {
    argv.iter().take_while(|argument| *argument != "--")
}

/// The ctx server, as a client sees it.
pub struct Client {
    base: String,
    http: reqwest::blocking::Client,
    token: Option<Bearer>,
    session: Option<String>,
    /// How long the client waits for each answer: its request timeout ([`request_timeout`]).
    timeout: Duration,
    /// How it sends again a request that is safe to send again.
    retry: Retry,
}

enum Bearer {
    /// An identity token minted for `origin`, kept until the server answers `401` to it: a token
    /// lasts an hour, and a client may outlive it ([`Client::carried`]).
    Minted {
        origin: String,
        token: Mutex<String>,
    },
    Projected(std::path::PathBuf),
}

/// How long, from when a client is built or its budget last started anew
/// ([`Client::restart_budget`]), it goes on sending again a request that is safe to send again, in
/// a release build. A server copy that starts answers no request until its record
/// index is built, which took 7 to 13 minutes in production, and a restart leaves no other copy to
/// answer meanwhile.
const RETRY_BUDGET: Duration = Duration::from_mins(15);

/// The pause before a request is first sent again after no answer or a gateway's, in a release
/// build. It doubles at each send, to at most [`LONGEST_PAUSE`] times itself.
const FIRST_PAUSE: Duration = Duration::from_secs(5);

/// [`protocol::REQUEST_TIMEOUT`], how long a client waits for one answer before it gives up in a
/// release build, or in a debug build `CTX_TEST_REQUEST_TIMEOUT_MS` ([`test_setting`]).
fn request_timeout() -> Duration {
    test_setting("CTX_TEST_REQUEST_TIMEOUT_MS", protocol::REQUEST_TIMEOUT)
}

/// `standard`, or in a debug build, which only the tests run, the milliseconds `variable`
/// names, so a test of a timeout or of the resend budget takes seconds rather than minutes; a
/// release build reads no such setting.
fn test_setting(variable: &str, standard: Duration) -> Duration {
    if !cfg!(debug_assertions) {
        return standard;
    }
    std::env::var(variable)
        .ok()
        .and_then(|milliseconds| milliseconds.trim().parse().ok())
        .map_or(standard, Duration::from_millis)
}

/// [`RETRY_BUDGET`], or in a debug build `CTX_TEST_RETRY_BUDGET_MS` ([`test_setting`]).
fn retry_budget() -> Duration {
    test_setting("CTX_TEST_RETRY_BUDGET_MS", RETRY_BUDGET)
}

/// [`FIRST_PAUSE`], or in a debug build `CTX_TEST_RETRY_PAUSE_MS` ([`test_setting`]).
fn first_pause() -> Duration {
    test_setting("CTX_TEST_RETRY_PAUSE_MS", FIRST_PAUSE)
}

/// How many times the first pause the longest pause is: 60 s after a first pause of 5 s.
const LONGEST_PAUSE: u32 = 12;

/// How a client sends again a request that is safe to send again ([`Resend::Again`]): after
/// each pause, while the send would start inside `budget` of `since`, when the client was
/// built or its budget last started anew ([`Client::restart_budget`]). One command's protocol ask
/// and its request share that budget. A send started inside it still waits its own request
/// timeout.
struct Retry {
    since: Cell<Instant>,
    budget: Duration,
    /// The part of `budget` a send may start in: all of it, 1, unless the budget was started anew
    /// with less.
    share: Cell<u32>,
    first: Duration,
}

impl Retry {
    /// The pauses before each send again of one request.
    fn pauses(&self) -> Pauses {
        Pauses {
            next: self.first,
            longest: self.first.saturating_mul(LONGEST_PAUSE),
        }
    }
}

/// The pauses before each send again of one request after no answer or a gateway's: the first
/// pause, doubled at each send to at most the longest.
struct Pauses {
    next: Duration,
    longest: Duration,
}

impl Pauses {
    /// The pause before the next send again: the one this call returns, doubled for the call
    /// after it, to at most the longest.
    fn next(&mut self) -> Duration {
        let pause = self.next;
        self.next = self.next.saturating_mul(2).min(self.longest);
        pause
    }
}

/// Whether an answer, its `status` and its body `text`, is one a gateway in front of the server
/// gives in its place while no server copy answers: a `502`, `503` or `504`, which Cloud Run's
/// front end answers while no copy is up, and a `429` or a `500` whose body is not JSON, which it
/// answers when it has no instance free to take the request. The server answers `503` and `504`
/// too, for a request it did nothing with or one whose outcome it cannot tell, after which a
/// request safe to send again may be sent again as well; it answers every `500` of its own in
/// JSON, for a request it could not carry out, and that one ends the request.
fn gateway(status: reqwest::StatusCode, text: &str) -> bool {
    match status.as_u16() {
        429 | 502..=504 => true,
        500 => serde_json::from_str::<Value>(text).is_err(),
        _ => false,
    }
}

/// What the client does when a request gets no answer, or a gateway's ([`gateway`]).
#[derive(Clone, Copy)]
enum Resend<'a> {
    /// It sends the identical request again after a pause, each pause doubled, until the next
    /// send would start past its budget ([`Retry`]): the request means the same however often
    /// it arrives. A read changes nothing; a fully guarded put or change whose files already hold
    /// what it writes is answered as written, and one whose files a later write left with other
    /// text is refused as stale (a later write that put back the exact text this one read is not
    /// told apart, docs/deployment.md "Rolling a release"); an advance to a window named by its
    /// id moves the marker there or nowhere. A deferral counts against the same budget.
    Again,
    /// It never sends it again, and says the write may still be applied and to read with
    /// `read_with` before sending it again: an unguarded put or delete can replace a later
    /// write, a page record could pass a page, and `marker advance newest` is resolved when
    /// the server runs it. A gateway's answer fails it at once too. Only the deferral of a record
    /// write or a page record, which says the write did nothing, is sent again
    /// ([`Client::answer_write`]).
    Never { read_with: &'a str },
}

/// How the client asks the server's protocol ([`Client::protocol`]).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ask {
    /// Once, whatever it gets: `ctx protocol`, a probe.
    Once,
    /// As a request safe to send again is sent ([`Resend::Again`]): the ask before a request
    /// that needs a protocol, within that request's budget.
    WithinBudget,
}

/// What came of one send.
enum Sent {
    /// An answer arrived whole: its status, the pause a deferral asks for ([`deferral_pause`]),
    /// and its body.
    Answer {
        status: reqwest::StatusCode,
        pause: Option<Duration>,
        text: String,
    },
    /// No answer arrived: the request timed out, its connection failed ([`unanswered`]), or the
    /// connection ended before the answer was read, a body cut off after its status included.
    Lost(reqwest::Error),
    /// The request failed in some other way: a redirect the client refused, or a request it
    /// could not build.
    Failed(reqwest::Error),
}

impl Client {
    /// Builds a client for one server.
    ///
    /// The server is sent every record a caller writes and, inside Google Cloud, the caller's
    /// identity token, so it must be reached over HTTPS, over loopback, or over the tailnet
    /// ([`origin`]); the token must be minted for that server and no other
    /// ([`identity_token`]); and an answer that redirects to another origin is not followed.
    ///
    /// Every request carries `session`, the caller's session id, in
    /// [`session_id::HEADER`]; one that does not [fit](session_id::fits) the header is not
    /// sent. Every request also names the protocol version this client speaks
    /// ([`protocol::VERSION`]) in [`protocol::VERSION_HEADER`], so a server can refuse what
    /// changed since that version rather than misread it.
    ///
    /// # Errors
    ///
    /// Returns an error when the server or its credential configuration is invalid, when the
    /// HTTP client cannot be built, or when the configured token cannot be read or minted.
    pub fn new(base: &str, session: Option<&str>) -> Result<Self> {
        let base = base.trim_end_matches('/');
        let token_file = std::env::var_os("CTX_SESSION_TOKEN_FILE");
        let origin = if token_file.is_some() {
            session_origin(base)?
        } else {
            origin(base)?
        };
        let token = if let Some(path) = &token_file {
            let path = std::path::PathBuf::from(path);
            session_token(&path)?;
            Some(Bearer::Projected(path))
        } else {
            identity_token(&origin)?.map(|token| Bearer::Minted {
                origin: origin.clone(),
                token: Mutex::new(token),
            })
        };
        let base = if token_file.is_some() {
            origin.as_str()
        } else {
            base
        };
        let mut speaks = reqwest::header::HeaderMap::new();
        speaks.insert(
            protocol::VERSION_HEADER,
            reqwest::header::HeaderValue::from(protocol::VERSION),
        );
        let timeout = request_timeout();
        let mut builder = reqwest::blocking::Client::builder()
            .timeout(timeout)
            .default_headers(speaks)
            .redirect(same_origin_redirects(origin.clone(), token_file.is_none()));
        if token_file.is_some() {
            builder = builder
                .https_only(true)
                .no_proxy()
                .retry(reqwest::retry::never());
            if let Some(path) = std::env::var_os("CTX_SESSION_CA_FILE") {
                builder =
                    builder.tls_certs_only(credentials::ca_bundle(std::path::Path::new(&path))?);
            }
        } else if origin.starts_with("http://") {
            // Plain HTTP is taken only to loopback or over the tailnet, whose tunnel carries
            // it. A proxy from `HTTP_PROXY` or `ALL_PROXY` would carry the record and the
            // token outside that tunnel, unencrypted, so plain HTTP goes to the server direct.
            builder = builder.no_proxy();
        }
        Ok(Self {
            base: base.to_owned(),
            http: builder.build().context("building the remote HTTP client")?,
            token,
            session: session
                .filter(|session| session_id::fits(session))
                .map(str::to_owned),
            timeout,
            retry: Retry {
                since: Cell::new(Instant::now()),
                share: Cell::new(1),
                budget: retry_budget(),
                first: first_pause(),
            },
        })
    }

    /// The protocol version the server speaks, as it names it in [`protocol::VERSION_HEADER`]:
    /// first at [`protocol::PROTOCOL_ROUTE`], whatever the status, and after a `404` there that
    /// names none, at `/healthz`, whatever the probe's status: a wedged copy still speaks one.
    ///
    /// `/healthz` alone reached no server on Cloud Run, whose front end answers it on a
    /// `run.app` URL. A server older than [`protocol::PROTOCOL_ROUTE`] answers it `404`, and
    /// from the release that brought the header that `404` names its version, so `/healthz` is
    /// asked only for a server older than the header. That server names none at `/healthz`
    /// either, which is protocol 0. An answer that names none and is not a success, at the
    /// route other than a `404` or at `/healthz`, is not taken for such a server: a proxy or a
    /// load balancer answers like that in the server's place.
    ///
    /// The ask is made once: `ctx protocol` is a probe, which a script repeats until a starting
    /// server answers and checks between two asks that the server still runs. The ask a request
    /// makes before it is sent is part of that request instead ([`Client::too_old_for`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached, names a version that is not a whole
    /// number, or answers with neither a version nor a success.
    pub fn protocol(&self) -> Result<u32> {
        self.asked_protocol(Ask::Once)
    }

    /// [`Client::protocol`], asked as `ask` says.
    fn asked_protocol(&self, ask: Ask) -> Result<u32> {
        let route = protocol::PROTOCOL_ROUTE;
        let (status, named) = self.named_protocol(route, ask)?;
        if let Some(version) = named {
            return Ok(version);
        }
        if status != reqwest::StatusCode::NOT_FOUND {
            bail!(
                "the server answered {status} to {route}, naming no protocol version; the \
                 answer may be a proxy's"
            );
        }
        let health = protocol::HEALTH_ROUTE;
        match self.named_protocol(health, ask)? {
            (_, Some(version)) => Ok(version),
            (probed, None) if probed.is_success() => Ok(0),
            (probed, None) => bail!(
                "the server answered {status} to {route} and {probed} to {health}, naming no \
                 protocol version; the answers may be a proxy's"
            ),
        }
    }

    /// A `GET` of `path`: its status, and the protocol version its answer names in
    /// [`protocol::VERSION_HEADER`], if any. Asked [`Ask::WithinBudget`], a send that gets no
    /// answer, or a gateway's answer ([`gateway`]) that names no version, is sent again
    /// ([`Client::pause_before_resend`]).
    fn named_protocol(&self, path: &str, ask: Ask) -> Result<(reqwest::StatusCode, Option<u32>)> {
        let url = format!("{}{path}", self.base);
        let mut pauses = self.retry.pauses();
        loop {
            let (why, cause) = match self.carried(|| self.http.get(url.as_str()))? {
                Ok(response) => {
                    let status = response.status();
                    let named = response
                        .headers()
                        .get(protocol::VERSION_HEADER)
                        .map(|value| {
                            value
                                .to_str()
                                .ok()
                                .and_then(|text| text.trim().parse().ok())
                                .with_context(|| {
                                    format!(
                                        "the server's {} header ({status}) at {path} is not a \
                                         protocol version",
                                        protocol::VERSION_HEADER
                                    )
                                })
                        })
                        .transpose()?;
                    if named.is_some() || ask == Ask::Once {
                        return Ok((status, named));
                    }
                    // The body tells Cloud Run's `500` from the server's own; one that cannot be
                    // read is not JSON either.
                    let text = response.text().unwrap_or_default();
                    if !gateway(status, &text) {
                        return Ok((status, None));
                    }
                    (
                        format!("the server answered {status}, naming no protocol version"),
                        (Cause::Unavailable, Some(Status::Http(status.as_u16()))),
                    )
                }
                Err(failure) if unanswered(&failure) && ask == Ask::WithinBudget => {
                    let cause = lost(&failure);
                    (format!("{:#}", anyhow::Error::new(failure)), (cause, None))
                }
                Err(failure) => return Err(unreached(&url, failure)),
            };
            self.pause_before_resend(&url, path, &why, pauses.next(), false, cause)?;
        }
    }

    /// Starts the time this client has for sending requests again anew, as one `share`th of
    /// [`RETRY_BUDGET`], for a command that makes many requests: each of its pieces of work then
    /// has time of its own.
    pub fn restart_budget(&self, share: u32) {
        self.retry.since.set(Instant::now());
        self.retry.share.set(share.max(1));
    }

    /// Sends the request `build` makes with what every request carries ([`Client::carrying`]).
    ///
    /// The server carries out no request it answers `401`, a write included. So when it answers so
    /// to a token this client minted, as it does once the token's hour is over, the client mints
    /// one again and sends the request once more with it. When the new token is the same one, the
    /// `401` stands: it is not the token's age that the server refuses.
    ///
    /// # Errors
    ///
    /// Returns an error when a token cannot be read or minted.
    fn carried(
        &self,
        build: impl Fn() -> reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::Result<reqwest::blocking::Response>> {
        let answer = self.carrying(build())?.send();
        let refused = answer
            .as_ref()
            .is_ok_and(|response| response.status() == reqwest::StatusCode::UNAUTHORIZED);
        if refused && self.minted_again()? {
            return Ok(self.carrying(build())?.send());
        }
        Ok(answer)
    }

    /// Mints this client's identity token again, and says whether that gave another one. A client
    /// that mints none has none to renew.
    fn minted_again(&self) -> Result<bool> {
        let Some(Bearer::Minted { origin, token }) = &self.token else {
            return Ok(false);
        };
        let fresh = identity_token(origin).context(
            "the server answered 401 to this client's identity token, and minting another failed",
        )?;
        let mut held = token.lock().unwrap_or_else(PoisonError::into_inner);
        match fresh {
            Some(fresh) if fresh != *held => {
                *held = fresh;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// `request` with the caller's identity token and session, and its deadline in
    /// [`protocol::DEADLINE_HEADER`]: the milliseconds this client will wait for the answer, its
    /// request timeout, which the server counts from when the request reaches it and drops the
    /// request if it has not started it by then. No clock of the client's goes into it, and each
    /// request names the whole timeout, a request sent again too.
    fn carrying(
        &self,
        mut request: reqwest::blocking::RequestBuilder,
    ) -> Result<reqwest::blocking::RequestBuilder> {
        match &self.token {
            Some(Bearer::Minted { token, .. }) => {
                let token = token.lock().unwrap_or_else(PoisonError::into_inner);
                request = request.bearer_auth(&*token);
            }
            Some(Bearer::Projected(path)) => request = request.bearer_auth(session_token(path)?),
            None => {}
        }
        if let Some(session) = &self.session {
            request = request.header(session_id::HEADER, session);
        }
        Ok(request.header(
            protocol::DEADLINE_HEADER,
            self.timeout.as_millis().to_string(),
        ))
    }

    /// Runs one command on the server and returns what it printed. `drafts` are the files on
    /// this machine a `cite verify` names, which the server checks as text.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or refuses the command.
    pub fn command(&self, argv: &[String], drafts: &[Draft]) -> Result<Captured> {
        let (status, value) = self.post(
            COMMAND_ROUTE,
            &CommandRequest {
                argv: argv.to_vec(),
                drafts: drafts.to_vec(),
            },
        )?;
        Failure::decode(
            value,
            Some(Status::Http(status.as_u16())),
            "the server's answer",
        )
    }

    /// Writes one record through the server. With `expect_sha256`, the hash of the record the
    /// writer read or [`protocol::ABSENT`], the server refuses the write as [`Written::Stale`]
    /// when the record no longer is that; it is sent only to a server that checks it.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or the write fails for a reason
    /// other than a check finding or a stale record.
    pub fn put(
        &self,
        path: &str,
        content: &str,
        expect_sha256: Option<&str>,
        session: &str,
    ) -> Result<Written> {
        if expect_sha256.is_some() {
            if let Some(server) = self.too_old_for(protocol::GUARDED_SINCE)? {
                return Ok(Written::ServerTooOld(server));
            }
        }
        let read_with;
        let resend = if expect_sha256.is_some() {
            Resend::Again
        } else {
            read_with = format!("ctx record show {path}");
            Resend::Never {
                read_with: &read_with,
            }
        };
        self.write(
            PUT_ROUTE,
            &PutRequest {
                path: path.to_owned(),
                content: content.to_owned(),
                expect_sha256: expect_sha256.map(str::to_owned),
                session: Some(session.to_owned()),
            },
            resend,
        )
    }

    /// Writes several records through the server in one commit, or none of them. A record
    /// that names `expect_sha256` is guarded as [`Client::put`] guards one.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or the write fails for a reason
    /// other than a check finding or a stale record.
    pub fn put_batch(&self, records: Vec<RecordFile>, session: &str) -> Result<Written> {
        if records.iter().any(|record| record.expect_sha256.is_some()) {
            if let Some(server) = self.too_old_for(protocol::GUARDED_SINCE)? {
                return Ok(Written::ServerTooOld(server));
            }
        }
        let read_with;
        let resend = if records.iter().all(|record| record.expect_sha256.is_some()) {
            Resend::Again
        } else {
            read_with = reads_of(records.iter().map(|record| record.path.as_str()));
            Resend::Never {
                read_with: &read_with,
            }
        };
        self.write(
            PUT_BATCH_ROUTE,
            &PutBatchRequest {
                records,
                session: Some(session.to_owned()),
            },
            resend,
        )
    }

    /// The protocol the server speaks when it is older than `since`, one of the `*_SINCE`
    /// constants of [`protocol`], and so would misread or not have what the request needs.
    /// `None` when the server is new enough. The ask changes nothing and is part of the request
    /// it comes before, so it is sent again within the client's budget, as a request safe to send
    /// again is: a guarded write whose ask failed at once would never reach its own resends.
    fn too_old_for(&self, since: u32) -> Result<Option<u32>> {
        let server = self.asked_protocol(Ask::WithinBudget)?;
        Ok((server < since).then_some(server))
    }

    /// Removes one record through the server. A delete names no hash of what it removes, so
    /// one that gets no answer is never sent again ([`Resend::Never`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or the write fails for a reason
    /// other than a check finding.
    pub fn delete(&self, path: &str, session: &str) -> Result<Written> {
        self.write(
            DELETE_ROUTE,
            &DeleteRequest {
                path: path.to_owned(),
                session: Some(session.to_owned()),
            },
            Resend::Never {
                read_with: &format!("ctx record show {path}"),
            },
        )
    }

    /// Removes records and writes records through the server in one commit, or none of it,
    /// checked as one change: a record a page links goes together with the page's put that takes
    /// the link out. Each delete names the hash of the record its writer read. The change is
    /// sent again after no answer or a gateway's answer only when each put names its expected
    /// hash too ([`Resend::Again`]); it is sent only to a server that takes it
    /// ([`protocol::CHANGED_SINCE`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or the write fails for a reason
    /// other than a check finding or a stale record.
    pub fn change(
        &self,
        deletes: Vec<DeleteFile>,
        puts: Vec<RecordFile>,
        session: &str,
    ) -> Result<Written> {
        if let Some(server) = self.too_old_for(protocol::CHANGED_SINCE)? {
            return Ok(Written::TooOldForChange(server));
        }
        let read_with;
        let resend = if puts.iter().all(|record| record.expect_sha256.is_some()) {
            Resend::Again
        } else {
            read_with = reads_of(
                deletes
                    .iter()
                    .map(|delete| delete.path.as_str())
                    .chain(puts.iter().map(|record| record.path.as_str())),
            );
            Resend::Never {
                read_with: &read_with,
            }
        };
        self.write(
            CHANGE_ROUTE,
            &ChangeRequest {
                deletes,
                puts,
                session: Some(session.to_owned()),
                thread: None,
            },
            resend,
        )
    }

    /// Sends one change stamped with the thread whose extraction made it, so the server writes
    /// the thread's ledger entry; a change with no puts writes only the entry. Every put names
    /// its expected hash, so the change is safe to send again ([`Resend::Again`]): after no
    /// answer, a gateway's answer or a deferral, within the client's budget. A `written` stamp
    /// sent again after its commit landed keeps the entry its first send wrote. It is sent only
    /// to a server that takes the stamp ([`protocol::LEDGER_SINCE`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server is older than the stamp, cannot be reached, or refuses
    /// the change for a reason other than a check finding or a stale record, such as a stamp
    /// the store contradicts.
    pub fn stamped_change(
        &self,
        puts: Vec<RecordFile>,
        session: &str,
        stamp: protocol::ThreadStamp,
    ) -> Result<Stamped> {
        if let Some(server) = self.too_old_for(protocol::LEDGER_SINCE)? {
            bail!(
                "server too old for the thread ledger: it speaks protocol {server}, a stamped \
                 change needs {}; nothing was written",
                protocol::LEDGER_SINCE
            );
        }
        let request = ChangeRequest {
            deletes: Vec::new(),
            puts,
            session: Some(session.to_owned()),
            thread: Some(stamp),
        };
        let (status, value, sent_again) = self.answer_again(CHANGE_ROUTE, &request)?;
        match classify(CHANGE_ROUTE, status, &value, sent_again)? {
            Some(Written::Refused(refused)) => return Ok(Stamped::Refused(refused)),
            Some(Written::Stale(stale)) => return Ok(Stamped::Stale(stale)),
            Some(_) | None => {}
        }
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        let answered: protocol::StampedChange = serde_json::from_value(value).map_err(|error| {
            Failure::error(
                Cause::Malformed,
                Some(Status::Http(status.as_u16())),
                format!("the server answered a stamped change without its ledger entry: {error}"),
            )
        })?;
        Ok(Stamped::Answered(answered))
    }

    /// Moves the agent marker through the server.
    ///
    /// An advance to a window named by its id is sent again while the server defers it, as a
    /// record write is, and after no answer or a gateway's ([`Resend::Again`]). An advance to
    /// `newest` is not: `newest` is resolved when the server moves the marker, and a window
    /// completed during the pause would be passed over unread.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or refuses the window.
    pub fn marker_advance(&self, window: &str, session: &str) -> Result<marker::Marker> {
        let request = MarkerRequest {
            window: window.to_owned(),
            session: Some(session.to_owned()),
        };
        let (status, value) = if window == "newest" {
            let (status, _, value) = self.answer_once(MARKER_ROUTE, &request, "ctx marker show")?;
            (status, value)
        } else {
            let (status, value, _) = self.answer_again(MARKER_ROUTE, &request)?;
            (status, value)
        };
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        let answer: MarkerResponse = Failure::decode(
            value,
            Some(Status::Http(status.as_u16())),
            "the marker the server answered with",
        )?;
        Ok(answer.marker)
    }

    /// Records a page of the window after the marker through the server.
    ///
    /// It is sent again while the server defers it, as a record write is: it names its window
    /// and the message its page ends with, and the same page recorded twice is recorded once.
    /// One that gets no answer is not sent again ([`Resend::Never`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached or refuses the page.
    pub fn marker_page(&self, window: &str, ends_at: &str, session: &str) -> Result<marker::Page> {
        let request = PageRequest {
            ends_at: ends_at.to_owned(),
            session: Some(session.to_owned()),
            window: window.to_owned(),
        };
        let (status, value) = self.answer_write(PAGE_ROUTE, &request, "ctx marker show")?;
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        let answer: PageResponse = Failure::decode(
            value,
            Some(Status::Http(status.as_u16())),
            "the page record the server answered with",
        )?;
        Ok(answer.page)
    }

    /// Reads what the server's context source says about one window, thread or record.
    ///
    /// # Errors
    ///
    /// Returns an error when the server cannot be reached, refuses the caller or the window,
    /// or answers with something other than a window's context. A context source that failed
    /// is no error: the answer says it is `unavailable`.
    pub fn context(
        &self,
        scope: crate::context_source::Scope<&str>,
        limits: crate::context_source::Limits,
    ) -> Result<crate::context_source::WindowContext> {
        self.context_asking(scope, limits, crate::context_source::Asks::default())
    }

    /// [`Client::context`], asking the context source too for what `asks` names: each item's
    /// activity after a time, and a merged change's later changes. Only a record, tracked or
    /// raised read carries them, and only a server of [`protocol::REVISIT_SINCE`] reads them;
    /// the caller checks the server's protocol first.
    ///
    /// # Errors
    ///
    /// As [`Client::context`].
    pub fn context_asking(
        &self,
        scope: crate::context_source::Scope<&str>,
        limits: crate::context_source::Limits,
        asks: crate::context_source::Asks,
    ) -> Result<crate::context_source::WindowContext> {
        use crate::context_source::{Asks, Scope};
        let scoped = protocol::SCOPED_CONTEXT_ROUTE;
        let (path, named, asks) = match scope {
            Scope::Window(window) => (protocol::context_path(window), None, Asks::default()),
            Scope::Thread(pointer) => (
                scoped.to_owned(),
                Some(("thread", pointer)),
                Asks::default(),
            ),
            Scope::Record(record) => (scoped.to_owned(), Some(("record", record)), asks),
            Scope::Tracked(record) => (scoped.to_owned(), Some(("tracked", record)), asks),
            Scope::Raised(record) => (scoped.to_owned(), Some(("raised", record)), asks),
        };
        self.ask_context(&path, named, limits, asks)
    }

    /// Reads the tracked, record and raised scopes of the record at `path` in one read, which
    /// runs the context source once: each is what [`Client::context_asking`] gives of it, or
    /// `None` where one run cannot show it, all three when that run gives no context, and the
    /// caller reads that scope by itself. Only the record scope answers `asks.later`. Only a
    /// server of [`protocol::SCOPES_SINCE`] has the read; the caller checks the server's protocol
    /// first.
    ///
    /// # Errors
    ///
    /// As [`Client::context`].
    pub fn record_context(
        &self,
        path: &str,
        limits: crate::context_source::Limits,
        asks: crate::context_source::Asks,
    ) -> Result<crate::context_source::record::RecordContext> {
        self.ask_context(
            protocol::SCOPED_CONTEXT_ROUTE,
            Some(("scopes", path)),
            limits,
            asks,
        )
    }

    /// Asks the context route `path` about what `named` names.
    fn ask_context<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
        named: Option<(&str, &str)>,
        limits: crate::context_source::Limits,
        asks: crate::context_source::Asks,
    ) -> Result<T> {
        let mut asked: Vec<(&str, String)> = vec![
            ("max_subjects", limits.max_subjects.to_string()),
            ("seconds", limits.seconds.to_string()),
        ];
        if let Some(since) = asks.since {
            asked.push((
                "since",
                since.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            ));
        }
        if asks.later {
            asked.push(("later", "true".to_owned()));
        }
        if let Some((name, value)) = named {
            asked.push((name, value.to_owned()));
        }
        let url = format!("{}{path}", self.base);
        let response = self
            .carried(|| self.http.get(url.as_str()).query(&asked))?
            .with_context(|| format!("asking {url}"))?;
        let status = response.status();
        let text = response
            .text()
            .with_context(|| format!("reading the answer to {path} ({status})"))?;
        let value = answer_body(path, status, &text)?;
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        Failure::decode(
            value,
            Some(Status::Http(status.as_u16())),
            "the context the server answered with",
        )
    }

    /// Sends one write and reads its answer as a write's: a commit, a refusal, or a stale record.
    /// One safe to send again is sent again after no answer, a gateway's answer or a deferral
    /// ([`Client::answer_again`]); any other only after a deferral ([`Client::answer_write`]). A
    /// stale record after such a write was sent again adds [`EARLIER_SEND`] to its reason.
    fn write(&self, path: &str, body: &impl Serialize, resend: Resend<'_>) -> Result<Written> {
        let (status, value, sent_again) = match resend {
            Resend::Again => self.answer_again(path, body)?,
            Resend::Never { read_with } => {
                let (status, value) = self.answer_write(path, body, read_with)?;
                (status, value, false)
            }
        };
        if let Some(written) = classify(path, status, &value, sent_again)? {
            return Ok(written);
        }
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        let committed: Committed = serde_json::from_value(value).map_err(|_| {
            Failure::error(
                Cause::Malformed,
                Some(Status::Http(status.as_u16())),
                "the server answered without a commit".to_owned(),
            )
        })?;
        Ok(Written::Committed(committed))
    }

    fn post(&self, path: &str, body: &impl Serialize) -> Result<(reqwest::StatusCode, Value)> {
        // `/v1/command` carries reads only, so one sent twice changes nothing.
        let (status, value, _) = self.answer_again(path, body)?;
        if !status.is_success() {
            return Err(Failure::answered(status, error_text(status, &value)));
        }
        Ok((status, value))
    }

    /// Sends a write that is not safe to send again ([`Resend::Never`]) and reads the answer,
    /// sending it again only while the server defers it.
    ///
    /// A server copy that a rollout just started answers a write `503` with `Retry-After` until
    /// it takes the write lease over from the copy it replaces, and any copy answers so when the
    /// remote kept failing the write's push on its own side or did not take it within its time
    /// limit. It sends that header only for a write that published nothing: from the lease check
    /// it makes before the write has changed anything, or once it has put its clone back and
    /// seen that the remote does not hold the commit. So the write is sent again after that pause
    /// and is applied once at most. The pauses add up to at most [`DEFERRAL_BOUND`]: a pause that
    /// would take it past that is not waited, and the write fails, saying why. Each try still has
    /// the client's own request timeout.
    fn answer_write(
        &self,
        path: &str,
        body: &impl Serialize,
        read_with: &str,
    ) -> Result<(reqwest::StatusCode, Value)> {
        let started = Instant::now();
        loop {
            let (status, pause, value) = self.answer_once(path, body, read_with)?;
            let Some(pause) = pause else {
                return Ok((status, value));
            };
            let waited = started.elapsed();
            if waited.saturating_add(pause) > DEFERRAL_BOUND {
                return Err(Failure::error(
                    Cause::Unavailable,
                    Some(Status::Http(status.as_u16())),
                    format!(
                        "{}; it asked for the write again in {} s, which would take it past the \
                         {} s a write waits for a server handing its write lease over ({} s \
                         waited), so nothing was written",
                        error_text(status, &value),
                        pause.as_secs(),
                        DEFERRAL_BOUND.as_secs(),
                        waited.as_secs()
                    ),
                ));
            }
            say(&format!(
                "ctx: {path}: {}; sending it again in {} s",
                error_text(status, &value),
                pause.as_secs()
            ));
            std::thread::sleep(pause);
        }
    }

    /// Sends a request that is safe to send again ([`Resend::Again`]) and reads the answer,
    /// sending the identical request again while it gets no answer — a timeout, a connection
    /// error, a body the connection cut off after the status — or a gateway's answer
    /// ([`gateway`]), each time after the next of its pauses, and while the server defers it,
    /// after the pause the server asks for. Every pause counts against the client's budget
    /// ([`Client::pause_before_resend`]). Each line it writes names reqwest's whole cause chain,
    /// `operation timed out` included, which the job log reads, and so does the error once the
    /// budget is spent. Answers the status, the body as JSON, and whether the request was sent
    /// again after no answer or a gateway's answer, after which an earlier send may have been
    /// carried out; a deferral says it was not, so it does not count.
    fn answer_again(
        &self,
        path: &str,
        body: &impl Serialize,
    ) -> Result<(reqwest::StatusCode, Value, bool)> {
        let url = format!("{}{path}", self.base);
        let mut pauses = self.retry.pauses();
        let mut resent = false;
        loop {
            let (why, pause, deferred, cause) = match self.send(&url, body)? {
                Sent::Answer {
                    status,
                    pause: Some(pause),
                    text,
                } => (
                    answer_text(status, &text),
                    pause,
                    true,
                    (Cause::Unavailable, Some(Status::Http(status.as_u16()))),
                ),
                Sent::Answer { status, text, .. } if gateway(status, &text) => (
                    answer_text(status, &text),
                    pauses.next(),
                    false,
                    (Cause::Unavailable, Some(Status::Http(status.as_u16()))),
                ),
                Sent::Answer { status, text, .. } => {
                    return Ok((status, answer_body(path, status, &text)?, resent));
                }
                // reqwest's own `Display` names only the request; its cause, such as `operation
                // timed out`, is in the chain.
                Sent::Lost(failure) => {
                    let cause = lost(&failure);
                    (
                        format!("{:#}", anyhow::Error::new(failure)),
                        pauses.next(),
                        false,
                        (cause, None),
                    )
                }
                Sent::Failed(failure) => return Err(unreached(&url, failure)),
            };
            self.pause_before_resend(&url, path, &why, pause, deferred, cause)?;
            resent |= !deferred;
        }
    }

    /// Waits `pause` before a request safe to send again is sent again after `why`, with one line
    /// on standard error: `sending it again in` after a deferral, as any deferred write's line
    /// says, and `sending the same request again in` after no answer or a gateway's. Fails
    /// instead, naming `why` and the budget, when the send after the pause would start past the
    /// client's budget ([`Retry`]), with `cause`, the cause and status of the last try.
    fn pause_before_resend(
        &self,
        url: &str,
        path: &str,
        why: &str,
        pause: Duration,
        deferred: bool,
        (cause, status): (Cause, Option<Status>),
    ) -> Result<()> {
        let spent = self.retry.since.get().elapsed();
        let budget = self.retry.budget / self.retry.share.get();
        if spent.saturating_add(pause) > budget {
            return Err(Failure::error(
                cause,
                status,
                format!(
                    "asking {url}: {why}; ctx gave up on it: after a pause of {}, the next send \
                     would start past the {} budget for sending a request again ({} spent)",
                    seconds(pause),
                    seconds(budget),
                    seconds(spent)
                ),
            ));
        }
        let again = if deferred {
            "sending it again in"
        } else {
            "sending the same request again in"
        };
        say(&format!(
            "ctx: {path}: {why}; {again} {} ({} of the {} budget spent)",
            seconds(pause),
            seconds(spent),
            seconds(budget)
        ));
        std::thread::sleep(pause);
        Ok(())
    }

    /// Sends a request that is not safe to send again ([`Resend::Never`]) once, and reads its
    /// answer: its status, the pause a deferral asks for ([`deferral_pause`]) and its body as
    /// JSON. One that gets no answer, other than a connection that failed before it was sent, or
    /// a gateway's answer that is no deferral ([`gateway`]), neither of which says whether the
    /// server ran it, fails with an error that says the write may still be applied and to read
    /// with `read_with` before sending it again. After no answer the error names reqwest's whole
    /// cause chain, `operation timed out` included, which the job log reads.
    fn answer_once(
        &self,
        path: &str,
        body: &impl Serialize,
        read_with: &str,
    ) -> Result<(reqwest::StatusCode, Option<Duration>, Value)> {
        let url = format!("{}{path}", self.base);
        let (what, detail, (cause, status)) = match self.send(&url, body)? {
            Sent::Answer {
                status,
                pause: None,
                text,
            } if gateway(status, &text) => (
                format!(
                    "{}; that answer does not say whether the write landed",
                    answer_text(status, &text)
                ),
                String::new(),
                (Cause::Unavailable, Some(Status::Http(status.as_u16()))),
            ),
            Sent::Answer {
                status,
                pause,
                text,
            } => return Ok((status, pause, answer_body(path, status, &text)?)),
            Sent::Lost(failure) if !failure.is_connect() => {
                let what = if failure.is_timeout() {
                    format!(
                        "the server did not answer within {} s",
                        self.timeout.as_secs()
                    )
                } else {
                    "the connection ended before the server's answer was read".to_owned()
                };
                let cause = lost(&failure);
                (
                    what,
                    format!(" ({:#})", anyhow::Error::new(failure)),
                    (cause, None),
                )
            }
            Sent::Lost(failure) | Sent::Failed(failure) => return Err(unreached(&url, failure)),
        };
        Err(Failure::error(
            cause,
            status,
            format!(
                "asking {url}: {what}, so this write may still be applied: read with \
                 `{read_with}` before sending it again{detail}"
            ),
        ))
    }

    /// Sends one `POST` of `body` to `url` and reads what came of it.
    fn send(&self, url: &str, body: &impl Serialize) -> Result<Sent> {
        Ok(match self.carried(|| self.http.post(url).json(body))? {
            Ok(response) => {
                let status = response.status();
                let pause = deferral_pause(&response);
                match response.text() {
                    Ok(text) => Sent::Answer {
                        status,
                        pause,
                        text,
                    },
                    // A failure while reading a body whose status had arrived lost the answer,
                    // whatever kind of error reqwest names for it.
                    Err(failure) => Sent::Lost(failure),
                }
            }
            Err(failure) if unanswered(&failure) => Sent::Lost(failure),
            Err(failure) => Sent::Failed(failure),
        })
    }
}

/// Writes one line on standard error, with control characters shown as spaces. A closed
/// standard error must not stop the request, which `eprintln!` would do.
fn say(line: &str) {
    let _ = writeln!(std::io::stderr(), "{}", redact::one_line(line));
}

/// `duration` as a line says it: whole seconds, `5 s`, or tenths when it is not a whole number
/// of them, as a test's shortened pause is, `0.1 s`.
fn seconds(duration: Duration) -> String {
    if duration.subsec_millis() == 0 {
        format!("{} s", duration.as_secs())
    } else {
        format!("{:.1} s", duration.as_secs_f64())
    }
}

/// What an answer says, as a line or an error names it: the server's own message when the body
/// is JSON that carries one, else the status and the start of the body, which a gateway that
/// answers in the server's place writes in text or HTML.
fn answer_text(status: reqwest::StatusCode, text: &str) -> String {
    if let Ok(value) = serde_json::from_str::<Value>(text) {
        return error_text(status, &value);
    }
    let start = body_start(text);
    if start.is_empty() {
        format!("the server answered {status}")
    } else {
        format!("the server answered {status}, not in JSON: {start}")
    }
}

/// A write's answer to `path` as a refusal by its checks or a stale record, when it is one. A
/// stale record after the write was sent again (`sent_again`) adds [`EARLIER_SEND`] to its
/// reason.
fn classify(
    path: &str,
    status: reqwest::StatusCode,
    value: &Value,
    sent_again: bool,
) -> Result<Option<Written>> {
    if status == reqwest::StatusCode::UNPROCESSABLE_ENTITY {
        let refused = Refused::deserialize(value).with_context(|| {
            format!(
                "the server answered {status} to {path} without the findings that refused it: {value}"
            )
        })?;
        return Ok(Some(Written::Refused(refused)));
    }
    if status == reqwest::StatusCode::CONFLICT
        && value.get("code").and_then(Value::as_str) == Some(STALE_RECORD)
    {
        let mut stale = Stale::deserialize(value).with_context(|| {
            format!(
                "the server answered {status} {STALE_RECORD} to {path} without its paths: {value}"
            )
        })?;
        if sent_again {
            stale.error.push_str(EARLIER_SEND);
        }
        return Ok(Some(Written::Stale(stale)));
    }
    Ok(None)
}

/// Whether a request got no answer: it timed out, or its connection failed or ended before the
/// answer was read. A redirect the client refused is no such failure, nor is a request it could
/// not build.
fn unanswered(failure: &reqwest::Error) -> bool {
    !failure.is_redirect()
        && (failure.is_timeout()
            || failure.is_connect()
            || failure.is_request()
            || failure.is_body())
}

/// The reads that show whether a write of `paths` landed, one `ctx record show <path>` for each,
/// as a never-resent write's error names them: separated so that each sits in its own backticks
/// there.
fn reads_of<'a>(paths: impl Iterator<Item = &'a str>) -> String {
    paths
        .map(|path| format!("ctx record show {path}"))
        .collect::<Vec<_>>()
        .join("`, `")
}

/// The longest a write that is not safe to send again ([`Resend::Never`]) waits in all for a
/// server copy that defers it while it takes the write lease over: more than the 120 seconds a
/// takeover can take, with room for the old copy to stop. A write safe to send again waits
/// within its budget instead ([`Retry`]). The server's deadline tests follow the same rule.
pub(crate) const DEFERRAL_BOUND: Duration = Duration::from_secs(180);

/// What a stale-record refusal adds to its reason when its write was sent again after no answer
/// or a gateway's answer: an earlier send may have been carried out, and be the change the
/// refusal names. It goes after the server's reason, so the reason still starts `stale_record: `,
/// which a session's record tool reads.
const EARLIER_SEND: &str = "; an earlier send of this write got no answer or a gateway's answer \
                            and may be the write that changed it: read it before writing again";

/// The pause a server asks for when it defers a write: `503` with `Retry-After` in whole
/// seconds, at least 1 so the client never sends again at once. Any other answer is not a
/// deferral, a `503` with no `Retry-After` among them: that one may be an outcome the server
/// cannot tell, which a second send of a write not safe to send again could write twice.
pub(crate) fn deferral_pause(response: &reqwest::blocking::Response) -> Option<Duration> {
    if response.status() != reqwest::StatusCode::SERVICE_UNAVAILABLE {
        return None;
    }
    let seconds: u64 = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()?;
    Some(Duration::from_secs(seconds.max(1)))
}

/// The body of an answer as JSON, or why it is not JSON. The status is read first: Cloud Run, a
/// load balancer or a proxy can answer in place of the server, in text or HTML, and the status
/// is the part of such an answer a caller can act on, so it is reported with the start of the
/// body. An error answer in text, such as a body over the server's limit refused in axum's own
/// words, is refused or unavailable by its status; only a success that is no JSON is malformed.
fn answer_body(path: &str, status: reqwest::StatusCode, text: &str) -> Result<Value> {
    if let Ok(value) = serde_json::from_str(text) {
        return Ok(value);
    }
    let message = format!(
        "the server answered {status} to {path}, not in JSON: {}",
        body_start(text)
    );
    Err(if status.is_success() {
        Failure::error(
            Cause::Malformed,
            Some(Status::Http(status.as_u16())),
            message,
        )
    } else {
        Failure::answered(status, message)
    })
}

/// The error of a request that never reached the server, such as one whose connection failed
/// before it was sent: unavailable, with reqwest's cause chain under `asking <url>`.
fn unreached(url: &str, failure: reqwest::Error) -> anyhow::Error {
    anyhow::Error::new(failure).context(Failure::unreached(url))
}

/// The cause of a request that got no answer: a timeout, or a connection that failed or ended.
fn lost(failure: &reqwest::Error) -> Cause {
    if failure.is_timeout() {
        Cause::Timeout
    } else {
        Cause::Unavailable
    }
}

/// The start of an answer's body as an error or a line quotes it: its first 200 characters,
/// trimmed.
fn body_start(text: &str) -> String {
    text.trim().chars().take(200).collect()
}

/// What a write did, as the client reports it.
#[derive(Debug)]
pub enum Written {
    Committed(Committed),
    Refused(Refused),
    /// A record the write guards changed since its writer read it, so nothing was written.
    Stale(Stale),
    /// The write guards a record and the server speaks this protocol, older than
    /// [`protocol::GUARDED_SINCE`], so it was not sent.
    ServerTooOld(u32),
    /// The write is one change and the server speaks this protocol, older than
    /// [`protocol::CHANGED_SINCE`], so it was not sent.
    TooOldForChange(u32),
}

/// What a stamped change did.
#[derive(Debug)]
pub enum Stamped {
    /// The server wrote the thread's ledger entry, after the commit for a change that wrote.
    Answered(protocol::StampedChange),
    Refused(Refused),
    /// A record the change guards changed since its writer read it, so nothing was written.
    Stale(Stale),
}

/// Why a guarded write was not sent to a server of protocol `server`.
fn too_old(server: u32) -> String {
    format!(
        "server too old for expect_sha256: it speaks protocol {server}, the guard needs {}; \
         nothing was written",
        protocol::GUARDED_SINCE
    )
}

/// Why a change was not sent to a server of protocol `server`.
fn too_old_for_change(server: u32) -> String {
    format!(
        "server too old for one change: it speaks protocol {server}, one change needs {}; \
         nothing was written",
        protocol::CHANGED_SINCE
    )
}

/// Why `<command> <flag>` was not sent to a server of protocol `server`, older than `since`.
fn too_old_for_flag(command: &str, flag: &str, since: u32, server: u32) -> String {
    format!(
        "server too old for {command} {flag}: it speaks protocol {server}, {flag} needs {since}; \
         nothing was asked"
    )
}

/// Prints why a request was not sent and fails the command: the JSON error envelope, or the
/// reason alone as text, on standard output, where a refusal is printed too.
fn report_unwritten(
    reason: String,
    json: bool,
    command: &str,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    if json {
        output::emit_error(&mut *sink.out, command, reason)?;
    } else {
        writeln!(sink.out, "{}", output::printable(&reason))?;
    }
    Ok(Outcome::StructuralDefects)
}

fn error_text(status: reqwest::StatusCode, value: &Value) -> String {
    value.get("error").and_then(Value::as_str).map_or_else(
        || format!("the server answered {status}"),
        |message| format!("the server answered {status}: {message}"),
    )
}

/// The configured server, if there is one.
#[must_use]
pub fn server_url(user: &UserConfig) -> Option<String> {
    std::env::var("CTX_SERVER")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| user.server.clone())
}

/// Runs one command on the configured server, or returns `None` when it belongs here.
///
/// A session with `CTX_SERVER` set reads and writes through the server and never loads a
/// tree, so an agent anywhere needs no clone, no store and no source credential. Commands
/// that are the server's own work — fetching, running a source, serving — stay local.
///
/// # Errors
///
/// Returns an error when `ctx record put` or `ctx record rm` runs with no server configured,
/// or when the server cannot be reached or fails the request.
pub fn run(cli: &Cli, sink: &mut Sink<'_>) -> Result<Option<Outcome>> {
    let route = cli.command.remote();
    let user = UserConfig::load()?;
    let Some(base) = server_url(&user) else {
        if route != Remote::Local && std::env::var_os("CTX_SESSION_TOKEN_FILE").is_some() {
            bail!("CTX_SESSION_TOKEN_FILE requires an explicit HTTPS origin in CTX_SERVER");
        }
        // Only a record write has no local meaning at all: a tree on one machine still moves
        // its own marker and shows its own records, and routes both to the server when one is
        // configured.
        if matches!(
            route,
            Remote::Put { .. }
                | Remote::PutBatch { .. }
                | Remote::Rm { .. }
                | Remote::Change { .. }
                | Remote::Settle(_)
        ) {
            bail!("no ctx server is configured; set CTX_SERVER or server in the user config");
        }
        if route == Remote::Protocol {
            return report_protocol(sink, cli.json, None).map(Some);
        }
        return Ok(None);
    };
    if route == Remote::Local {
        return Ok(None);
    }
    // The server answers from its own tree. A tree named here as well cannot both be meant,
    // and answering from the server's would run the command on a tree the caller did not name.
    if let Some(tree) = &cli.memory {
        bail!(
            "--memory (or CTX_MEMORY) names the tree {}, and a ctx server is configured \
             (CTX_SERVER or server in the user config), which answers from its own tree; \
             unset one of them",
            tree.display()
        );
    }
    // The session goes with every request, so the server's log can tell apart the sessions
    // that share one caller, and names a write's commit. CTX_SESSION is the caller's own
    // choice: when the header cannot carry it, no other variable is sent in its place, and the
    // caller is told.
    let named = session_id::from_env();
    if let Some((variable, _)) = named.as_ref().filter(|(_, id)| !session_id::fits(id)) {
        writeln!(
            sink.err,
            "ctx: {variable} is not sent to the server as this session's id: it must be 1 to {} \
             ASCII letters, digits, '.', '_', ':' or '-'",
            session_id::MAX_CHARS
        )?;
    }
    let id = named.as_ref().map(|(_, id)| id.as_str());
    let client = || Client::new(&base, id);
    let session = id.map_or_else(session_id::user, str::to_owned);
    match route {
        Remote::Local => Ok(None),
        Remote::Put {
            path,
            source,
            expect_sha256,
        } => {
            let content = record_content(source)?;
            let written = client()?.put(path, &content, expect_sha256, &session)?;
            report_write(written, cli.json, "record put", path, sink).map(Some)
        }
        Remote::PutBatch { source } => {
            let records = batch_records(source)?;
            let paths: Vec<String> = records.iter().map(|record| record.path.clone()).collect();
            let written = client()?.put_batch(records, &session)?;
            report_batch(written, cli.json, "record put", &paths, sink).map(Some)
        }
        Remote::Rm { path } => {
            let written = client()?.delete(path, &session)?;
            report_write(written, cli.json, "record rm", path, sink).map(Some)
        }
        Remote::Change {
            path,
            expect_sha256,
            also_rm,
            puts,
        } => {
            let (paths, written) =
                change_through(&client()?, path, expect_sha256, also_rm, puts, &session)?;
            report_batch(written, cli.json, "record rm", &paths, sink).map(Some)
        }
        Remote::MarkerAdvance { window } => {
            let marker = client()?.marker_advance(window, &session)?;
            report_marker_advance(&marker, cli.json, sink).map(Some)
        }
        Remote::MarkerPage { window, ends_at } => {
            let page = client()?.marker_page(window, ends_at, &session)?;
            report_marker_page(&page, cli.json, sink).map(Some)
        }
        Remote::Context { scope, limits } => {
            let answer = client()?.context(scope, limits)?;
            output::emit(
                sink,
                cli.json,
                "context",
                &answer,
                crate::context_source::print,
            )?;
            Ok(Some(Outcome::Pass))
        }
        Remote::Protocol => report_protocol(sink, cli.json, Some(client()?.protocol()?)).map(Some),
        Remote::Forward => forward(cli, &client()?, sink).map(Some),
        Remote::Settle(arguments) => {
            crate::settle::run(&client()?, &session, arguments, cli.json, sink).map(Some)
        }
    }
}

/// The flag of a read command that a server takes only from a newer protocol than the command
/// itself: the command's name, the flag, and the oldest protocol that takes it.
fn later_flag(command: &Command) -> Option<(&'static str, &'static str, u32)> {
    match command {
        Command::Dossier { named: true, .. } => Some(("dossier", "--named", protocol::NAMED_SINCE)),
        Command::Open {
            kind: Some(crate::open::OpenKind::Standing),
            ..
        } => Some(("open", "--kind standing", protocol::REVISIT_SINCE)),
        Command::Open { kind: Some(_), .. } => Some(("open", "--kind", protocol::OPEN_KIND_SINCE)),
        Command::Thread { unit: Some(_), .. } => Some(("thread", "--unit", protocol::LEDGER_SINCE)),
        _ => None,
    }
}

/// Runs a read command on the server and prints its answer. A command whose flag only a later
/// protocol takes ([`later_flag`]: `dossier --named`, `open --kind`, `thread --unit`) goes only
/// to a server of that protocol or later, and an older one is asked nothing.
fn forward(cli: &Cli, client: &Client, sink: &mut Sink<'_>) -> Result<Outcome> {
    if let Some((command, flag, since)) = later_flag(&cli.command) {
        if let Some(server) = client.too_old_for(since)? {
            let reason = too_old_for_flag(command, flag, since, server);
            return report_unwritten(reason, cli.json, command, sink);
        }
    }
    let argv = forwarded_argv()?;
    let drafts = local_drafts(&cli.command)?;
    let captured = client.command(&argv, &drafts)?;
    report_forwarded(&captured, cli.json, sink)
}

/// Prints what a forwarded command printed, on this process's standard output and error, and
/// answers its exit code. The server prints source text without control characters and escapes
/// them in JSON; text from a server that does not is cleaned here too.
fn report_forwarded(captured: &Captured, json: bool, sink: &mut Sink<'_>) -> Result<Outcome> {
    if json {
        write!(sink.out, "{}", captured.stdout)?;
    } else {
        write!(sink.out, "{}", output::printable(&captured.stdout))?;
    }
    write!(sink.err, "{}", output::printable(&captured.stderr))?;
    Ok(Outcome::Code(captured.exit_code))
}

/// Sends `ctx record rm --expect-sha256`'s one change through `client`: the removal of `path`,
/// with the hash `expect`, and of each `[path, hash]` of `also_rm`, with the put of each `[path,
/// file, hash]` of `puts` ([`change_deletes`], [`change_puts`]). Answers the paths the change
/// names, deletes first, and what the server did.
fn change_through(
    client: &Client,
    path: &str,
    expect: &str,
    also_rm: &[String],
    puts: &[String],
    session: &str,
) -> Result<(Vec<String>, Written)> {
    let deletes = change_deletes(path, expect, also_rm)?;
    let puts = change_puts(puts)?;
    let paths = deletes
        .iter()
        .map(|delete| delete.path.clone())
        .chain(puts.iter().map(|record| record.path.clone()))
        .collect();
    let written = client.change(deletes, puts, session)?;
    Ok((paths, written))
}

/// Prints what a marker move the server made answers: the shape a local advance answers with,
/// `marker show`'s, and its text.
fn report_marker_advance(
    marker: &marker::Marker,
    json: bool,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    output::emit(
        sink,
        json,
        "marker advance",
        &json!({ "marker": marker }),
        |_, out| marker::print(Some(marker), out),
    )?;
    Ok(Outcome::Pass)
}

/// [`report_marker_advance`] for a page the server recorded: the shape a local page record
/// answers with, and its text.
fn report_marker_page(page: &marker::Page, json: bool, sink: &mut Sink<'_>) -> Result<Outcome> {
    output::emit(
        sink,
        json,
        "marker page",
        &json!({ "page": page }),
        |_, out| marker::print_page(page, out),
    )?;
    Ok(Outcome::Pass)
}

/// Prints the protocol version this client speaks and the one its server speaks, `None` when no
/// server is configured: `{"client": 1, "server": 1}` in JSON, one line each in text.
fn report_protocol(sink: &mut Sink<'_>, json: bool, server: Option<u32>) -> Result<Outcome> {
    let payload = json!({ "client": protocol::VERSION, "server": server });
    output::emit(sink, json, "protocol", &payload, |_, out| {
        writeln!(out, "client protocol {}", protocol::VERSION)?;
        match server {
            Some(server) => writeln!(out, "server protocol {server}"),
            None => writeln!(out, "no server is configured"),
        }
    })?;
    Ok(Outcome::Pass)
}

/// This process's own arguments, ready for the server.
///
/// A global flag the caller wrote first — `ctx --json pending` — would arrive at the server
/// as the command name, so the flags that travel are re-applied after it. clap takes them in
/// either place.
///
/// The server takes its arguments as text. A path is the one argument that may be any bytes,
/// and one that is not text is refused here, before anything is sent.
fn forwarded_argv() -> Result<Vec<String>> {
    let arguments = std::env::args_os().skip(1);
    let mut argv = Vec::with_capacity(arguments.len());
    for argument in arguments {
        let argument = argument.into_string().map_err(|argument| {
            anyhow!(
                "the argument {} is not text, and a ctx server takes its arguments as text",
                argument.display()
            )
        })?;
        argv.push(argument);
    }
    Ok(forwarded_order(argv))
}

/// `arguments` in the order the server reads them.
///
/// The flags that travel go back just before the first `--`, never after it: after `--` clap
/// reads a flag as a positional, and a read tool of `runner/ctx-record.ts` puts `--` before each
/// free word, so `ctx --json record show -- <path>` sent as `record show -- <path> --json` was
/// refused by every server with `unexpected argument '--json' found`. Each goes once: clap takes
/// a flag written before the subcommand and again after it, and refuses it twice after one.
/// Everything after the first `--` is the command's own word and stays as written. `--memory`
/// does not travel: the server refuses it, and it stays where the caller wrote it so that
/// refusal still names it.
fn forwarded_order(mut arguments: Vec<String>) -> Vec<String> {
    let separator = flags_of(&arguments).count();
    let (flags, _) = arguments.split_at_mut(separator);
    // A stable sort on whether each argument travels moves the flags that travel behind the
    // rest, each group in the order written, in place.
    flags.sort_by_key(|argument| travels(argument));
    let mut seen_json = false;
    let mut seen_content_net = false;
    let mut index = 0;
    arguments.retain(|argument| {
        index += 1;
        if index > separator {
            return true;
        }
        let seen = match global_flag(argument) {
            Some(Global::Json) => &mut seen_json,
            Some(Global::ContentNet) => &mut seen_content_net,
            Some(Global::Memory) | None => return true,
        };
        !std::mem::replace(seen, true)
    });
    arguments
}

/// Whether `argument` is a flag the client sends on to the server.
fn travels(argument: &str) -> bool {
    matches!(
        global_flag(argument),
        Some(Global::Json | Global::ContentNet)
    )
}

/// The files on this machine that a `cite verify` names, as drafts the server checks as text.
///
/// The server answers from its own tree, where a draft written here is not, so forwarding its
/// path alone checked nothing. A named path that is no file here is left to the server, which
/// checks the record of its tree that the path names, or refuses it.
fn local_drafts(command: &Command) -> Result<Vec<Draft>> {
    let Command::Cite {
        command: CiteCommand::Verify { files, .. },
    } = command
    else {
        return Ok(Vec::new());
    };
    let mut drafts = Vec::new();
    for file in files.iter().filter(|file| file.is_file()) {
        let path = file.to_str().ok_or_else(|| {
            anyhow!(
                "the path {} is not text, and a ctx server takes its arguments as text",
                file.display()
            )
        })?;
        let content =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        drafts.push(Draft {
            path: path.to_owned(),
            content,
        });
    }
    Ok(drafts)
}

/// Reads a record from the named file, or from standard input for `-`.
fn record_content(source: &str) -> Result<String> {
    if source != "-" {
        return std::fs::read_to_string(source).with_context(|| format!("reading {source}"));
    }
    let mut content = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut content)
        .context("reading the record from standard input")?;
    Ok(content)
}

/// Reads the records of a batch, a JSON list of `{"path": …, "content": …}` objects, each with
/// an optional `"expect_sha256"`, from the named file, or from standard input for `-`. An
/// `expect_sha256` the server would refuse is refused here, before anything is sent.
///
/// serde's own error quotes the value it could not read, and that value is the caller's text:
/// a record, or a credential pasted in by mistake. So the error says where the batch went
/// wrong, never what it held.
fn batch_records(source: &str) -> Result<Vec<RecordFile>> {
    let text = record_content(source)?;
    let records: Vec<RecordFile> = serde_json::from_str(&text).map_err(|error| {
        let from = if source == "-" {
            "standard input"
        } else {
            source
        };
        anyhow!(
            "reading the batch from {from} failed at line {}, column {}: a batch is a JSON list \
             of {{\"path\": …, \"content\": …}} objects, each with an optional \
             \"expect_sha256\"",
            error.line(),
            error.column()
        )
    })?;
    if records.is_empty() {
        bail!("the batch names no record; a write changes at least one");
    }
    // The caller's value is not quoted: it is no hash, so it may be anything at all.
    if let Some(record) = records.iter().find(|record| {
        record
            .expect_sha256
            .as_deref()
            .is_some_and(|expect| !protocol::names_a_record_state(expect))
    }) {
        bail!(
            "the expect_sha256 of {} in the batch is neither 64 lowercase hexadecimal digits nor \
             `{ABSENT}`: name the sha256 `ctx record show --json` gave for the record, or \
             `{ABSENT}` when there was none",
            redact::redacted(&record.path)?
        );
    }
    Ok(records)
}

/// The records `ctx record rm --expect-sha256` removes in its change: `path` with the hash
/// `expect`, then each `[path, hash]` of `also_rm` in turn. A record that is removed names the
/// hash of the text it holds, so each hash is 64 lowercase hexadecimal digits, refused here
/// otherwise, before anything is sent.
fn change_deletes(path: &str, expect: &str, also_rm: &[String]) -> Result<Vec<DeleteFile>> {
    let mut deletes = vec![(path, expect)];
    for pair in also_rm.chunks(2) {
        let [path, hash] = pair else {
            bail!("--rm takes a path and a hash, two values");
        };
        deletes.push((path.as_str(), hash.as_str()));
    }
    deletes
        .into_iter()
        .map(|(path, hash)| {
            // A removed record holds text, so its hash is never `absent`.
            if hash == ABSENT || !protocol::names_a_record_state(hash) {
                bail!(
                    "the hash of {} is not 64 lowercase hexadecimal digits: name the sha256 `ctx \
                     record show --json` gave for the record it removes",
                    redact::redacted(path)?
                );
            }
            Ok(DeleteFile {
                expect_sha256: hash.to_owned(),
                path: path.to_owned(),
            })
        })
        .collect()
}

/// The records `ctx record rm --put` writes in its change: each `[path, file, hash]` of `puts`
/// in turn, its text read from the file (`-` is standard input, once) and its hash, a sha256 or
/// `absent`, refused here as the server would refuse it, before anything is sent.
fn change_puts(puts: &[String]) -> Result<Vec<RecordFile>> {
    let mut records = Vec::with_capacity(puts.len() / 3);
    let mut read_standard_input = false;
    for triple in puts.chunks(3) {
        let [path, file, expect] = triple else {
            bail!("--put takes a path, a file and a hash, three values");
        };
        if file == "-" {
            if read_standard_input {
                bail!("only one --put may read its record from standard input (`-`)");
            }
            read_standard_input = true;
        }
        // The caller's value is not quoted: it is no hash, so it may be anything at all.
        if !protocol::names_a_record_state(expect) {
            bail!(
                "the hash of {} in --put is neither 64 lowercase hexadecimal digits nor \
                 `{ABSENT}`: name the sha256 `ctx record show --json` gave for the record, or \
                 `{ABSENT}` when there was none",
                redact::redacted(path)?
            );
        }
        records.push(RecordFile {
            content: record_content(file)?,
            expect_sha256: Some(expect.clone()),
            path: path.clone(),
        });
    }
    Ok(records)
}

/// Prints what a write did, and fails the command when the server refused it or did not
/// write it.
fn report_write(
    written: Written,
    json: bool,
    command: &str,
    path: &str,
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    match written {
        Written::Committed(committed) => {
            let payload =
                json!({ "path": path, "commit": committed.commit, "changes": committed.changes });
            output::emit(sink, json, command, &payload, |_, out| {
                writeln!(
                    out,
                    "{} {}",
                    output::printable(&committed.commit),
                    output::printable(path)
                )
            })?;
            Ok(Outcome::Pass)
        }
        Written::Refused(refused) => {
            // The server refuses a path that holds a credential and shows it redacted; the path
            // as the caller sent it is shown the same way.
            let path = redact::redacted(path)?;
            let payload = json!({ "path": path, "findings": refused.findings });
            // A finding can quote the record, and the record quotes its sources.
            output::emit(sink, json, command, &payload, |_, out| {
                writeln!(out, "refused {}", output::printable(&path))?;
                for finding in &refused.findings {
                    writeln!(
                        out,
                        "  {} — {}",
                        output::printable(&finding.kind),
                        output::printable(&finding.detail)
                    )?;
                }
                Ok(())
            })?;
            Ok(Outcome::StructuralDefects)
        }
        Written::Stale(stale) => report_unwritten(stale.error, json, command, sink),
        Written::ServerTooOld(server) => report_unwritten(too_old(server), json, command, sink),
        Written::TooOldForChange(server) => {
            report_unwritten(too_old_for_change(server), json, command, sink)
        }
    }
}

/// Prints what a write of several records did, a batch's or a change's, under `command`, and
/// fails the command when the server refused it or did not write it. Each finding names the
/// record it is about, since such a write has several.
fn report_batch(
    written: Written,
    json: bool,
    command: &str,
    paths: &[String],
    sink: &mut Sink<'_>,
) -> Result<Outcome> {
    match written {
        Written::Committed(committed) => {
            let payload =
                json!({ "paths": paths, "commit": committed.commit, "changes": committed.changes });
            output::emit(sink, json, command, &payload, |_, out| {
                let commit = output::printable(&committed.commit);
                for path in paths {
                    let path = output::printable(path);
                    writeln!(out, "{commit} {path}")?;
                }
                Ok(())
            })?;
            Ok(Outcome::Pass)
        }
        Written::Refused(refused) => {
            // The server refuses a path that holds a credential and shows it redacted; the paths
            // as the caller sent them are shown the same way.
            let paths = paths
                .iter()
                .map(|path| redact::redacted(path))
                .collect::<Result<Vec<String>>>()?;
            let payload = json!({ "paths": paths, "findings": refused.findings });
            // A finding can quote the record, and the record quotes its sources.
            output::emit(sink, json, command, &payload, |_, out| {
                writeln!(out, "refused {} records; none was written", paths.len())?;
                for finding in &refused.findings {
                    writeln!(
                        out,
                        "  {}: {} — {}",
                        output::printable(&finding.path),
                        output::printable(&finding.kind),
                        output::printable(&finding.detail)
                    )?;
                }
                Ok(())
            })?;
            Ok(Outcome::StructuralDefects)
        }
        Written::Stale(stale) => report_unwritten(stale.error, json, command, sink),
        Written::ServerTooOld(server) => report_unwritten(too_old(server), json, command, sink),
        Written::TooOldForChange(server) => {
            report_unwritten(too_old_for_change(server), json, command, sink)
        }
    }
}

/// The origin of the server at `base` (`scheme://host[:port]`), when it is an address the
/// client may send records and a token to.
///
/// HTTPS is the rule. Plain HTTP is taken only where something else keeps the traffic from
/// being read or redirected on the way: a loopback address, which never leaves the machine,
/// and a tailnet name (`*.ts.net`), which resolves only inside the tailnet, whose tunnels
/// encrypt and authenticate every packet. The deployment serves the tailnet as plain HTTP.
fn origin(base: &str) -> Result<String> {
    let url = reqwest::Url::parse(base).with_context(|| {
        format!("CTX_SERVER (or server in the user config) {base} is not a URL")
    })?;
    let host = url
        .host_str()
        .unwrap_or_default()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    let loopback = host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback());
    let tailnet = host.ends_with(".ts.net");
    match url.scheme() {
        "https" if !host.is_empty() => {}
        "http" if loopback || tailnet => {}
        _ => bail!(
            "CTX_SERVER (or server in the user config) {base} is refused: ctx sends it every \
             record it writes and the caller's identity token, so it takes https://, or http:// \
             only to this machine (localhost, 127.0.0.1, ::1) or to a tailnet name (*.ts.net), \
             whose WireGuard encrypts the traffic"
        ),
    }
    Ok(url.origin().ascii_serialization())
}

/// Follows a redirect only within the server's own origin.
///
/// The token and the record a request carries are meant for that server alone. An answer that
/// redirects elsewhere — another host, another port, or HTTP for HTTPS — is refused, so the
/// request is not sent there at all, with its token or without it.
fn same_origin_redirects(origin: String, follow_same_origin: bool) -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(move |attempt| {
        let next = attempt.url().origin().ascii_serialization();
        if next != origin {
            let why = format!(
                "the server redirected to {next}, another origin; ctx sends its token and \
                 records only to {origin}"
            );
            return attempt.error(why);
        }
        if !follow_same_origin {
            return attempt.error("a Kubernetes session request does not follow redirects");
        }
        if attempt.previous().len() >= 10 {
            return attempt.error("the server redirected more than 10 times");
        }
        attempt.follow()
    })
}

/// Projected tokens go only to the HTTPS origin configured explicitly for the session.
fn session_origin(base: &str) -> Result<String> {
    for variable in [
        "CTX_SERVER_AUDIENCE",
        "CTX_IMPERSONATE_SA",
        "CTX_MEMBER_TOKEN",
    ] {
        if std::env::var_os(variable).is_some() {
            bail!("CTX_SESSION_TOKEN_FILE cannot be used with {variable}; unset {variable}");
        }
    }
    if !std::env::var("CTX_SERVER").is_ok_and(|value| value.trim_end_matches('/') == base) {
        bail!("CTX_SESSION_TOKEN_FILE requires an explicit HTTPS origin in CTX_SERVER");
    }
    let url = reqwest::Url::parse(base).context("CTX_SERVER is not a URL")?;
    if !credentials::is_https_origin(&url) {
        bail!("CTX_SESSION_TOKEN_FILE requires CTX_SERVER to be an HTTPS origin without credentials, a path, a query or a fragment");
    }
    Ok(url.origin().ascii_serialization())
}

fn session_token(path: &std::path::Path) -> Result<String> {
    let mut token = std::fs::read_to_string(path).context("reading CTX_SESSION_TOKEN_FILE")?;
    let trimmed = token.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("CTX_SESSION_TOKEN_FILE must contain one nonempty bearer token");
    }
    // Projected files normally have no surrounding whitespace.
    if trimmed.len() != token.len() {
        token = trimmed.to_owned();
    }
    Ok(token)
}

/// The token this caller presents to the server at `origin`, in the order the deployment needs.
///
/// A Kubernetes pod runs as a Kubernetes service account Cloud Run does not accept, so it
/// impersonates a Google service account; anything else inside Google Cloud asks the metadata
/// server directly. A member signs in with `ctx login`, or sets `CTX_MEMBER_TOKEN=gcloud` to
/// send the token of the account gcloud is signed in as; without any token configuration the
/// server identifies the caller at its tailnet or local listener.
///
/// `CTX_SERVER_AUDIENCE` asks for a token, and must name the origin the token is sent to: a
/// token says which server it is for, and one minted for another server would let the server
/// that receives it call that one as the caller.
fn identity_token(origin: &str) -> Result<Option<String>> {
    let Some(audience) = std::env::var("CTX_SERVER_AUDIENCE")
        .ok()
        .filter(|value| !value.trim().is_empty())
    else {
        return crate::member_login::identity_token(origin);
    };
    if std::env::var_os("CTX_MEMBER_TOKEN").is_some_and(|value| !value.is_empty()) {
        bail!(
            "CTX_SERVER_AUDIENCE asks for a service account's token and CTX_MEMBER_TOKEN for a \
             member's; unset one"
        );
    }
    if audience.trim().trim_end_matches('/') != origin {
        bail!(
            "CTX_SERVER_AUDIENCE is {audience}, which is not the origin of CTX_SERVER \
             ({origin}): a token is minted only for the server it is sent to, so set \
             CTX_SERVER_AUDIENCE to {origin}"
        );
    }
    if let Some(account) = std::env::var("CTX_IMPERSONATE_SA")
        .ok()
        .filter(|value| !value.trim().is_empty())
    {
        return Ok(Some(impersonated_token(&account, origin)?));
    }
    Ok(Some(
        credentials::metadata_identity_token(origin)?
            .expose()
            .to_owned(),
    ))
}

/// Mints an identity token for an audience as another service account.
fn impersonated_token(account: &str, audience: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Minted {
        token: String,
    }
    let access = credentials::metadata_token()?;
    let url = format!(
        "{}/v1/projects/-/serviceAccounts/{account}:generateIdToken",
        iam_credentials_base()
    );
    let response = credentials::client()?
        .post(&url)
        .bearer_auth(access.expose())
        .json(&json!({ "audience": audience, "includeEmail": true }))
        .send()
        .with_context(|| format!("asking {url} for an identity token"))?;
    let status = response.status();
    if !status.is_success() {
        let detail = response.text().unwrap_or_default();
        bail!("minting an identity token as {account} failed: {status} {detail}");
    }
    // The answer holds the token, so its refusal is built without serde's message.
    let text = response.text().context("reading the identity token")?;
    let minted: Minted = serde_json::from_str(&text).map_err(|error| {
        anyhow!(
            "decoding the identity token: the answer is not the expected JSON ({})",
            credentials::json_refusal(&error, "{token}")
        )
    })?;
    Ok(minted.token)
}

fn iam_credentials_base() -> String {
    std::env::var("CTX_IAM_CREDENTIALS_URL")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| IAM_CREDENTIALS.to_owned())
        .trim_end_matches('/')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        answer_text, error_text, forwarded_order, gateway, origin, seconds, server_url, Retry,
        FIRST_PAUSE, RETRY_BUDGET,
    };
    use crate::config::UserConfig;

    /// A release build waits 120 s for each answer, sends a request again first after 5 s,
    /// doubles the pause to at most 60 s, and stops once a send would start 15 minutes after the
    /// first request.
    #[test]
    fn pauses_double_from_5_s_to_60_s_within_a_15_minute_budget() {
        assert_eq!(crate::protocol::REQUEST_TIMEOUT, Duration::from_secs(120));
        assert_eq!(FIRST_PAUSE, Duration::from_secs(5));
        assert_eq!(RETRY_BUDGET, Duration::from_mins(15));
        let retry = Retry {
            since: std::cell::Cell::new(Instant::now()),
            budget: RETRY_BUDGET,
            share: std::cell::Cell::new(1),
            first: FIRST_PAUSE,
        };
        let mut pauses = retry.pauses();
        let taken: Vec<u64> = (0..7).map(|_| pauses.next().as_secs()).collect();
        assert_eq!(taken, [5, 10, 20, 40, 60, 60, 60]);
    }

    /// A gateway's answer, after which a request safe to send again is sent again, is a `502`,
    /// `503` or `504`, a `429`, or a `500` whose body is not JSON. Any other answer is the
    /// server's own and ends the request, a `500` in JSON among them.
    #[test]
    fn a_gateway_answers_429_502_503_504_or_a_500_not_in_json() {
        let statuses = |text: &str| -> Vec<u16> {
            (400..=599_u16)
                .filter_map(|status| reqwest::StatusCode::from_u16(status).ok())
                .filter(|status| gateway(*status, text))
                .map(|status| status.as_u16())
                .collect()
        };
        assert_eq!(
            statuses("<html><body>no instance was available</body></html>"),
            [429, 500, 502, 503, 504]
        );
        assert_eq!(
            statuses(r#"{"error": "the write could not be committed"}"#),
            [429, 502, 503, 504]
        );
    }

    /// A line names a pause in whole seconds, and a shortened one in tenths; an answer that is
    /// not JSON is named by its status and the start of its body, as a gateway writes it.
    #[test]
    fn a_resend_line_names_its_pause_and_the_answer() {
        assert_eq!(seconds(Duration::from_mins(15)), "900 s");
        assert_eq!(seconds(Duration::from_millis(100)), "0.1 s");
        assert_eq!(
            answer_text(
                reqwest::StatusCode::GATEWAY_TIMEOUT,
                "upstream request timeout"
            ),
            "the server answered 504 Gateway Timeout, not in JSON: upstream request timeout"
        );
        assert_eq!(
            answer_text(
                reqwest::StatusCode::SERVICE_UNAVAILABLE,
                r#"{"error": "no copy is ready"}"#
            ),
            "the server answered 503 Service Unavailable: no copy is ready"
        );
    }

    /// The flags that travel are re-applied after the command name, where clap takes them; but
    /// after a `--` clap reads a flag as a positional, and a read tool puts `--` before each free
    /// word. So `--json` goes back just before the first `--`, every argument after it stays as
    /// written, and `--memory`, which the server refuses, stays where the caller wrote it. A flag
    /// that travels goes once, however often it is written: clap takes it once locally and
    /// refuses it twice after a subcommand.
    #[test]
    fn forwarded_order_puts_globals_before_the_separator() {
        let order = |arguments: &[&str]| {
            forwarded_order(arguments.iter().map(|word| (*word).to_owned()).collect())
        };
        for (written, forwarded) in [
            (
                vec!["--json", "record", "show", "--", "a.md"],
                vec!["record", "show", "--json", "--", "a.md"],
            ),
            (vec!["--json", "pending"], vec!["pending", "--json"]),
            (
                vec!["--json", "search", "--", "--json"],
                vec!["search", "--json", "--", "--json"],
            ),
            (
                vec!["--content-net", "--json", "search", "--", "x"],
                vec!["search", "--content-net", "--json", "--", "x"],
            ),
            (
                vec!["--memory", "/t", "rules"],
                vec!["--memory", "/t", "rules"],
            ),
            (
                vec!["--json", "search", "--json", "--", "--json"],
                vec!["search", "--json", "--", "--json"],
            ),
            (
                vec![
                    "--content-net",
                    "--json",
                    "search",
                    "--content-net",
                    "--",
                    "x",
                ],
                vec!["search", "--content-net", "--json", "--", "x"],
            ),
        ] {
            assert_eq!(order(&written), forwarded, "{written:?}");
        }
    }

    /// The server is sent records and the caller's token: HTTPS anywhere, plain HTTP only to
    /// this machine or over the tailnet, and nothing else.
    #[test]
    fn a_server_is_reached_over_https_loopback_or_the_tailnet_only() {
        for (base, expected) in [
            ("https://ctx.example.run.app", "https://ctx.example.run.app"),
            (
                "https://ctx.example.run.app:8443/",
                "https://ctx.example.run.app:8443",
            ),
            ("http://127.0.0.1:8081", "http://127.0.0.1:8081"),
            ("http://127.7.0.1", "http://127.7.0.1"),
            ("http://localhost:9000", "http://localhost:9000"),
            ("http://[::1]:9000", "http://[::1]:9000"),
            (
                "http://ctx-memory.example.ts.net",
                "http://ctx-memory.example.ts.net",
            ),
        ] {
            assert_eq!(origin(base).ok().as_deref(), Some(expected), "{base}");
        }
        for base in [
            "http://ctx.example.run.app",
            "http://10.0.0.5:8081",
            "http://100.101.102.103",
            "http://ts.net.example.com",
            "http://localhost.example.com",
            "ftp://ctx.example.com",
            "ctx.example.run.app",
        ] {
            let refused = origin(base).err().map(|error| format!("{error:#}"));
            assert!(
                refused.as_deref().is_some_and(|why| why.contains(base)),
                "{base} was not refused by name: {refused:?}"
            );
        }
    }

    #[test]
    fn an_error_answer_carries_the_server_s_message() {
        let text = error_text(
            reqwest::StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "fetch is not a remote command" }),
        );
        assert_eq!(
            text,
            "the server answered 400 Bad Request: fetch is not a remote command"
        );
    }

    #[test]
    fn user_configuration_names_a_server_when_the_environment_does_not() {
        let user = UserConfig {
            server: Some("http://ctx-memory.example.ts.net".to_owned()),
            ..UserConfig::default()
        };
        // The test process may carry CTX_SERVER; only the fallback is asserted here.
        if std::env::var_os("CTX_SERVER").is_none() {
            assert_eq!(
                server_url(&user).as_deref(),
                Some("http://ctx-memory.example.ts.net")
            );
        }
        assert_eq!(
            server_url(&UserConfig::default()),
            std::env::var("CTX_SERVER").ok()
        );
    }
}
