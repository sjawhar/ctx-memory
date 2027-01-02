//! The ctx server: one process that answers read commands over HTTP and is the only writer
//! of records.
//!
//! The tree is loaded once and kept behind a lock, so a query costs a search rather than a
//! tree load, and a write cannot race another write.

mod audit;
pub mod command;
pub mod context;
pub mod identity;
mod kubernetes;
pub mod request_log;
pub mod write;

use std::collections::BTreeSet;
use std::future::IntoFuture as _;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context as _, Result};
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::{DateTime, Utc};
use serde_json::json;
use tokio::net::TcpListener;

use crate::config::{DataDir, StateDir};
use crate::context::Context;
use crate::delta;
use crate::git::{Access, Repo};
use crate::lease::{self, Lease};
use crate::output::{Outcome, Sink};
use crate::protocol;
use crate::redact::one_line;
use crate::store::{Keep, Store};
use crate::windows;

pub use identity::{Caller, Via};

/// Arguments of `ctx serve`.
#[derive(clap::Args, Debug)]
pub struct ServeArgs {
    /// Address for Cloud Run ingress: Google identity tokens and opt-in Kubernetes sessions.
    #[arg(long, value_name = "ADDR")]
    pub listen: Option<SocketAddr>,

    /// Loopback address for the Tailscale sidecar, which sets the caller's login header.
    #[arg(long, value_name = "ADDR")]
    pub tailnet_listen: Option<SocketAddr>,

    /// A tailnet tag (`tag:<name>`) whose nodes the tailnet listener answers without a login
    /// header, named by the tag. Repeat the flag, or separate the tags with commas. Needs
    /// `--tailnet-listen` and `--tailscale-socket`.
    #[arg(
        long = "tailnet-allow-tag",
        env = "CTX_SERVER_TAILNET_TAGS",
        value_name = "TAG",
        value_delimiter = ','
    )]
    pub tailnet_allow_tag: Vec<String>,

    /// The unix socket of tailscaled's local API, asked which node a tagged caller is.
    #[arg(long, env = "CTX_TAILSCALE_SOCKET", value_name = "PATH")]
    pub tailscale_socket: Option<PathBuf>,

    /// Loopback address for a machine with one person on it. Every request there is the
    /// `--local-caller`, with no proof asked: any process on this machine can read and write as
    /// that person, though a web page in its browser cannot. It is never for a shared
    /// deployment, so the server refuses to start with it beside `--listen`, when
    /// `CTX_LEASE_BUCKET` is set, or on Cloud Run (`K_SERVICE` or `CLOUD_RUN_JOB` set).
    #[arg(long, value_name = "ADDR")]
    pub local_listen: Option<SocketAddr>,

    /// Who every request at `--local-listen` is, as `Name <email>`: the author of each commit
    /// written through it.
    #[arg(long, env = "CTX_SERVER_LOCAL_CALLER", value_name = "AUTHOR")]
    pub local_caller: Option<String>,

    /// The audience of a Google identity token for the serving origin.
    #[arg(long, env = "CTX_SERVER_AUDIENCE")]
    pub audience: Option<String>,

    /// Also accept a member's Google identity token issued to this OAuth client: the Desktop
    /// client `ctx login` uses, or gcloud's client for members who set `CTX_MEMBER_TOKEN=gcloud`.
    /// A member token must come from an account an organization hosts (its `hd` claim), and
    /// this audience must differ from `--audience`.
    #[arg(
        long,
        env = "CTX_SERVER_MEMBER_AUDIENCE",
        value_name = "CLIENT_ID",
        requires = "listen"
    )]
    pub member_audience: Option<String>,

    /// Who may call the ingress listener: an account email, or `@domain` for every account in
    /// one domain. Repeat the flag, or separate the entries with commas.
    #[arg(
        long = "allow-principal",
        env = "CTX_SERVER_PRINCIPALS",
        value_name = "EMAIL|@DOMAIN",
        value_delimiter = ','
    )]
    pub allow_principal: Vec<String>,

    /// Where Google publishes the keys that sign identity tokens.
    #[arg(long, default_value = identity::GOOGLE_KEYS_URL)]
    pub google_keys: String,

    #[command(flatten)]
    kubernetes: Box<kubernetes::Args>,

    /// Seconds between one pull of `main` and the next.
    #[arg(long, value_name = "SECONDS", default_value_t = 60)]
    pub pull_interval: u64,

    /// Seconds the listeners wait, at most, for this copy's record index and for the window
    /// deltas `ctx open` reads, before they bind.
    #[arg(long, value_name = "SECONDS", default_value_t = 90)]
    pub index_wait: u64,

    /// Seconds from when this copy's record index build ends — when `/v1/ready` starts to answer
    /// `200` — during which a write that finds the lease held by another copy is a rollout's
    /// handover: answered `503` with `Retry-After` and logged `write deferred:`, not
    /// `write failed:`, while this copy has never held the lease.
    #[arg(long, value_name = "SECONDS", default_value_t = 300)]
    pub handover: u64,

    /// The UTC hour, 0 to 23, at which this copy checks every quote of every record once a day,
    /// in batches of 200 records that each hold the tree for themselves alone, and prints
    /// `cite audit: <n> quotes, <b> broken`, with a `cite audit: broken <path>: <pointer>` line
    /// before it for each quote that does not hold and each claim nothing could check, counted in
    /// `<b>` too. A record it cannot check at all gets one `cite audit: failed <path>: <why>` line
    /// before the summary, the audit goes on to the next record, and the summary then reads
    /// `cite audit: <n> quotes, <b> broken, <f> failed`, `<f>` counting those records. Unset, no
    /// audit runs. A remote `cite verify` must name its records, so this is the one whole-tree
    /// check of quotes a server makes.
    #[arg(long, value_name = "HOUR", value_parser = clap::value_parser!(u8).range(0..=23))]
    pub cite_audit_hour: Option<u8>,
}

// A full commit hash fixes the tree and ctx.toml for a clean clone. Tree::load also reads
// ignore rules outside the commit, such as parent .gitignore files, the global gitignore and
// .git/info/exclude; changing those between writes can make the cached set differ from a load.
type FindingsCache = Mutex<Option<(String, Arc<write::validation::Structure>)>>;

/// When the client of one request stops waiting for its answer: the moment the request reached
/// this server, on this server's own clock, plus the milliseconds the client names in
/// [`protocol::DEADLINE_HEADER`].
#[derive(Clone, Copy, Debug)]
pub struct Deadline(std::time::Instant);

impl Deadline {
    /// The deadline `headers` name, counted from `arrived`, when the request reached the server;
    /// `None` when they name none.
    ///
    /// # Errors
    ///
    /// Returns why the request names no one deadline, which the caller is answered with.
    pub fn of(
        headers: &HeaderMap,
        arrived: std::time::Instant,
    ) -> std::result::Result<Option<Self>, String> {
        let header = protocol::DEADLINE_HEADER;
        let mut named = headers.get_all(header).iter();
        let Some(value) = named.next() else {
            return Ok(None);
        };
        if named.next().is_some() {
            return Err(format!("the request names more than one {header} header"));
        }
        let milliseconds: u64 = value
            .to_str()
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .ok_or_else(|| format!("{header} is not milliseconds, a whole number"))?;
        Ok(Self::after(arrived, Duration::from_millis(milliseconds)))
    }

    /// The deadline `wait` after `arrived`; `None` when the clock cannot hold it.
    #[must_use]
    pub fn after(arrived: std::time::Instant, wait: Duration) -> Option<Self> {
        arrived.checked_add(wait).map(Self)
    }

    /// Whether the deadline has passed.
    #[must_use]
    pub fn passed(self) -> bool {
        std::time::Instant::now() >= self.0
    }
}

/// The answer to a request whose deadline passed before the server started it: `504`, nothing
/// done, and one line on standard error, `request dropped: <route> 504 <why>`. It is not
/// `write failed:`, which an alert matches: the server is not at fault, its caller gave up.
pub fn dropped(shared: &Shared, route: &str) -> Response {
    gave_up(shared, route, protocol::DEADLINE_PASSED)
}

/// The answer to a command the server stopped part-way because its deadline passed while it
/// ran: `504`, and the line [`dropped`] prints, with its own `<why>`.
pub fn abandoned(shared: &Shared, route: &str) -> Response {
    gave_up(shared, route, protocol::DEADLINE_PASSED_RUNNING)
}

/// `504` with `why`, and the line `request dropped: <route> 504 <why>` on standard error.
fn gave_up(shared: &Shared, route: &str, why: &str) -> Response {
    eprintln!(
        "{}",
        one_line(&format!("request dropped: {route} 504 {why}"))
    );
    command::error_response(shared, StatusCode::GATEWAY_TIMEOUT, why)
}

/// Everything the request handlers share: one loaded tree behind one lock, the structural
/// findings of the tree a write starts from, cached by commit, the write lease this copy holds,
/// the last health check, which a probe answers from while the tree is busy, how the follow loop
/// is doing, whether the disk holds what a failed rollback left, and the server's own
/// directories, which no answer names.
pub struct Shared {
    context: Mutex<Context>,
    findings_cache: FindingsCache,
    lease: Mutex<WriteLease>,
    health: Mutex<command::Health>,
    following: Mutex<Following>,
    /// A write's rollback failed, so the tree on disk may hold what that write left, which
    /// was never published and may have been refused. While this is set nothing reads the
    /// tree back from disk: the tree served stays the one from before the write, until the
    /// clone holds nothing the remote lacks.
    tainted: AtomicBool,
    /// Whether the index build this copy started as it came up is over ([`warm_index`]).
    /// Every request waits for it before it takes the tree: the build reads the whole share
    /// when the state directory holds no index, and a request that took the tree and then
    /// waited for that build would make every later request wait behind it, which is the
    /// whole of what this copy must not do.
    index: tokio::sync::watch::Sender<bool>,
    /// When this copy's handover ends: when the index build it started as it came up is over,
    /// plus `--handover` seconds. Unset until then, and then nothing is a handover.
    handover: OnceLock<Instant>,
    places: Places,
}

/// The server's own directories — its clone, its data directory and its state directory —
/// each with the placeholder a remote caller reads in its place, the longest first, so a
/// directory inside another is named for itself.
///
/// An error carries the paths it failed at: `reading /srv/…/data/windows: No such file or
/// directory`. Those say where this copy keeps its files, which is nothing a caller needs and
/// something an attacker maps, so every error body and every captured command output passes
/// through [`Places::hide`] before it leaves the server. The directories are read once, when
/// the server starts, which is also when their configuration is read.
struct Places(Vec<(String, &'static str)>);

impl Places {
    fn of(context: &Context) -> Self {
        let mut places: Vec<(String, &'static str)> = Vec::new();
        let mut add = |path: &Path, placeholder: &'static str| {
            for form in [Some(path.to_path_buf()), path.canonicalize().ok()]
                .into_iter()
                .flatten()
            {
                let text = form.to_string_lossy().trim_end_matches('/').to_owned();
                if text.len() > 1 && !places.iter().any(|(known, _)| *known == text) {
                    places.push((text, placeholder));
                }
            }
        };
        add(&context.tree.root, "<tree>");
        if let Ok(data) = context.data() {
            add(data.root(), "<data>");
        }
        if let Ok(state) = context.state() {
            add(state.root(), "<state>");
        }
        places.sort_by_key(|(path, _)| std::cmp::Reverse(path.len()));
        Self(places)
    }

    /// `text` with each of the server's directories replaced by its placeholder, but only
    /// where it is a complete path prefix. A caller's draft can contain a server directory's
    /// bytes in the middle of its own path (`/client/srv/tree-notes.md`): that is the
    /// caller's label and must not become the invented `/client<tree>-notes.md`.
    fn hide(&self, text: &str) -> String {
        self.0
            .iter()
            .fold(text.to_owned(), |text, (path, placeholder)| {
                hide_path(&text, path, placeholder)
            })
    }
}

/// `path` in `text`, replaced with `placeholder` only when it is a complete path prefix.
fn hide_path(text: &str, path: &str, placeholder: &str) -> String {
    let mut hidden = String::with_capacity(text.len());
    let mut after = 0;
    for (start, _) in text.match_indices(path) {
        let end = start + path.len();
        if path_starts_here(text, start) && path_ends_here(text, end) {
            hidden.push_str(&text[after..start]);
            hidden.push_str(placeholder);
            after = end;
        }
    }
    if after == 0 {
        return text.to_owned();
    }
    hidden.push_str(&text[after..]);
    hidden
}

/// Whether `start` is the start of a path token: it is at text's start, or follows the forms
/// error messages and JSON use before a path. A slash, letter or other path character before it
/// means the server directory's bytes are part of the caller's own path, not the server's.
fn path_starts_here(text: &str, start: usize) -> bool {
    text[..start].chars().next_back().is_none_or(|before| {
        before.is_whitespace() || matches!(before, '"' | '\'' | '(' | '=' | ':')
    })
}

/// Whether `end` is the end of a path token. A child of the server's directory is still hidden;
/// a name such as `<server tree>-notes.md` is not.
fn path_ends_here(text: &str, end: usize) -> bool {
    text[end..].chars().next().is_none_or(|after| {
        after == '/'
            || after.is_whitespace()
            || matches!(
                after,
                '"' | '\'' | ')' | ']' | '}' | ',' | ';' | ':' | '?' | '#' | '='
            )
    })
}

/// The write lease, as this copy has it.
struct WriteLease {
    /// The lease, once a write has taken it. A check that failed gave it up.
    held: Option<Lease>,
    /// This copy has held the lease. Another copy that holds it after that took it over from
    /// this one, which is a fault, never a handover.
    taken: bool,
    /// This copy gave the lease up because it is stopping. No write takes it again: one that
    /// did would write beside the copy that replaces this one.
    released: bool,
}

/// How the follow loop's passes are going: nothing while its last pass succeeded, and
/// otherwise since when its passes have failed. Why they fail is in the server's log, which
/// only the operator reads.
#[derive(Clone, Debug, Default)]
pub struct Following {
    pub failing_since: Option<DateTime<Utc>>,
}

impl Shared {
    /// Holds the tree a server answers from, with no lease taken yet, and makes the first
    /// health check. A probe that finds the tree busy answers from the last check, and the
    /// follow loop can take the tree before any probe gets in.
    ///
    /// # Errors
    ///
    /// Returns an error when the clone cannot be checked.
    pub fn new(context: Context) -> Result<Self> {
        let health = command::check_health(&context)?;
        let places = Places::of(&context);
        Ok(Self {
            context: Mutex::new(context),
            findings_cache: Mutex::new(None),
            lease: Mutex::new(WriteLease {
                held: None,
                taken: false,
                released: false,
            }),
            health: Mutex::new(health),
            following: Mutex::new(Following::default()),
            tainted: AtomicBool::new(false),
            index: tokio::sync::watch::channel(false).0,
            handover: OnceLock::new(),
            places,
        })
    }

    /// Starts this copy's handover, which a copy does as the index build it started as it came
    /// up ends: for `window`, a write that finds the lease held by another copy is the copy this
    /// one replaces still holding it, not two writers.
    fn open_handover(&self, window: Duration) {
        // A window too long for the clock to hold is no window anyone means: no handover.
        if let Some(ends) = Instant::now().checked_add(window) {
            let _ = self.handover.set(ends);
        }
    }

    /// The seconds a caller should wait before it asks again, when `error` — why
    /// [`Shared::hold_lease`] refused — is a rollout's handover: another copy holds the lease,
    /// or changed it while this copy was taking it, this copy has never held it, and its handover has
    /// not ended. `None` for anything else, which is a write that failed.
    fn deferral(&self, error: &anyhow::Error) -> Option<u64> {
        let pause = if let Some(held) = error.downcast_ref::<lease::HeldElsewhere>() {
            held.takeover_in()
        } else if error.downcast_ref::<lease::ChangedWhileTaken>().is_some() {
            1
        } else {
            return None;
        };
        {
            let lease = unpoisoned(&self.lease);
            if lease.taken || lease.released {
                return None;
            }
        }
        let ends = *self.handover.get()?;
        (Instant::now() < ends).then_some(pause)
    }

    /// Waits until the index build this copy started as it came up is over, however it went.
    ///
    /// The value is copied out of the channel before the wait, so none of the channel's own
    /// locks is held across it.
    pub async fn index_ready(&self) {
        let mut building = self.index.subscribe();
        loop {
            let built = *building.borrow_and_update();
            if built {
                return;
            }
            if building.changed().await.is_err() {
                return;
            }
        }
    }

    /// Whether the index build this copy started as it came up is over, however it went, as it
    /// is at this moment: [`Shared::index_ready`] without the wait.
    #[must_use]
    pub fn index_built(&self) -> bool {
        *self.index.borrow()
    }

    /// Says the index build is over, however it went.
    ///
    /// The value is replaced rather than sent: a send with nobody listening fails and keeps
    /// the old value, and this copy has no listener between the moment the wait before
    /// binding gives up and the moment the follow loop subscribes. A build that finished
    /// there would never be seen to have finished, and every request would wait for ever.
    fn index_done(&self) {
        let _ = self.index.send_replace(true);
    }

    /// `text`, as a remote caller may read it: the server's own directories are named
    /// `<tree>`, `<data>` and `<state>`, never by their paths.
    #[must_use]
    pub fn hide_paths(&self, text: &str) -> String {
        self.places.hide(text)
    }

    /// Says the disk may hold what a write whose rollback failed left.
    pub fn taint(&self) {
        self.tainted.store(true, Ordering::SeqCst);
    }

    /// Says the disk holds nothing a failed rollback left, as after a reset that succeeded.
    pub fn untaint(&self) {
        self.tainted.store(false, Ordering::SeqCst);
    }

    /// Whether the disk may hold what a write whose rollback failed left.
    pub fn tainted(&self) -> bool {
        self.tainted.load(Ordering::SeqCst)
    }

    /// Locks the loaded tree.
    ///
    /// A request handler that panicked while it held the lock poisoned it. A poisoned lock
    /// is recovered rather than refused, or one panic would stop every later request for the
    /// life of the process: the tree is put back the way somebody chose before it is handed
    /// on, because the handler may have stopped part-way through a write. Until that
    /// succeeds the lock stays poisoned, so the next caller tries again.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be put back after a holder panicked.
    pub fn tree(&self) -> Result<MutexGuard<'_, Context>> {
        self.context
            .lock()
            .or_else(|poisoned| self.recovered(poisoned))
    }

    /// Locks the loaded tree if nobody holds it, without waiting; `None` when it is held.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be put back after a holder panicked.
    pub fn try_tree(&self) -> Result<Option<MutexGuard<'_, Context>>> {
        match self.context.try_lock() {
            Ok(tree) => Ok(Some(tree)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Poisoned(poisoned)) => self.recovered(poisoned).map(Some),
        }
    }

    /// The tree a panicked holder left, put back before anyone else reads it.
    fn recovered<'lock>(
        &self,
        poisoned: PoisonError<MutexGuard<'lock, Context>>,
    ) -> Result<MutexGuard<'lock, Context>> {
        let mut tree = poisoned.into_inner();
        recover(&mut tree, self).context("recovering the tree after a request handler panicked")?;
        self.context.clear_poison();
        Ok(tree)
    }

    /// The last health check.
    pub fn last_health(&self) -> command::Health {
        unpoisoned(&self.health).clone()
    }

    /// Keeps a health check for the probes that arrive while the tree is busy.
    pub fn remember_health(&self, health: command::Health) {
        *unpoisoned(&self.health) = health;
    }

    /// How the follow loop is doing.
    pub fn following(&self) -> Following {
        unpoisoned(&self.following).clone()
    }

    /// Records whether one follow pass failed.
    fn followed(&self, failed: bool) {
        let mut following = unpoisoned(&self.following);
        let since = following.failing_since.unwrap_or_else(Utc::now);
        following.failing_since = failed.then_some(since);
    }

    /// Makes sure this copy holds the write lease, taking it on the first write.
    ///
    /// The lease is held for the life of the copy and renewed in the background, so a write
    /// costs one check rather than a round of taking and giving back. A check that fails
    /// gives this copy's handle up without freeing the lease object: the next write tries to
    /// take the lease again, at once while the object is still in this copy's name, and once
    /// the takeover window has passed when it is another copy's.
    ///
    /// # Errors
    ///
    /// Returns an error when another copy holds the lease, Cloud Storage cannot be reached,
    /// or this copy gave the lease up to stop. A caller that sees an error must write nothing.
    pub fn hold_lease(&self) -> Result<()> {
        let mut lease = unpoisoned(&self.lease);
        if lease.released {
            bail!(
                "this copy is stopping and has given its write lease up; the copy that replaces \
                 it takes writes"
            );
        }
        if let Some(held) = lease.held.as_ref() {
            if let Err(error) = held.check() {
                if let Some(held) = lease.held.take() {
                    held.forsake();
                }
                return Err(error);
            }
            return Ok(());
        }
        lease.held = lease::for_role("server")?;
        lease.taken |= lease.held.is_some();
        Ok(())
    }

    /// Gives the write lease up, which this copy does when it stops.
    ///
    /// A write whose caller hung up runs on after its request is gone, and holds the tree
    /// until it has published or put the clone back. So the tree is taken first, and the
    /// lease freed only once no write is under way: freed earlier, the copy that replaces this
    /// one could write while this one's push was still landing. A write that reaches the tree
    /// after this finds the lease given up and writes nothing.
    pub fn release_lease(&self) {
        // A tree that cannot be put back after a panic has no write under way either: the
        // holder that panicked has stopped.
        let tree = self.tree();
        if let Err(error) = &tree {
            eprintln!(
                "stopping with a tree that could not be recovered: {}",
                one_line(&format!("{error:#}"))
            );
        }
        let mut lease = unpoisoned(&self.lease);
        lease.released = true;
        if let Some(held) = lease.held.take() {
            if let Err(error) = held.release() {
                eprintln!(
                    "releasing the write lease: {}",
                    one_line(&format!("{error:#}"))
                );
            }
        }
        drop(lease);
        drop(tree);
    }
}

/// Locks the write lease, whatever a holder that panicked left: the lease keeps its own state
/// behind its own lock, so a handler that stopped mid-check left nothing to repair here.
fn unpoisoned<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(|poisoned| {
        lock.clear_poison();
        poisoned.into_inner()
    })
}

/// Puts the tree back the way somebody chose, after a holder of its lock panicked.
///
/// A clone `ctx` made is put back the way the remote has it, as a failed write's would be.
/// Anyone else's tree keeps what is in it: the next write refuses to run over uncommitted
/// work and names it. The loaded tree is then read again from disk, unless the disk may hold
/// what a failed rollback left and the tree still holds something the remote lacks
/// ([`clean_after_taint`]): then the tree served stays the one in memory.
fn recover(context: &mut Context, shared: &Shared) -> Result<()> {
    let root = context.tree.root.clone();
    let repo = Repo::open_optional(&root)?;
    if repo.as_ref().is_some_and(Repo::cloned_by_ctx) {
        Repo::open_with_credential(&root, &context.config.credentials, Access::Read)?
            .reset_to_remote()?;
        shared.untaint();
    } else if !clean_after_taint(shared, repo.as_ref())? {
        return Ok(());
    }
    context.reload()?;
    Ok(())
}

/// Whether the tree may be read back from disk: no failed rollback is known to have left
/// anything, or the tree, which somebody keeps, now holds nothing the remote lacks, so what
/// the rollback left is gone. The second clears the mark.
fn clean_after_taint(shared: &Shared, repo: Option<&Repo>) -> Result<bool> {
    if !shared.tainted() {
        return Ok(true);
    }
    let clean = match repo {
        Some(repo) => repo.unpublished()?.is_empty(),
        None => true,
    };
    if clean {
        shared.untaint();
    }
    Ok(clean)
}

/// Runs the server until the process is stopped.
///
/// A panic in a request handler is reported in one line too ([`panic_line`]): Rust's own
/// report runs to several, and on Cloud Run each is its own log entry.
///
/// # Errors
///
/// Returns an error when a listener cannot be bound or an HTTP server stops with one.
pub fn serve(
    context: Context,
    arguments: &ServeArgs,
    sink: &mut Sink<'_>,
    held: Option<std::fs::File>,
) -> Result<Outcome> {
    std::panic::set_hook(Box::new(|info| {
        let location = info.location().map(ToString::to_string);
        eprintln!("{}", panic_line(info.payload_as_str(), location.as_deref()));
    }));
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("starting the server runtime")?;
    runtime.block_on(run(context, arguments, sink, held))?;
    Ok(Outcome::Pass)
}

/// The line a panic in the server writes to standard error: where it happened and what it
/// said, as [`one_line`] gives any text it quotes.
fn panic_line(payload: Option<&str>, location: Option<&str>) -> String {
    let payload = payload.unwrap_or("a payload that is not text");
    let line = match location {
        Some(location) => format!("the server panicked at {location}: {payload}"),
        None => format!("the server panicked: {payload}"),
    };
    one_line(&line)
}

async fn run(
    context: Context,
    arguments: &ServeArgs,
    sink: &mut Sink<'_>,
    held: Option<std::fs::File>,
) -> Result<()> {
    if arguments.listen.is_none()
        && arguments.tailnet_listen.is_none()
        && arguments.local_listen.is_none()
    {
        bail!("ctx serve needs one or more of --listen, --tailnet-listen and --local-listen");
    }
    // The tailnet tags and the local door are checked first, before this copy puts its clone
    // back, builds its index or binds a port.
    let tailnet_tags = tailnet_tags(arguments)?;
    let kubernetes = arguments.kubernetes.verifier()?;
    let local = match arguments.local_listen {
        Some(address) => Some((address, local_caller(address, arguments)?)),
        None => None,
    };
    // A Cloud Run rollout runs the old copy and the new one at once, and the write lease is
    // what keeps one of them the only writer. A copy on Cloud Run with no lease bucket would
    // take no lease and write beside the other, so it does not start. Cloud Run reaches a
    // copy through `--listen`, and names the service it runs in `K_SERVICE`.
    if lease::bucket().is_none()
        && (arguments.listen.is_some() || std::env::var_os("K_SERVICE").is_some())
    {
        bail!(
            "ctx serve on Cloud Run needs CTX_LEASE_BUCKET: a rollout runs two copies at once, \
             and the write lease is what keeps one of them the only writer"
        );
    }
    // Two copies on one clone would reset it under each other's writes, so `ctx` took the
    // clone for this copy before it touched anything (`git::try_hold_clone`). Holding the file
    // open here holds that lock for as long as this copy runs. On Cloud Run each copy has a
    // filesystem of its own, so this is for a clone that persists.
    //
    // A copy that found its tree through the working directory or the user configuration,
    // rather than `--memory`, reaches here with none: nothing had a root to take then. It
    // takes the clone now, before the reset below. Taking it a second time in this process
    // would refuse this very copy, so it is taken only when none was passed in.
    let _serving = match held {
        Some(held) => Some(held),
        None => match Repo::open_optional(&context.tree.root)? {
            Some(repo) => Some(repo.hold_as_the_owner("serve")?),
            None => None,
        },
    };
    // A copy that stopped mid-write leaves files behind; the remote is the record.
    let credentials = context.config.credentials.clone();
    let context = reset_clone(context, &credentials)?;
    // The first health check is made here, before any port is bound: a probe that finds the
    // tree busy answers from the last check, and the first follow pass may hold the tree
    // before any probe gets in. A clone that cannot be checked is one no write can start from.
    let shared = Arc::new(Shared::new(context).context("checking the clone before serving it")?);
    // The record index is replayed from every window on the share whenever the state
    // directory holds none, which a container's does at every start, and the first caller to
    // need one used to wait that replay out under the tree lock, with every other caller
    // behind it. It is built here instead, before any port is bound, so the deployment's
    // startup probe holds traffic while it runs, and it holds the tree for no part of itself.
    // The listeners wait no longer than `--index-wait` for it, because a startup probe gives
    // a container a bounded time to accept a connection and a share whose replay outlasts
    // that still needs serving; a request that arrives then waits for the rest of the build
    // before it takes the tree ([`Shared::index_ready`]).
    // `ctx open` reads every window's delta on the share the first time a process answers it,
    // which took the first caller after a restart 12.8 s while the next took 29 ms. Those
    // deltas are read here too, beside the index build and under the same bound, so the
    // first caller finds them read ([`warm_open`]).
    warm_index(Arc::clone(&shared), Duration::from_secs(arguments.handover));
    let open = warm_open(Arc::clone(&shared));
    wait_for_warm_up(&shared, open, arguments.index_wait).await;
    let mut servers = Vec::new();
    // A container runtime stops this copy with SIGTERM before the copy that replaces it
    // writes. Every listener stops on that signal, and the lease is given up afterwards.
    let (stop, _) = tokio::sync::watch::channel(false);

    // The deployment's startup probe connects to the ingress port, so it is bound first.
    if let Some(address) = arguments.listen {
        let audience = arguments
            .audience
            .as_deref()
            .ok_or_else(|| anyhow!("--listen needs --audience (CTX_SERVER_AUDIENCE)"))?;
        if let Some(member) = &arguments.member_audience {
            crate::member_login::validate_client_id(member).context("--member-audience")?;
        }
        // Anyone with a Google account can mint a token for any audience, so the audience
        // says which server a caller meant, not who the caller is. Cloud Run's invoker check
        // is declared in another repository and cannot be read from here, so this copy keeps
        // its own list and refuses to start without one.
        let allowed = identity::Allowed::parse(&arguments.allow_principal).context(
            "--listen needs --allow-principal (CTX_SERVER_PRINCIPALS): who may call this server",
        )?;
        let google = identity::Google::new(
            arguments.google_keys.clone(),
            audience,
            arguments.member_audience.as_deref(),
            allowed,
        )?;
        let identity = Identity::Ingress(Arc::new(identity::Ingress::new(google, kubernetes)));
        servers.push(serve_door(sink, "listen", address, identity, &shared, &stop).await?);
    }

    if let Some(address) = arguments.tailnet_listen {
        // The caller's name on this port is a header the Tailscale sidecar sets, which only
        // the sidecar beside this process can be trusted to set. An address off the loopback
        // interface would let anything that can reach the port name itself.
        if !address.ip().is_loopback() {
            bail!(
                "--tailnet-listen takes a loopback address: the sidecar runs beside this process"
            );
        }
        let identity = Identity::Tailscale(tailnet_tags);
        servers.push(serve_door(sink, "tailnet-listen", address, identity, &shared, &stop).await?);
    }

    if let Some((address, caller)) = local {
        let identity = Identity::Local(Arc::new(caller));
        servers.push(serve_door(sink, "local-listen", address, identity, &shared, &stop).await?);
    }
    let following = follow(Arc::clone(&shared), arguments.pull_interval);
    let audit = arguments
        .cite_audit_hour
        .map(|hour| audit::schedule(Arc::clone(&shared), hour));
    let signalled = tokio::spawn(async move {
        match terminated().await {
            Ok(()) => drop(stop.send(true)),
            Err(error) => eprintln!(
                "the server cannot watch for SIGTERM: {}",
                one_line(&format!("{error:#}"))
            ),
        }
    });

    for server in servers {
        server.await.context("the HTTP server stopped")??;
    }
    signalled.abort();
    following.abort();
    if let Some(audit) = audit {
        audit.abort();
    }
    // Every connection is closed, so the lease this copy holds is given up here: the copy that
    // replaces it writes at once instead of waiting out the takeover window. A write whose
    // caller hung up may still be running, and the release waits for it. The release talks to
    // Cloud Storage with a blocking client, so it runs off the runtime. The request log's last
    // lines are written before the process exits.
    let releasing = Arc::clone(&shared);
    tokio::task::spawn_blocking(move || {
        releasing.release_lease();
        request_log::flush(LAST_LINES_WAIT);
    })
    .await
    .context("releasing the write lease")?;
    Ok(())
}

/// The one caller of `--local-listen` at `address`, read from `--local-caller`.
///
/// Every request at that door is this one person, with no proof asked, which holds only on a
/// machine with one person on it. So the address is a loopback one, and a deployment that
/// several copies or people share never opens the door: one beside Cloud Run's ingress
/// (`--listen`), one that leases (`CTX_LEASE_BUCKET`), and one on Cloud Run, which names its
/// services in `K_SERVICE` and its jobs in `CLOUD_RUN_JOB`.
fn local_caller(address: SocketAddr, arguments: &ServeArgs) -> Result<Caller> {
    if !address.ip().is_loopback() {
        bail!(
            "--local-listen takes a loopback address: every request there is the \
             --local-caller, so anything that could reach the port would read and write as them"
        );
    }
    if arguments.listen.is_some() {
        bail!(
            "--local-listen is for a machine with one person on it, and --listen is Cloud Run's \
             ingress, which everyone the deployment allows reaches"
        );
    }
    if lease::bucket().is_some() {
        bail!(
            "--local-listen is for a machine with one person on it, and CTX_LEASE_BUCKET is \
             set, which only a deployment that several copies share needs"
        );
    }
    for variable in ["K_SERVICE", "CLOUD_RUN_JOB"] {
        if std::env::var_os(variable).is_some() {
            bail!(
                "--local-listen is for a machine with one person on it, and {variable} is set: \
                 this runs on Cloud Run"
            );
        }
    }
    let caller = arguments.local_caller.as_deref().ok_or_else(|| {
        anyhow!(
            "--local-listen needs --local-caller (CTX_SERVER_LOCAL_CALLER): the one person \
             every request there is"
        )
    })?;
    identity::local(caller).context("--local-caller (CTX_SERVER_LOCAL_CALLER)")
}

/// Binds one listener, says where ([`announce`]), and serves the routes of `identity` on it
/// until `stop` says to stop.
async fn serve_door(
    sink: &mut Sink<'_>,
    label: &str,
    address: SocketAddr,
    identity: Identity,
    shared: &Arc<Shared>,
    stop: &tokio::sync::watch::Sender<bool>,
) -> Result<tokio::task::JoinHandle<std::io::Result<()>>> {
    let listener = TcpListener::bind(address)
        .await
        .with_context(|| format!("binding {address}"))?;
    announce(sink, label, listener.local_addr()?)?;
    let router = router(Arc::clone(shared), identity);
    Ok(tokio::spawn(
        axum::serve(listener, router)
            .with_graceful_shutdown(stopped(stop.subscribe()))
            .into_future(),
    ))
}

/// The longest a stopping copy waits for the request log's last lines to reach standard output.
const LAST_LINES_WAIT: Duration = Duration::from_secs(2);

/// Resolves when the server is asked to stop.
async fn stopped(mut stop: tokio::sync::watch::Receiver<bool>) {
    let _ = stop.changed().await;
}

/// Resolves when this process is asked to stop, the way a container runtime asks.
async fn terminated() -> Result<()> {
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("watching for SIGTERM")?;
    tokio::select! {
        _ = terminate.recv() => Ok(()),
        interrupted = tokio::signal::ctrl_c() => interrupted.context("watching for an interrupt"),
    }
}

/// Starts the server from `main`: throws away whatever a stopped copy left in a clone `ctx`
/// made itself, and refuses to start in anyone else's tree while it holds work the remote does
/// not have.
///
/// A copy can stop mid-write and leave uncommitted files, a rebase git stopped part-way
/// through, a commit the remote does not have, or the lock file of a git it was killed in. In a
/// clone made from `CTX_MEMORY_REMOTE`, as a container's is, none of that is anybody's work:
/// the remote is the record, and a commit left behind is one whose caller was told the write
/// failed. So all of it goes, the lock files first, since a lock left there would fail the
/// reset that puts the clone back. A lock a git still holds is kept: this copy is the only
/// `ctx serve` in the clone ([`Repo::hold_as_the_server`]) and nothing else of `ctx`'s is
/// running, but a person's own git may be, and a killed copy's git outlives it, so only a lock
/// old enough to be nobody's goes ([`Repo::remove_stale_locks`]).
///
/// In a tree somebody keeps and works in, the same things are theirs. Resetting it once cost
/// a person every uncommitted change in their checkout, and a commit they had not pushed would
/// reach `main` with the server's first push, with none of the checks a write gets. So the
/// server names what is there and stops, and leaves it for its owner to push, stash or remove.
fn reset_clone(context: Context, credentials: &crate::credentials::Config) -> Result<Context> {
    let root = context.tree.root.clone();
    let Some(repo) = Repo::open_optional(&root)? else {
        return Ok(context);
    };
    if !repo.cloned_by_ctx() {
        let work = repo.unpublished()?;
        if !work.is_empty() {
            bail!(
                "{} holds work the remote does not have, and ctx serve throws away only what is \
                 in a clone it made itself from {}, and publishes nothing it did not check; \
                 commit and push it, stash it or remove it first:\n  {}",
                root.display(),
                crate::git::REMOTE_ENV,
                work.join("\n  ")
            );
        }
        return Ok(context);
    }
    for lock in repo.remove_stale_locks()? {
        eprintln!(
            "ctx serve: removed {}, a lock file a stopped git left in the clone",
            lock.display()
        );
    }
    if repo.wedged()?.is_none() && repo.uncommitted()?.is_empty() {
        return Ok(context);
    }
    repo.with_credential(credentials, Access::Read)?
        .discard_strays()?;
    context.reopen()
}

/// What the follow loop prints, at most once every [`HEARTBEAT_EVERY`], while its passes
/// succeed. An alert on its absence catches a pass that never ends and a copy that is down.
/// A failed pass prints `following main: <why>` instead, as one line ([`one_line`]):
/// git's error runs to several lines, and on Cloud Run each line is its own log entry. The
/// heartbeat starts with other words, so a match on that failure line never matches it.
const HEARTBEAT: &str = "follow heartbeat: ok";

/// The longest the follow loop goes between two heartbeats while its passes succeed.
const HEARTBEAT_EVERY: Duration = Duration::from_secs(300);

/// Follows `main` and the windows the fetch job writes.
///
/// Every interval: fast-forward the clone and reload the tree when the commit moved, under
/// the one writer lock, and index the windows that appeared on the share, which takes no
/// lock. A record a person merges on GitHub is searchable within one interval. How each pass
/// went is kept for `/healthz`, and said on standard error: each failed pass, and a heartbeat
/// while they succeed.
///
/// After each pass it embeds, with the tree free, the records a large commit left without a
/// vector ([`embed_changed`]).
///
/// The first pass waits for the index this copy built as it started ([`warm_index`]): a pass
/// beside that build would replay the same windows a second time.
fn follow(shared: Arc<Shared>, interval: u64) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let period = Duration::from_secs(interval.max(1));
        let mut heard: Option<std::time::Instant> = None;
        let mut failed = BTreeSet::new();
        shared.index_ready().await;
        loop {
            tokio::time::sleep(period).await;
            let following = Arc::clone(&shared);
            let followed = tokio::task::spawn_blocking(move || follow_once(&following)).await;
            let failure = match followed {
                Ok(Ok(())) => None,
                Ok(Err(error)) => Some(format!("{error:#}")),
                Err(error) => Some(format!("the follow pass stopped: {error}")),
            };
            match &failure {
                Some(why) => eprintln!("following main: {}", one_line(why)),
                None if heard.is_none_or(|at| at.elapsed() >= HEARTBEAT_EVERY) => {
                    eprintln!("{HEARTBEAT}");
                    heard = Some(std::time::Instant::now());
                }
                None => {}
            }
            shared.followed(failure.is_some());
            let embedding = Arc::clone(&shared);
            let mut asked = std::mem::take(&mut failed);
            let embedded = tokio::task::spawn_blocking(move || {
                let embedded = embed_changed(&embedding, EMBED_FOR, &mut asked);
                (embedded, asked)
            })
            .await;
            let left = match embedded {
                Ok((embedded, asked)) => {
                    failed = asked;
                    embedded.err().map(|error| format!("{error:#}"))
                }
                Err(error) => Some(format!("it stopped: {error}")),
            };
            if let Some(why) = left {
                eprintln!("embedding the changed records: {}", one_line(&why));
            }
        }
    })
}

/// Builds this copy's record index, catches it up to the windows on the share, and then builds
/// the search index of the tree it serves.
///
/// The record index is in the state directory, which a container's image does not carry, so it
/// is replayed from every window on the share at every start. That replay is started here, as
/// the server starts, rather than left to the first caller that needs an index or to the
/// first follow pass, and it holds the tree for no part of itself. The search index lives in the
/// loaded tree, so its build holds the tree. A request still waits for both — the indexes it
/// would read are the ones being built — but it waits in [`Shared::index_ready`], before it
/// takes the tree, so the wait is the build's own and no request waits for the tree a request
/// before it is holding only to wait for the build.
///
/// [`Shared::index_ready`] says when the build is over, however it went: a failure is one
/// line on standard error, and the next follow pass tries again. A tree that keeps no index —
/// one whose `ctx.toml` names no `id` — is such a failure, and the copy serves what needs
/// none. A search index that failed to build is built by the first search, as before.
///
/// The copy's handover, `handover` long, starts as the build ends, before any request waiting
/// for the build goes on: no write reaches the tree sooner, whether a startup probe on
/// `/v1/ready` held traffic until now or a request waited out the rest of the build
/// ([`Shared::open_handover`]).
///
/// Which directories it reads, and what of the share the index holds whole (the tree's rule and
/// citations, [`Keep::read_now`]), are taken under the tree lock, as a follow pass takes them,
/// and the lock is given back before the record index's build.
fn warm_index(shared: Arc<Shared>, handover: Duration) {
    tokio::spawn(async move {
        let building = Arc::clone(&shared);
        let indexed = tokio::task::spawn_blocking(move || {
            // The guard goes before the replay: the record index's build holds no tree.
            let windows = building
                .tree()
                .and_then(|context| Ok((dirs_of(&context)?, Keep::read_now(&context)?)))
                .and_then(|((data, state), keep)| index_windows(&data, &state, &keep));
            // The digests of the records' citations are written here too, so the first command
            // after a start does not read every record's citations while it holds the tree.
            // The context keeps that it found them held, so that command reads nothing more.
            let citations = windows.and_then(|()| {
                building.tree().and_then(|context| {
                    let (data, state) = dirs_of(&context)?;
                    Store::load(&data, &state, &Keep::of(&context)?)
                        .map(drop)
                        .context("noting the tree's citations")
                })
            });
            // The search index is built here too, so the first search after a start does not
            // build it while it holds the tree. Later reloads carry it (`Context::replace`).
            let search = building.tree().and_then(|context| {
                context
                    .index()
                    .map(drop)
                    .context("building the search index")
            });
            citations.and(search)
        })
        .await;
        match indexed {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!(
                "building the record index: {}",
                one_line(&format!("{error:#}"))
            ),
            Err(error) => eprintln!("building the record index: the build stopped: {error}"),
        }
        shared.open_handover(handover);
        shared.index_done();
    });
}

/// Waits for the index build and the read [`warm_open`] started, both together for no longer
/// than `index_wait` seconds, and says on standard error which of them is still running when
/// that time is up. Neither is stopped then: the listeners bind, and each goes on beside them.
/// `0` waits for nothing.
async fn wait_for_warm_up(shared: &Shared, open: tokio::task::JoinHandle<()>, index_wait: u64) {
    if index_wait == 0 {
        return;
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(index_wait);
    if tokio::time::timeout_at(deadline, shared.index_ready())
        .await
        .is_err()
    {
        eprintln!(
            "the record index is still being built after {index_wait}s: binding the listeners \
             now, and a request waits for the rest of it"
        );
    }
    if tokio::time::timeout_at(deadline, open).await.is_err() {
        eprintln!(
            "the window deltas ctx open reads are still being read after {index_wait}s: binding \
             the listeners now, and an open reads the ones not read yet itself"
        );
    }
}

/// Reads every window's delta `ctx open` reads into this process's cache of them
/// ([`delta::read_for_open`]), so the first `ctx open` this copy answers reads none itself.
///
/// Which windows directory it reads is taken under the tree lock, and the lock is given back
/// before the read. The read holds no lock a request takes, so a request that arrives while it
/// runs is answered as it would have been without it. A failure is one line on standard
/// error, and the first `ctx open` reads what it needs, as it did before this existed.
fn warm_open(shared: Arc<Shared>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let read = tokio::task::spawn_blocking(move || {
            let windows = {
                let tree = shared.tree()?;
                // `ctx open` reads no delta for a tree with no source, so none is read for it.
                if tree.config.sources.is_empty() {
                    return Ok(());
                }
                tree.data()?.windows()
            };
            delta::read_for_open(&windows)
        })
        .await;
        match read {
            Ok(Ok(())) => {}
            Ok(Err(error)) => eprintln!(
                "reading the window deltas ctx open reads: {}",
                one_line(&format!("{error:#}"))
            ),
            Err(error) => {
                eprintln!("reading the window deltas ctx open reads: the read stopped: {error}");
            }
        }
    })
}

/// One pass of the follow loop.
///
/// The pull takes the tree, because it rewrites the files the tree was read from. The windows
/// are indexed after it, with the tree free: that reads the share and writes this copy's own
/// index, which every caller opens for itself and SQLite's own locking covers. A pass used to
/// hold the tree for all of it, so a copy whose state directory was empty — a container's is
/// at every start — held it for as long as replaying every window on the share took, and
/// every read waited that out.
///
/// Which directories it indexes is read under that same lock, after the pull: a pull can
/// bring a `ctx.toml` that names other ones, and the pass must index what a read now reads. So
/// is what it keeps whole. A pass that finds no usable index, as after a failed start build or
/// the restore step after a hand edit of the share, rebuilds it holding whole what the tree
/// cites, as the start does ([`Keep::read_now`]). Any other pass only reads new windows in,
/// under the eligibility rule with no citation read ([`Keep::without_citations`]): the windows
/// a fetch wrote since the last pass hold no message the rule drops, the fetch having left
/// those out, and a read that names a message noted without its body reads it from its window.
/// [`Keep::for_load`] makes that choice, as a `ctx resolve` or a `ctx cite verify --live` does.
///
/// A failed pull is not the end of the pass: the windows the fetch job wrote are on the
/// share, not in the clone, so they are still indexed while the remote is unreachable.
///
/// A tree that is not a git repository has no `main` to follow. Every other failure — git
/// unable to open the clone, GitHub refusing the token a pull needs — is the loop failing,
/// and is reported.
fn follow_once(shared: &Shared) -> Result<()> {
    let (pulled, dirs) = {
        let mut tree = shared.tree()?;
        let root = tree.tree.root.clone();
        let pulled = match Repo::open_optional(&root) {
            Ok(Some(repo)) => follow_main(repo, &mut tree, shared),
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        let dirs = dirs_of(&tree).and_then(|dirs| Ok((dirs, Keep::for_load(&tree)?)));
        (pulled, dirs)
    };
    let indexed = dirs.and_then(|((data, state), keep)| index_windows(&data, &state, &keep));
    pulled.and(indexed)
}

/// How long the follow loop embeds for after a pass, but for the call it has begun: the next pull
/// waits for it.
const EMBED_FOR: Duration = Duration::from_secs(30);

/// The failed calls in a row that end it sooner: the model is away, and not refusing one text.
const EMBED_FAILURES: usize = 3;

/// Embeds the records the search index has no vector for ([`crate::index::Index::carry`]), one at
/// a time, for up to `most`. The tree is held only to read a record's text and to put its vector
/// in, never for a call to the model, so a commit that changes thousands of records keeps no
/// request waiting. What is left goes to the next pass. A record whose call fails joins `failed`,
/// which one call hands to the next, and is asked for again once no other record waits: so a text
/// the model always refuses keeps no other from its vector.
///
/// # Errors
///
/// Returns why the first call that failed did, once the others are made.
fn embed_changed(shared: &Shared, most: Duration, failed: &mut BTreeSet<PathBuf>) -> Result<()> {
    let started = std::time::Instant::now();
    let mut first = None;
    let mut in_a_row = 0;
    while started.elapsed() < most && in_a_row < EMBED_FAILURES {
        let next = shared.tree()?.unembedded(failed);
        let Some(next) = next else {
            failed.clear();
            break;
        };
        match next.embed() {
            Ok(vector) => {
                shared.tree()?.embedded(&next, vector);
                in_a_row = 0;
            }
            Err(error) => {
                failed.insert(next.rel);
                first.get_or_insert(error);
                in_a_row += 1;
            }
        }
    }
    first.map_or(Ok(()), Err)
}

/// Where the tree as it is loaded now keeps the share's windows and this copy's index.
fn dirs_of(tree: &Context) -> Result<(DataDir, StateDir)> {
    Ok((tree.data()?.clone(), tree.state()?.clone()))
}

/// Brings the clone up to the remote: puts a clone `ctx` made back the way the remote has it
/// when it holds anything of its own, fast-forwards it, and reloads the tree when either
/// changed it.
///
/// A copy that writes nothing still serves its tree, so what a failed rollback left in a clone
/// `ctx` made goes here, within one interval, rather than at the next write. Until it goes,
/// the tree served stays the one read before: what is on disk is what a failed write left,
/// which was never published and may have been refused. In a tree somebody keeps nothing of
/// theirs is thrown away, so after a failed rollback the tree is not read back from disk,
/// whatever the pull moved, until it holds nothing the remote lacks ([`clean_after_taint`]).
fn follow_main(repo: Repo, tree: &mut Context, shared: &Shared) -> Result<()> {
    let repo = repo.with_credential(&tree.config.credentials, Access::Read)?;
    let before = repo.head().ok();
    let discarded = repo.discard_strays()?;
    if repo.cloned_by_ctx() {
        // The clone is the way the remote has it now, whatever a failed rollback left.
        shared.untaint();
    }
    let pulled = repo.pull_ff_only();
    let tainted = shared.tainted();
    if !clean_after_taint(shared, Some(&repo))? {
        return pulled;
    }
    if tainted || discarded || repo.head().ok() != before {
        tree.reload()?;
    }
    pulled
}

/// Reads into this copy's index every completed window it has not read yet, oldest first,
/// holding whole what `keep` keeps.
///
/// [`Store::load`] records each window it reads, so later passes read only missing windows,
/// including backfills whose identifiers precede windows the index already holds.
fn index_windows(data: &DataDir, state: &StateDir, keep: &Keep<'_>) -> Result<()> {
    Store::load(data, state, keep)
        .map(drop)
        .context("bringing this copy's record index up to the share")
}

/// Prints one bound address, so a caller that asked for port 0 can find it.
fn announce(sink: &mut Sink<'_>, label: &str, address: SocketAddr) -> Result<()> {
    writeln!(sink.out, "{label} {address}")?;
    sink.out.flush()?;
    Ok(())
}

/// The routes one listener answers. The listener decides how a caller is identified, and each
/// request it answers is one line of the request log ([`request_log`]). At the local door every
/// request, to any path, axum's own `404` and `405` answers included, is first checked for a
/// web page's ([`no_web_page`]). Every answer names the server's protocol version
/// ([`name_protocol`]).
fn router(shared: Arc<Shared>, identity: Identity) -> Router {
    let door = identity.door();
    let local = matches!(identity, Identity::Local(_));
    let routes = Router::new()
        .route(protocol::HEALTH_ROUTE, get(command::healthz))
        .route(protocol::PROTOCOL_ROUTE, get(command::protocol_version))
        .route(protocol::READY_ROUTE, get(ready))
        .route(protocol::COMMAND_ROUTE, post(command::command))
        .route(protocol::PUT_ROUTE, post(write::put))
        .route(protocol::PUT_BATCH_ROUTE, post(write::put_batch))
        .route(protocol::DELETE_ROUTE, post(write::delete))
        .route(protocol::CHANGE_ROUTE, post(write::change))
        .route(protocol::MARKER_ROUTE, post(write::marker_advance))
        .route(protocol::PAGE_ROUTE, post(write::marker_page))
        .route(protocol::CONTEXT_ROUTE, get(context::window_context))
        .route(protocol::SCOPED_CONTEXT_ROUTE, get(context::scoped_context))
        .with_state(Listener {
            shared: Arc::clone(&shared),
            identity,
        });
    let routes = if local {
        routes.layer(axum::middleware::from_fn_with_state(shared, no_web_page))
    } else {
        routes
    };
    routes
        .layer(axum::middleware::from_fn_with_state(door, request_log::log))
        .layer(axum::middleware::map_response(name_protocol))
}

/// Answers `GET /v1/ready` ([`protocol::READY_ROUTE`]): `200` with `{"ready": true}` once the
/// index build this copy started as it came up is over, done or failed, and `503` with
/// `{"ready": false}` until then, each body with `protocol`, the version the server speaks. Over
/// is what [`Shared::index_ready`] waits for, so a copy that answers `200` has no request
/// waiting on that build.
///
/// A deployment's startup probe reads it, and a probe carries no token, so like `/healthz` it
/// takes no identity and touches no tree. It never waits: it reads whether the build is over at
/// that moment ([`Shared::index_built`]). The `503` is a copy starting as it should, so the
/// request log files it as a warning ([`request_log::Starting`]), not as a server error.
async fn ready(State(listener): State<Listener>) -> Response {
    let ready = listener.shared.index_built();
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({ "ready": ready, "protocol": protocol::VERSION });
    let mut response = (status, Json(body)).into_response();
    if !ready {
        response.extensions_mut().insert(request_log::Starting);
    }
    response
}

/// Names this server's protocol version on an answer, in [`protocol::VERSION_HEADER`]: every
/// answer, a refusal, a `404` and a probe's among them, so a client and a deployment can read it
/// whatever they asked. It waits for nothing, so its future is ready at once.
fn name_protocol(mut response: Response) -> std::future::Ready<Response> {
    response.headers_mut().insert(
        protocol::VERSION_HEADER,
        HeaderValue::from(protocol::VERSION),
    );
    std::future::ready(response)
}

/// Answers `401` to a request at the local door that a web page sent
/// ([`identity::local_request`]), before any route sees it.
async fn no_web_page(State(shared): State<Arc<Shared>>, request: Request, next: Next) -> Response {
    match identity::local_request(request.headers()) {
        Ok(()) => next.run(request).await,
        Err(error) => {
            command::error_response(&shared, StatusCode::UNAUTHORIZED, &format!("{error:#}"))
        }
    }
}

/// How one listener identifies its callers.
#[derive(Clone)]
pub enum Identity {
    /// Ingress: bearer tokens from the configured identity providers.
    Ingress(Arc<identity::Ingress>),
    /// The Tailscale sidecar on loopback: the login header it sets for a user device, and,
    /// when the deployment allows tags, a tagged node tailscaled names.
    Tailscale(Option<Arc<identity::TailnetTags>>),
    /// A machine with one person on it, on loopback: that person, whichever of its processes
    /// sent the request, unless a web page did, which [`router`] refuses before any route.
    ///
    /// Each handler takes the listener's state by value, which clones it for every request, so
    /// the caller is shared rather than copied there.
    Local(Arc<Caller>),
}

impl Identity {
    /// The door of the request log this listener is.
    const fn door(&self) -> request_log::Door {
        match self {
            Self::Ingress(_) => request_log::Door::IdentityToken,
            Self::Tailscale(_) => request_log::Door::Tailnet,
            Self::Local(_) => request_log::Door::Local,
        }
    }
}

/// One listener's state: the shared tree and the identity rule of its port.
#[derive(Clone)]
pub struct Listener {
    pub shared: Arc<Shared>,
    pub identity: Identity,
}

impl Listener {
    /// Identifies the caller of one request, by the rule of the port it arrived on.
    ///
    /// # Errors
    ///
    /// Returns an error when the request carries no identity this listener accepts.
    pub async fn caller(&self, headers: &HeaderMap) -> Result<Caller> {
        match &self.identity {
            Identity::Ingress(ingress) => ingress.caller(headers).await,
            Identity::Tailscale(tags) => identity::tailscale(headers, tags.as_deref()).await,
            Identity::Local(caller) => Ok(Caller::clone(caller)),
        }
    }
}

/// The tagged nodes the tailnet listener answers, as `--tailnet-allow-tag` and
/// `--tailscale-socket` name them, or `None` when no tag is allowed.
///
/// # Errors
///
/// Returns an error when a tag is malformed, or tags are allowed without `--tailnet-listen` or
/// without `--tailscale-socket`, so a deployment that meant to admit a tagged node never starts
/// in a shape that would refuse it, or answer it on a port nothing guards.
fn tailnet_tags(arguments: &ServeArgs) -> Result<Option<Arc<identity::TailnetTags>>> {
    let tags = identity::tags(&arguments.tailnet_allow_tag)
        .context("--tailnet-allow-tag (CTX_SERVER_TAILNET_TAGS)")?;
    if tags.is_empty() {
        return Ok(None);
    }
    if arguments.tailnet_listen.is_none() {
        bail!("--tailnet-allow-tag needs --tailnet-listen: tagged nodes reach only that port");
    }
    let socket = arguments
        .tailscale_socket
        .as_deref()
        .filter(|socket| !socket.as_os_str().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "--tailnet-allow-tag needs --tailscale-socket (CTX_TAILSCALE_SOCKET): tailscaled's \
                 local API is what names a tagged node"
            )
        })?;
    Ok(Some(Arc::new(identity::TailnetTags::new(tags, socket)?)))
}

/// How many completed fetch windows the tree's data directory holds.
///
/// # Errors
///
/// Returns an error when the data directory cannot be resolved or read.
pub fn window_count(context: &Context) -> Result<usize> {
    let data = context.data()?;
    Ok(windows::after(&data.windows(), None)?.len())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::future::IntoFuture as _;
    use std::sync::Arc;

    use anyhow::{Context as _, Result};
    use axum::extract::State;
    use serde_json::{json, Value};

    use super::request_log::Starting;
    use super::{
        dirs_of, embed_changed, follow_once, panic_line, ready, router, Identity, Listener, Places,
        Shared, EMBED_FAILURES, EMBED_FOR,
    };
    use crate::context::Context;
    use crate::embed::{Embed, Embedding};
    use crate::pointer::Pointer;
    use crate::protocol;
    use crate::store::Store;

    /// A panic's report is one line whatever its message holds, names where the panic
    /// happened, and carries no credential.
    #[test]
    fn a_panic_is_reported_in_one_line() {
        // The token is built from parts so the source holds no literal that secret scanning
        // reads as a live token.
        let message = format!(
            "failed\nat line two\u{1b}[2J with ghp_{}",
            "A1b2C3d4E5f6G7h8I9j0K1l2"
        );
        let line = panic_line(Some(message.as_str()), Some("src/server/write.rs:42:7"));
        assert!(
            line.starts_with("the server panicked at src/server/write.rs:42:7: failed at line two"),
            "{line}"
        );
        assert!(!line.chars().any(char::is_control), "{line}");
        assert!(
            line.contains("[redacted]") && !line.contains("ghp_"),
            "{line}"
        );
        assert_eq!(
            panic_line(None, None),
            "the server panicked: a payload that is not text"
        );
    }

    /// A server directory is replaced only when it is a path of the server's, not when its
    /// bytes stand inside a caller's own path.
    #[test]
    fn a_server_path_is_hidden_only_as_a_complete_path_prefix() {
        let places = Places(vec![("/srv/ctx/tree".to_owned(), "<tree>")]);
        assert_eq!(
            places.hide("reading /srv/ctx/tree/decisions/note.md: denied"),
            "reading <tree>/decisions/note.md: denied"
        );
        assert_eq!(places.hide(r#"path="/srv/ctx/tree""#), r#"path="<tree>""#);
        assert_eq!(
            places.hide("/client/srv/ctx/tree-notes.md"),
            "/client/srv/ctx/tree-notes.md"
        );
        assert_eq!(
            places.hide("/srv/ctx/tree-notes.md"),
            "/srv/ctx/tree-notes.md"
        );
    }

    /// A handler that panics while it holds the tree lock poisons the lock. Every later
    /// request used to be refused for the life of the process; the next holder recovers the
    /// tree instead.
    #[test]
    #[allow(
        clippy::panic,
        reason = "the test is a handler that panics while it holds the lock"
    )]
    fn a_panic_under_the_tree_lock_does_not_stop_the_server() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-poisoned-tree-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        let shared = Arc::new(Shared::new(Context::open(&root)?)?);
        let holder = Arc::clone(&shared);
        let panicked = std::thread::spawn(move || {
            let _tree = holder.tree();
            panic!("a handler failed while it held the tree");
        })
        .join();
        let after = shared.tree().map(|tree| tree.tree.root.clone());
        let again = shared.tree().map(|tree| tree.tree.root.clone());
        std::fs::remove_dir_all(&root)?;

        assert!(panicked.is_err(), "the handler did not panic");
        assert_eq!(after.ok().as_deref(), Some(root.as_path()));
        assert_eq!(again.ok().as_deref(), Some(root.as_path()));
        Ok(())
    }

    /// A copy gives its lease up as it stops. A write that reaches the tree after that — one
    /// whose caller hung up, still queued behind the write before it — would take the lease
    /// again and write beside the copy that replaced this one, so it is refused.
    #[test]
    fn a_copy_that_gave_its_lease_up_writes_nothing_more() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-released-lease-{}", std::process::id()));
        std::fs::create_dir_all(&root)?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        let shared = Shared::new(Context::open(&root)?)?;
        let before = shared.hold_lease();
        shared.release_lease();
        let after = shared.hold_lease();
        std::fs::remove_dir_all(&root)?;

        assert!(before.is_ok(), "a running copy may write: {before:?}");
        assert!(
            after.is_err(),
            "a copy that gave its lease up took it again"
        );
        Ok(())
    }

    /// After a failed rollback in a tree a person keeps, the refused record stays on disk.
    /// Recovering the tree after a later handler panicked read the tree back from that disk
    /// and served the record (round-4 review of d5655fc, N4-3); it keeps the tree it had until
    /// the tree holds nothing the remote lacks.
    #[test]
    #[allow(
        clippy::panic,
        reason = "the test is a handler that panics while it holds the lock"
    )]
    fn panic_recovery_after_a_failed_rollback_never_serves_what_it_left() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-tainted-tree-{}", std::process::id()));
        std::fs::create_dir_all(root.join("decisions"))?;
        std::fs::write(root.join("ctx.toml"), "version = 1\nid = \"example\"\n")?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        let git = |arguments: &[&str]| -> Result<()> {
            let status = std::process::Command::new("git")
                .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
                .args(arguments)
                .current_dir(&root)
                .status()?;
            anyhow::ensure!(status.success(), "git {arguments:?} failed");
            Ok(())
        };
        git(&["init", "--quiet", "--initial-branch=main"])?;
        git(&["add", "ctx.toml", "rules.md"])?;
        git(&["commit", "--quiet", "-m", "seed"])?;
        let shared = Arc::new(Shared::new(Context::open(&root)?)?);
        let stray = root.join("decisions/zeppelin.md");
        std::fs::write(&stray, "---\ntype: decision\nstatus: open\n---\nRefused.\n")?;
        shared.taint();
        let panic_under_the_lock = || {
            let holder = Arc::clone(&shared);
            std::thread::spawn(move || {
                let _tree = holder.tree();
                panic!("a handler failed while it held the tree");
            })
            .join()
            .is_err()
        };
        let serves = |shared: &Shared| -> Result<bool> {
            Ok(shared
                .tree()?
                .tree
                .docs
                .iter()
                .any(|document| document.rel.ends_with("zeppelin.md")))
        };
        let first_panicked = panic_under_the_lock();
        let served_while_left = serves(&shared);
        let tainted_while_left = shared.tainted();
        std::fs::remove_file(&stray)?;
        let second_panicked = panic_under_the_lock();
        let tainted_after = {
            let _tree = shared.tree()?;
            shared.tainted()
        };
        std::fs::remove_dir_all(&root)?;

        assert!(first_panicked && second_panicked, "a handler did not panic");
        assert!(
            !served_while_left?,
            "recovery read back the record a failed rollback left"
        );
        assert!(
            tainted_while_left,
            "the mark went while the record was there"
        );
        assert!(!tainted_after, "the mark stayed once the tree was clean");
        Ok(())
    }

    /// Writes one completed window on the share of this test's tree, as the fetch job leaves
    /// it: a record of the echo source under the pointer `echo:<stream>/record`.
    fn window(data: &std::path::Path, id: &str, stream: &str) -> Result<()> {
        let window = data.join("windows").join(id);
        std::fs::create_dir_all(&window)?;
        std::fs::write(
            window.join("manifest.json"),
            format!(
                "{{\"version\":1,\"window\":\"{id}\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{{}},\"warnings\":[],\"exit_status\":\"ok\"}}\n"
            ),
        )?;
        std::fs::write(
            window.join("records.jsonl"),
            format!(
                "{{\"source\":\"echo\",\"record\":{{\"pointer\":\"echo:{stream}/record\",\"stream\":\"{stream}\",\"ts\":\"2026-01-01T23:00:00Z\",\"text\":\"echo {stream}\"}}}}\n"
            ),
        )?;
        std::fs::write(window.join("rendered.md"), "# window\n")?;
        Ok(())
    }

    /// A pass indexes the share with the tree free. Every read takes the tree, and a pass
    /// that held it while it replayed every window on the share made every read wait behind
    /// it: on 2026-11-01 a restarted copy of the deployment held it for 157 s, and the two
    /// reads a scheduled session opened with waited 163 s each.
    ///
    /// The pass is caught inside its indexing step, by what it does there rather than by any
    /// wait: the state directory holds no index, so the pass replays the share into a staging
    /// file of its own, and that file appearing is the pass saying where it is. It cannot get
    /// past the replay, because this test holds the store's write lock, so the tree it is
    /// found holding, or not holding, is the tree it holds while it indexes.
    #[test]
    fn a_pass_indexes_the_share_with_the_tree_free() -> Result<()> {
        let id = format!("ctx-index-off-the-lock-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        let data = root.join("data");
        std::fs::create_dir_all(&data)?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n",
                data.display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        window(&data, "20260102T000000Z-0000", "C0EXAMPLE01")?;
        let shared = Arc::new(Shared::new(Context::open_isolated(
            &root,
            &root.join("state"),
        )?)?);
        let (share, index) = dirs_of(&*shared.tree()?)?;
        let state = index.root().to_path_buf();
        if state.exists() {
            std::fs::remove_dir_all(&state)?;
        }
        std::fs::create_dir_all(&state)?;

        // The store a container starts with: a file with no schema in it, which is rebuilt
        // from the share. Its write lock is this test's, so the rebuild's last step, the copy
        // into this file, waits (`PUBLISH_PATIENCE`) rather than failing. Reading is not
        // blocked, so the rebuild gets that far.
        let holder = rusqlite::Connection::open(index.store())?;
        holder.execute_batch("PRAGMA journal_mode=WAL; BEGIN IMMEDIATE;")?;
        let passing = Arc::clone(&shared);
        let pass = std::thread::spawn(move || follow_once(&passing));

        // The staging file of the replay: the pass is in its indexing step from the moment it
        // appears, and cannot leave it while this test holds the store.
        let replaying = |state: &std::path::Path| -> Result<bool> {
            for entry in std::fs::read_dir(state)? {
                if entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with("store.rebuilding-")
                {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        // The wait goes on while the pass makes progress: what it does first in the state
        // directory is make the staging file, so a pass slowed by a loaded machine is waited
        // for, and one that stalls fails the test.
        let mut progress = crate::progress::Progress::new(&state);
        let mut indexing = false;
        let mut stalled = None;
        loop {
            if replaying(&state)? {
                indexing = true;
                break;
            }
            if pass.is_finished() {
                break;
            }
            if let Err(stall) = progress.check(0) {
                stalled = Some(stall);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let free = indexing && shared.try_tree()?.is_some();

        holder.execute_batch("ROLLBACK")?;
        drop(holder);
        let passed = pass.join();
        // Read as the pass left it: `Store::load` reads the share itself, so it would find the
        // window whether the pass had indexed it or not.
        let found = Store::open(&index.store(), &share, &index.resolved()).and_then(|store| {
            store.get(&Pointer {
                scheme: "echo".to_owned(),
                locator: "C0EXAMPLE01/record".to_owned(),
            })
        });
        std::fs::remove_dir_all(&root)?;

        if let Some(stall) = stalled {
            anyhow::bail!("the pass did not reach its indexing step: {stall:#}");
        }
        if !indexing {
            let ended = match &passed {
                Ok(Ok(())) => "it succeeded".to_owned(),
                Ok(Err(error)) => format!("{error:#}"),
                Err(_) => "it panicked".to_owned(),
            };
            anyhow::bail!(
                "the pass ended before its indexing step, so this test proves nothing: {ended}"
            );
        }
        assert!(free, "the pass held the tree while it indexed the share");
        match passed {
            Ok(outcome) => outcome?,
            Err(_) => anyhow::bail!("the pass panicked"),
        }
        assert!(
            found?.is_some(),
            "the pass did not index the window it found on the share"
        );
        Ok(())
    }

    /// An embedder that notes, at each call, how many texts it got and whether the tree was free,
    /// and refuses each text that holds what it is told to refuse. A call with no text is no call
    /// to a model ([`crate::embed::CachedEmbedder`]), so it notes none.
    #[derive(Default)]
    struct Watching {
        shared: std::sync::OnceLock<std::sync::Weak<Shared>>,
        calls: std::sync::Mutex<Vec<(usize, bool)>>,
        refuses: std::sync::Mutex<Option<&'static str>>,
    }

    impl Watching {
        fn calls(&self) -> Vec<(usize, bool)> {
            std::mem::take(&mut *super::unpoisoned(&self.calls))
        }

        fn refuse(&self, words: Option<&'static str>) {
            *super::unpoisoned(&self.refuses) = words;
        }
    }

    impl Embed for Watching {
        fn model(&self) -> &'static str {
            "watching-1"
        }

        fn embed(&self, texts: &[&str]) -> Result<Vec<Vec<f32>>> {
            let shared = self.shared.get().and_then(std::sync::Weak::upgrade);
            if let Some(shared) = shared.filter(|_| !texts.is_empty()) {
                let free = shared.try_tree()?.is_some();
                super::unpoisoned(&self.calls).push((texts.len(), free));
            }
            let refuses = *super::unpoisoned(&self.refuses);
            if refuses.is_some_and(|words| texts.iter().any(|text| text.contains(words))) {
                anyhow::bail!("the model refused it");
            }
            Ok(texts.iter().map(|_| vec![1.0, 0.0]).collect())
        }
    }

    /// A tree of `records` notes whose search index is built with [`Watching`], as a server holds
    /// it, and that embedder, which notes only what it is asked after `prepare`.
    fn watched(
        label: &str,
        records: usize,
        prepare: impl FnOnce(&Watching),
    ) -> Result<(std::path::PathBuf, Arc<Shared>, Arc<Watching>)> {
        let id = format!("ctx-embed-{label}-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        std::fs::create_dir_all(root.join("notes"))?;
        std::fs::write(
            root.join("ctx.toml"),
            format!("version = 1\nid = \"{id}\"\n"),
        )?;
        notes(&root, 0..records, "The gateway ships in January.")?;
        let watching = Arc::new(Watching::default());
        prepare(&watching);
        let context = Context::open_isolated(&root, &root.join("state"))?;
        context.embed_with(Embedding::Ready(watching.clone()))?;
        context.index()?;
        let shared = Arc::new(Shared::new(context)?);
        watching
            .shared
            .set(Arc::downgrade(&shared))
            .map_err(|_| anyhow::anyhow!("the server was already set"))?;
        Ok((root, shared, watching))
    }

    /// Writes the notes of these numbers, each saying `says`.
    fn notes(root: &std::path::Path, numbers: std::ops::Range<usize>, says: &str) -> Result<()> {
        for n in numbers {
            let text = format!("---\ntitle: Note {n}\n---\n{says}\n");
            std::fs::write(root.join(format!("notes/n{n:02}.md")), text)?;
        }
        Ok(())
    }

    /// How many records of the tree wait for a vector.
    fn waiting(shared: &Shared) -> Result<usize> {
        let tree = shared.tree()?;
        let mut seen = BTreeSet::new();
        while let Some(next) = tree.unembedded(&seen) {
            seen.insert(next.rel);
        }
        Ok(seen.len())
    }

    /// A commit that changes many records is reloaded without a call to the model, and they are
    /// embedded after it with the tree free, so no request waits for those calls. A write beside
    /// that work makes no call either. Control: a commit of one record is embedded in the reload,
    /// which holds the tree.
    #[test]
    fn a_large_commit_is_embedded_with_the_tree_free() -> Result<()> {
        let records = 20;
        let (root, shared, watching) = watched("large", records, |_| {})?;
        notes(&root, 0..1, "The gateway ships in March.")?;
        shared.tree()?.reload()?;
        assert_eq!(watching.calls(), [(1, false)], "the control");

        notes(&root, 0..records, "The gateway ships in February.")?;
        shared.tree()?.reload()?;
        notes(&root, 0..1, "The gateway ships in April.")?;
        shared.tree()?.reload()?;
        let mut failed = BTreeSet::new();
        embed_changed(&shared, std::time::Duration::ZERO, &mut failed)?;
        assert_eq!(watching.calls(), [], "a reload, or a pass with no time");
        assert_eq!(waiting(&shared)?, records);
        embed_changed(&shared, EMBED_FOR, &mut failed)?;
        let left = waiting(&shared)?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(watching.calls(), vec![(1, true); records]);
        assert_eq!(left, 0);
        Ok(())
    }

    /// A call that fails in a reload costs its record its vector until a later pass, and the index
    /// stays. As many refused texts as end a pass, ahead of every other record, keep none of the
    /// others from its vector, and the pass says why one was refused.
    #[test]
    fn a_failed_call_costs_no_other_record_its_vector() -> Result<()> {
        let records = 20;
        let (root, shared, watching) = watched("refused", records, |_| {})?;
        watching.refuse(Some("March"));
        notes(&root, 0..EMBED_FAILURES, "The gateway ships in March.")?;
        shared.tree()?.reload()?;
        assert_eq!(waiting(&shared)?, EMBED_FAILURES, "the index went");

        let others = EMBED_FAILURES..records;
        notes(&root, others, "The gateway ships in February.")?;
        shared.tree()?.reload()?;
        watching.calls();
        let mut failed = BTreeSet::new();
        let refused = embed_changed(&shared, EMBED_FOR, &mut failed).err();
        let refused = refused.map(|error| format!("{error:#}"));
        assert_eq!(
            refused.as_deref(),
            Some("embedding notes/n00.md: the model refused it")
        );
        assert_eq!(watching.calls().len(), EMBED_FAILURES);
        embed_changed(&shared, EMBED_FOR, &mut failed)?;
        assert_eq!(waiting(&shared)?, EMBED_FAILURES);

        // No other waits now, so each is asked for again.
        assert!(embed_changed(&shared, EMBED_FOR, &mut failed).is_err());
        watching.refuse(None);
        embed_changed(&shared, EMBED_FOR, &mut failed)?;
        embed_changed(&shared, EMBED_FOR, &mut failed)?;
        let left = waiting(&shared)?;
        std::fs::remove_dir_all(&root)?;
        assert_eq!(left, 0);
        Ok(())
    }

    /// An index built while the model refused a text gives matches by text alone, with a notice,
    /// and a commit does not build it again. It searches by meaning once every record it holds has
    /// its vector, whether the last one without was embedded or deleted.
    #[test]
    fn an_index_built_without_the_model_is_embedded_later() -> Result<()> {
        let records = 5;
        for deleted in [false, true] {
            let (root, shared, watching) =
                watched("away", records, |model| model.refuse(Some("Note 4")))?;
            let found = || -> Result<(usize, bool)> {
                let hits = shared.tree()?.index()?.search("harbour", 0)?;
                Ok((hits.hits.len(), hits.notice.is_some()))
            };
            notes(&root, 0..1, "The gateway ships in March.")?;
            shared.tree()?.reload()?;
            assert_eq!(found()?, (0, true));
            assert_eq!(watching.calls(), [], "a reload or a search asked the model");
            let mut failed = BTreeSet::new();
            assert!(embed_changed(&shared, EMBED_FOR, &mut failed).is_err());
            assert_eq!(waiting(&shared)?, 1);
            assert_eq!(found()?, (0, true), "one record still waits");
            let left = if deleted {
                std::fs::remove_file(root.join("notes/n04.md"))?;
                shared.tree()?.reload()?;
                records - 1
            } else {
                watching.refuse(None);
                embed_changed(&shared, EMBED_FOR, &mut failed)?;
                records
            };
            let after = found()?;
            std::fs::remove_dir_all(&root)?;
            assert_eq!(after, (left, false), "deleted: {deleted}");
        }
        Ok(())
    }

    /// A pass reads in a window the fetch published after this copy built its index. The
    /// index is read as each pass left it, with `Store::open`: `Store::load` reads the share
    /// itself, so it would find the window whether the pass had read it or not.
    #[test]
    fn a_pass_reads_a_window_published_after_the_index_was_built() -> Result<()> {
        let id = format!("ctx-index-catch-up-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        let data = root.join("data");
        std::fs::create_dir_all(&data)?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n",
                data.display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        window(&data, "20260102T000000Z-0000", "C0EXAMPLE01")?;
        let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
        let (share, index) = dirs_of(&*shared.tree()?)?;
        let state = index.root().to_path_buf();
        if state.exists() {
            std::fs::remove_dir_all(&state)?;
        }
        let as_left = |stream: &str| -> Result<Option<String>> {
            let store = Store::open(&index.store(), &share, &index.resolved())?;
            Ok(store
                .get(&Pointer {
                    scheme: "echo".to_owned(),
                    locator: format!("{stream}/record"),
                })?
                .map(|record| record.text))
        };

        let built = follow_once(&shared).and_then(|()| as_left("C0EXAMPLE01"));
        let published = window(&data, "20260102T001500Z-0000", "C0EXAMPLE02");
        let caught_up = published
            .and_then(|()| follow_once(&shared))
            .and_then(|()| as_left("C0EXAMPLE02"));
        std::fs::remove_dir_all(&root)?;

        assert_eq!(
            built?.as_deref(),
            Some("echo C0EXAMPLE01"),
            "the first pass did not build the index from the share, so this test proves nothing"
        );
        assert_eq!(
            caught_up?.as_deref(),
            Some("echo C0EXAMPLE02"),
            "the pass did not read the window published after the index was built"
        );
        Ok(())
    }

    /// A build that finishes before anybody is listening is still a build that finished.
    ///
    /// The copy has no listener between the moment the wait before binding gives up and the
    /// moment the follow loop subscribes, and a channel send with no listener keeps the old
    /// value: every request would then wait for a build that was over.
    #[tokio::test]
    async fn a_build_that_finishes_before_anybody_waits_is_over_for_the_waiters() -> Result<()> {
        let id = format!("ctx-index-gate-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        std::fs::create_dir_all(&root)?;
        std::fs::write(
            root.join("ctx.toml"),
            format!("version = 1\nid = \"{id}\"\n"),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        let shared = Shared::new(Context::open_isolated(&root, &root.join("state"))?)?;
        shared.index_done();
        let waited =
            tokio::time::timeout(std::time::Duration::from_secs(5), shared.index_ready()).await;
        std::fs::remove_dir_all(&root)?;

        assert!(
            waited.is_ok(),
            "a build that finished with nobody listening left every later request waiting"
        );
        Ok(())
    }

    /// The start build holds whole, as the replay meets it, each message the tree cites, and
    /// notes none of them: a cited message noted there would be read back from its window at the
    /// end of the start, where the replay already had it in hand. Control: the uncited bot
    /// comment of the same window is noted.
    #[tokio::test]
    async fn the_start_build_never_notes_a_cited_message() -> Result<()> {
        const CITED: &str = "github:example-org/tasks#7/comment/13";
        const UNCITED: &str = "github:example-org/tasks#7/comment/14";
        let id = format!("ctx-start-cites-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        let data = root.join("data");
        let window = data.join("windows/20260102T000000Z-0000");
        std::fs::create_dir_all(&window)?;
        std::fs::create_dir_all(root.join("decisions"))?;
        std::fs::write(
            root.join("ctx.toml"),
            format!(
                "version = 1\nid = \"{id}\"\ndata_dir = \"{}\"\n\n[[sources]]\nid = \"github\"\nkind = \"github\"\nperson_login = \"example-person\"\n",
                data.display()
            ),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        std::fs::write(
            root.join("decisions/cites.md"),
            format!("---\ntype: decision\nstatus: open\n---\nThe bot said so in {CITED}.\n"),
        )?;
        std::fs::write(
            window.join("manifest.json"),
            "{\"version\":1,\"window\":\"20260102T000000Z-0000\",\"generated_at\":\"2026-01-02T00:00:00Z\",\"window_end\":\"2026-01-02T00:00:00Z\",\"sources\":{},\"warnings\":[],\"exit_status\":\"ok\"}\n",
        )?;
        let comment = |pointer: &str| {
            format!(
                "{{\"source\":\"github\",\"record\":{{\"pointer\":\"{pointer}\",\"stream\":\"github:example-org/tasks\",\"ts\":\"2026-01-01T23:00:00Z\",\"label\":\"comment\",\"author\":\"ci[bot]\",\"text\":\"lint passed\"}}}}\n"
            )
        };
        std::fs::write(
            window.join("records.jsonl"),
            [comment(CITED), comment(UNCITED)].concat(),
        )?;
        std::fs::write(window.join("rendered.md"), "# window\n")?;
        let shared = Arc::new(Shared::new(Context::open_isolated(
            &root,
            &root.join("state"),
        )?)?);
        super::warm_index(Arc::clone(&shared), std::time::Duration::ZERO);
        let built =
            tokio::time::timeout(std::time::Duration::from_secs(120), shared.index_ready()).await;
        let noted = crate::store::note_probe::noted_under(&root.join("state"));
        drop(shared);
        std::fs::remove_dir_all(&root)?;

        assert!(built.is_ok(), "the start build did not end");
        assert!(
            noted.contains(UNCITED),
            "control: the start build notes the uncited comment: {noted:?}"
        );
        assert!(
            !noted.contains(CITED),
            "the start build noted the cited comment: {noted:?}"
        );
        Ok(())
    }

    /// Serves `shared` at the local door on a loopback port, on a runtime of its own, which the
    /// caller keeps for as long as it sends requests.
    pub(super) fn serving(
        shared: Arc<Shared>,
    ) -> Result<(std::net::SocketAddr, tokio::runtime::Runtime)> {
        let caller = super::identity::local("Ada <ada@example.com>")?;
        serve(super::router(
            shared,
            super::Identity::Local(Arc::new(caller)),
        ))
    }

    /// [`serving`], counting each request as it reaches the server's real [`super::router`], in a
    /// layer outside the request log: a test waits on the count to know its requests have arrived.
    fn serving_counted(
        shared: Arc<Shared>,
    ) -> Result<(
        std::net::SocketAddr,
        tokio::runtime::Runtime,
        Arc<std::sync::atomic::AtomicUsize>,
    )> {
        let caller = super::identity::local("Ada <ada@example.com>")?;
        let arrivals = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let router = super::router(shared, super::Identity::Local(Arc::new(caller))).layer(
            axum::middleware::from_fn_with_state(Arc::clone(&arrivals), count_arrival),
        );
        let (address, runtime) = serve(router)?;
        Ok((address, runtime, arrivals))
    }

    /// Counts one request in `arrivals` and passes it on.
    async fn count_arrival(
        axum::extract::State(arrivals): axum::extract::State<Arc<std::sync::atomic::AtomicUsize>>,
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        arrivals.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        next.run(request).await
    }

    /// Serves `router` on a loopback port, on a runtime of its own.
    fn serve(router: axum::Router) -> Result<(std::net::SocketAddr, tokio::runtime::Runtime)> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let bound = std::net::TcpListener::bind("127.0.0.1:0")?;
        bound.set_nonblocking(true)?;
        let address = bound.local_addr()?;
        let _guard = runtime.enter();
        let listener = tokio::net::TcpListener::from_std(bound)?;
        runtime.spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Ok((address, runtime))
    }

    /// Runs git in `directory` as a fixed test author, with signing off.
    pub(super) fn git(directory: &std::path::Path, args: &[&str]) -> Result<()> {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=Ada", "-c", "user.email=ada@example.com"])
            .args(["-c", "commit.gpgsign=false", "-C"])
            .arg(directory)
            .args(args)
            .output()?;
        anyhow::ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    /// A clone of a bare remote under `root`, whose `main` holds a tree with a rules page that
    /// links `index.md`.
    pub(super) fn served_clone(root: &std::path::Path) -> Result<std::path::PathBuf> {
        std::fs::create_dir_all(root)?;
        git(
            root,
            &[
                "init",
                "--quiet",
                "--bare",
                "--initial-branch=main",
                "remote.git",
            ],
        )?;
        git(root, &["clone", "--quiet", "remote.git", "tree"])?;
        let tree = root.join("tree");
        let id = root
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("deadline");
        std::fs::write(
            tree.join("ctx.toml"),
            format!("version = 1\nid = \"{id}\"\n"),
        )?;
        std::fs::write(
            tree.join("rules.md"),
            "---\ntype: rules\n---\n# Rules\n\n[[index]]\n",
        )?;
        std::fs::write(tree.join("index.md"), "---\ntype: index\n---\n# Index\n")?;
        git(&tree, &["add", "."])?;
        git(&tree, &["commit", "--quiet", "-m", "seed"])?;
        git(&tree, &["push", "--quiet", "-u", "origin", "main"])?;
        Ok(tree)
    }

    /// The milliseconds a client still waits, `seconds` from when it sends, as it names them in
    /// its deadline header.
    fn deadline_in(seconds: u64) -> String {
        (seconds * 1000).to_string()
    }

    /// Sends `body` to `route` at `address`, or a `GET` of `route` when there is no body, on a
    /// thread of its own, speaking this release's protocol as its client does and naming
    /// `deadline` when it is given; the handle answers the status. The client gives up after
    /// 120 s.
    pub(super) fn send(
        address: std::net::SocketAddr,
        route: &'static str,
        body: Option<serde_json::Value>,
        deadline: Option<String>,
    ) -> std::thread::JoinHandle<Result<u16>> {
        request(
            address,
            route,
            body,
            deadline,
            Some(std::time::Duration::from_secs(120)),
        )
    }

    /// [`send`] with no client timeout, for a caller that waits on the server's progress instead
    /// ([`answered`]).
    fn send_untimed(
        address: std::net::SocketAddr,
        route: &'static str,
        body: Option<serde_json::Value>,
        deadline: Option<String>,
    ) -> std::thread::JoinHandle<Result<u16>> {
        request(address, route, body, deadline, None)
    }

    /// [`send`], with a client that gives up after `timeout`, or never when it is none.
    fn request(
        address: std::net::SocketAddr,
        route: &'static str,
        body: Option<serde_json::Value>,
        deadline: Option<String>,
        timeout: Option<std::time::Duration>,
    ) -> std::thread::JoinHandle<Result<u16>> {
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(timeout)
                .build()?;
            let request = built(&client, address, route, body.as_ref(), deadline.as_deref());
            Ok(request.send()?.status().as_u16())
        })
    }

    /// The request a deadline test sends: a `POST` of `body` to `route` at `address`, or a `GET`
    /// of it when there is no body, speaking this release's protocol as its client does and naming
    /// `deadline` when it is given.
    fn built(
        client: &reqwest::blocking::Client,
        address: std::net::SocketAddr,
        route: &str,
        body: Option<&serde_json::Value>,
        deadline: Option<&str>,
    ) -> reqwest::blocking::RequestBuilder {
        let url = format!("http://{address}{route}");
        let mut request = match body {
            Some(body) => client.post(url).json(body),
            None => client.get(url),
        };
        request = request.header("X-Ctx-Protocol", crate::protocol::VERSION.to_string());
        if let Some(deadline) = deadline {
            request = request.header("X-Ctx-Deadline-Ms", deadline);
        }
        request
    }

    /// [`send_untimed`] for a write, sent again as the client sends a write the server defers
    /// (`crate::remote`'s `answer_write`): after the pause a `503` with `Retry-After` asks for
    /// ([`crate::remote::deferral_pause`]), while the time since the first try and that pause stay
    /// within [`crate::remote::DEFERRAL_BOUND`]. The handle answers the last status. A `503` is
    /// answered only for one of these reasons, each matched by the start of its error: the
    /// deferral of a push the remote did not take ([`REMOTE_DID_NOT_TAKE`]) or of a write whose
    /// first pull was stopped ([`FETCH_STOPPED`]), each with a `Retry-After` the client reads, or
    /// a push whose outcome nobody can tell ([`OUTCOME_UNKNOWN`], with no `Retry-After` header at
    /// all, which the client does not send again). Any other `503` is an error, one with a
    /// `Retry-After` that does not parse among them, since a client that took it for one of those
    /// could hide another fault.
    fn send_write_untimed(
        address: std::net::SocketAddr,
        route: &'static str,
        body: serde_json::Value,
        deadline: Option<String>,
    ) -> std::thread::JoinHandle<Result<u16>> {
        std::thread::spawn(move || {
            let client = reqwest::blocking::Client::builder()
                .timeout(None::<std::time::Duration>)
                .build()?;
            let started = std::time::Instant::now();
            loop {
                let request = built(&client, address, route, Some(&body), deadline.as_deref());
                let response = request.send()?;
                let status = response.status().as_u16();
                if status != 503 {
                    return Ok(status);
                }
                let asked = response
                    .headers()
                    .contains_key(reqwest::header::RETRY_AFTER);
                let pause = crate::remote::deferral_pause(&response);
                let answer: serde_json::Value = response.json()?;
                let error = answer
                    .get("error")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default();
                match (asked, pause) {
                    (false, _) if error.starts_with(OUTCOME_UNKNOWN) => return Ok(status),
                    (true, Some(pause))
                        if error.starts_with(REMOTE_DID_NOT_TAKE)
                            || error.starts_with(FETCH_STOPPED) =>
                    {
                        if started.elapsed().saturating_add(pause) > crate::remote::DEFERRAL_BOUND {
                            return Ok(status);
                        }
                        std::thread::sleep(pause);
                    }
                    _ => anyhow::bail!(
                        "the write was answered 503 for another reason (a Retry-After header: \
                         {asked}, read as {pause:?}): {answer}"
                    ),
                }
            }
        })
    }

    /// How the error of a write deferred for a push the remote did not take starts: what
    /// `git::Repo::push` says when the remote does not hold the commit.
    const REMOTE_DID_NOT_TAKE: &str = "the remote does not hold the commit";

    /// How the error of a write deferred because its first pull was stopped at git's time limit
    /// starts (`server::write::transaction`'s `pull`).
    const FETCH_STOPPED: &str = "the write's fetch was stopped";

    /// How the error of a write whose push nobody can tell the outcome of starts
    /// (`server::write::answer_write`).
    const OUTCOME_UNKNOWN: &str = "the write's outcome is unknown";

    /// What each request of [`waits_then_answers`] was answered, as `(what, status)`.
    type Answers = Vec<(&'static str, u16)>;

    /// Sends a read, a context read, a marker advance and a page record that each wait for the
    /// tree a holder keeps longer than the deadline `named` gives them, then a write that does the
    /// same, and a read and a context read that wait for an index build that ends after it, and
    /// answers each status. Each lock is held from the moment the server has counted every
    /// request of its group ([`serving_counted`]), so a request a loaded machine sends late still
    /// waits: [`DEADLINE_HOLD`] past that moment when `named`; with no deadline,
    /// [`NO_DEADLINE_HOLD`] on the tree, so a server that gave such requests a default of 30 s or
    /// less answers them `504`. The requests have no client timeout: [`answered`] waits for them
    /// while the server makes progress. The write is sent again while the server defers it, as
    /// the client does ([`send_write_untimed`]).
    ///
    /// The write waits for the tree in a group of its own, after the others: once it has the
    /// tree, a write on a loaded machine can hold it for minutes, behind git's limits for its
    /// push and its fetch, and a read queued behind it would reach the command route's own
    /// default ([`crate::protocol::REQUEST_TIMEOUT`], 120 s) and be answered `504`, which is not
    /// the default this test exists to catch.
    fn waits_then_answers(label: &str, named: bool) -> Result<Answers> {
        let root =
            std::env::temp_dir().join(format!("ctx-deadline-{label}-{}", std::process::id()));
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        let answers = (|| -> Result<Answers> {
            let tree = served_clone(&root)?;
            let shared = Arc::new(Shared::new(Context::open_isolated(
                &tree,
                &root.join("state"),
            )?)?);
            let (address, _runtime, arrivals) = serving_counted(Arc::clone(&shared))?;
            let deadline = || named.then(|| deadline_in(1));
            let index_hold = DEADLINE_HOLD;
            let tree_hold = if named {
                DEADLINE_HOLD
            } else {
                NO_DEADLINE_HOLD
            };

            // A command and a context read wait for the index build past their deadlines.
            let waiting = vec![
                (
                    "a read waiting for the index",
                    send_untimed(
                        address,
                        "/v1/command",
                        Some(serde_json::json!({"argv": ["rules"]})),
                        deadline(),
                    ),
                ),
                (
                    "a context read waiting for the index",
                    send_untimed(address, "/v1/context?record=index.md", None, deadline()),
                ),
            ];
            arrived(&arrivals, 2, &root)?;
            std::thread::sleep(index_hold);
            shared.index_done();
            let mut answers = answered(waiting, &root)?;

            // A read, a context read, a marker advance and a page record that wait for the tree,
            // then a write that does, each group under a holder that keeps it past their deadline.
            let readers = || waiting_for_the_tree(address, &deadline);
            answers.extend(held_while(
                &shared, &arrivals, 6, tree_hold, &root, readers,
            )?);
            let writer = || write_waiting_for_the_tree(address, &deadline);
            answers.extend(held_while(&shared, &arrivals, 7, tree_hold, &root, writer)?);
            Ok(answers)
        })();
        std::fs::remove_dir_all(&root)?;
        answers
    }

    /// Requests on their own threads, each named for the answers it is checked against.
    type Waiting = Vec<(&'static str, std::thread::JoinHandle<Result<u16>>)>;

    /// Sends a read, a context read, a marker advance and a page record to `address`, each naming
    /// the deadline `deadline` gives, for [`waits_then_answers`]'s first group on the tree.
    fn waiting_for_the_tree(
        address: std::net::SocketAddr,
        deadline: &impl Fn() -> Option<String>,
    ) -> Waiting {
        let window = "20260102T000000Z-0000";
        vec![
            (
                "a read waiting for the tree",
                send_untimed(
                    address,
                    "/v1/command",
                    Some(serde_json::json!({"argv": ["rules"]})),
                    deadline(),
                ),
            ),
            (
                "a context read waiting for the tree",
                send_untimed(address, "/v1/context?record=index.md", None, deadline()),
            ),
            (
                "a marker advance waiting for the tree",
                send_untimed(
                    address,
                    "/v1/marker/advance",
                    Some(serde_json::json!({"window": window, "session": "deadline"})),
                    deadline(),
                ),
            ),
            (
                "a page record waiting for the tree",
                send_untimed(
                    address,
                    "/v1/marker/page",
                    Some(serde_json::json!({
                        "ends_at": "echo:C0EXAMPLE01/record",
                        "session": "deadline",
                        "window": window,
                    })),
                    deadline(),
                ),
            ),
        ]
    }

    /// Sends a write to `address`, naming the deadline `deadline` gives, sent again while the
    /// server defers it ([`send_write_untimed`]), for [`waits_then_answers`]'s second group on the
    /// tree.
    fn write_waiting_for_the_tree(
        address: std::net::SocketAddr,
        deadline: &impl Fn() -> Option<String>,
    ) -> Waiting {
        vec![(
            "a write waiting for the tree",
            send_write_untimed(
                address,
                "/v1/records/put",
                serde_json::json!({
                    "content": "---\ntype: index\n---\n# Index, again\n",
                    "path": "index.md",
                    "session": "deadline",
                }),
                deadline(),
            ),
        )]
    }

    /// Holds the tree while the requests `send` makes wait for it: from before they are sent until
    /// the server has counted `count` requests in all, then `hold` past that moment. Answers each
    /// of them ([`answered`]).
    fn held_while(
        shared: &Shared,
        arrivals: &std::sync::atomic::AtomicUsize,
        count: usize,
        hold: std::time::Duration,
        root: &std::path::Path,
        send: impl FnOnce() -> Waiting,
    ) -> Result<Answers> {
        let holder = shared.tree()?;
        let waiting = send();
        arrived(arrivals, count, root)?;
        std::thread::sleep(hold);
        drop(holder);
        answered(waiting, root)
    }

    /// How long the no-deadline control holds the tree once its requests have arrived: 5 s past
    /// 30 s, so it tells a request with no deadline from one a server gave a default of 30 s
    /// with the same margin [`DEADLINE_HOLD`] leaves the named tests. The command route's own
    /// default, [`crate::protocol::REQUEST_TIMEOUT`], is longer.
    const NO_DEADLINE_HOLD: std::time::Duration = std::time::Duration::from_secs(35);

    /// How long a deadline test holds each lock once its requests have been counted, against the
    /// 1 s deadline they name. The count runs in a layer outside the request log, which stamps
    /// the arrival a deadline counts from, in the same poll with no await between them; a 5 s
    /// hold lets that one synchronous step be paused for up to 4 s before a request could reach
    /// the lock with its deadline still running and be answered `200` where `504` is due. The
    /// trade-off is chosen over counting after the stamp, which needs a seam in the server's own
    /// code or a copy of `router()`'s stack that could drift from it.
    const DEADLINE_HOLD: std::time::Duration = std::time::Duration::from_secs(5);

    /// Waits until the server has counted `count` requests in `arrivals`, while it makes
    /// progress: another request counted, or a file under `root` changed
    /// ([`crate::progress::Progress`], with the count as its output). A request that never
    /// arrives fails the test once nothing has moved for the progress module's idle limit.
    fn arrived(
        arrivals: &std::sync::atomic::AtomicUsize,
        count: usize,
        root: &std::path::Path,
    ) -> Result<()> {
        let mut progress = crate::progress::Progress::new(root);
        loop {
            let counted = arrivals.load(std::sync::atomic::Ordering::SeqCst);
            if counted >= count {
                return Ok(());
            }
            progress.check(counted).map_err(|stall| {
                stall.context(format!("the server counted {counted} of {count} requests"))
            })?;
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// Each request's answer, in order, waited for while the server makes progress: a file under
    /// `root` (the served tree, its remote and its state directory) created, removed, grown or
    /// touched, or another of the requests answered ([`crate::progress::Progress`], with the
    /// count of answered requests as its output). So a request that a loaded machine makes slow
    /// is waited for, as a fixed client timeout did not, and one that hangs fails the test once
    /// nothing has moved for the progress module's idle limit.
    fn answered(
        waiting: Vec<(&'static str, std::thread::JoinHandle<Result<u16>>)>,
        root: &std::path::Path,
    ) -> Result<Answers> {
        let mut progress = crate::progress::Progress::new(root);
        loop {
            let done = waiting
                .iter()
                .filter(|(_, handle)| handle.is_finished())
                .count();
            if done == waiting.len() {
                break;
            }
            progress.check(done).map_err(|stall| {
                stall.context(format!(
                    "waiting for {} of {} requests to be answered",
                    waiting.len() - done,
                    waiting.len()
                ))
            })?;
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        waiting
            .into_iter()
            .map(|(what, handle)| Ok((what, joined(handle)?)))
            .collect()
    }

    /// What a request thread answered.
    pub(super) fn joined<T>(handle: std::thread::JoinHandle<Result<T>>) -> Result<T> {
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("a request thread panicked"))?
    }

    /// A request whose deadline passes while it waits for the index build, or for the tree a
    /// write holds, is answered `504` and does nothing: its caller has given up on it.
    #[test]
    fn a_request_whose_deadline_passes_while_it_waits_for_the_lock_is_answered_504() -> Result<()> {
        let answers = waits_then_answers("passed", true)?;
        assert_eq!(
            answers,
            [
                ("a read waiting for the index", 504),
                ("a context read waiting for the index", 504),
                ("a read waiting for the tree", 504),
                ("a context read waiting for the tree", 504),
                ("a marker advance waiting for the tree", 504),
                ("a page record waiting for the tree", 504),
                ("a write waiting for the tree", 504),
            ]
        );
        Ok(())
    }

    /// `/v1/ready` answers `503` while the index build this copy started as it came up is still
    /// running, and `200` once it is over: a deployment's startup probe reads it, so no caller
    /// reaches a copy whose every request would wait out that build. It is asked through the
    /// listener's whole router with no identity, as a probe asks, and names the protocol version
    /// as every answer does. Only the `503` carries the mark that files its request log line as
    /// a warning ([`super::request_log::Starting`]). The build is ended here by
    /// [`Shared::index_done`], which the real build calls however it went, so nothing in the test
    /// waits on time.
    #[tokio::test]
    async fn ready_answers_503_until_the_index_build_is_over_and_200_after() -> Result<()> {
        let id = format!("ctx-ready-{}", std::process::id());
        let root = std::env::temp_dir().join(&id);
        std::fs::create_dir_all(&root)?;
        std::fs::write(
            root.join("ctx.toml"),
            format!("version = 1\nid = \"{id}\"\n"),
        )?;
        std::fs::write(root.join("rules.md"), "---\ntype: rules\n---\n# Rules\n")?;
        let shared = Arc::new(Shared::new(Context::open_isolated(
            &root,
            &root.join("state"),
        )?)?);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/v1/ready", listener.local_addr()?);
        let routes = router(Arc::clone(&shared), Identity::Tailscale(None));
        let serving = tokio::spawn(axum::serve(listener, routes).into_future());
        // The probe must never wait for the build, so a request that waits fails the test
        // instead of hanging it: nothing else would end the build it waits for.
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()?;
        let probe = Listener {
            shared: Arc::clone(&shared),
            identity: Identity::Tailscale(None),
        };
        let marked =
            |response: axum::response::Response| response.extensions().get::<Starting>().is_some();
        let building = ask_ready(&client, &url).await;
        let marked_building = marked(ready(State(probe.clone())).await);
        shared.index_done();
        let built = ask_ready(&client, &url).await;
        let marked_built = marked(ready(State(probe)).await);
        serving.abort();
        std::fs::remove_dir_all(&root)?;

        let version = protocol::VERSION.to_string();
        let (status, named, body) = building?;
        assert_eq!(status, 503, "while the index builds: {body}");
        assert_eq!(
            body,
            json!({ "ready": false, "protocol": protocol::VERSION })
        );
        assert_eq!(named.as_deref(), Some(version.as_str()));
        let (status, named, body) = built?;
        assert_eq!(status, 200, "once the build is over: {body}");
        assert_eq!(
            body,
            json!({ "ready": true, "protocol": protocol::VERSION })
        );
        assert_eq!(named.as_deref(), Some(version.as_str()));
        assert!(
            marked_building,
            "the 503 of a starting copy is not marked as starting"
        );
        assert!(
            !marked_built,
            "the 200 of a ready copy is marked as starting"
        );
        Ok(())
    }

    /// Control: the same requests with no deadline are served as before, once the build ends
    /// and the tree is free. The marker routes reach their own check of the window, which this
    /// tree does not hold, and answer it `400`: served, not dropped.
    ///
    /// The write is the one request that also reaches the remote with its pull and its push, and
    /// on a machine loaded far enough either, and the look at the remote after a push, can
    /// outlast their time limit (`git::NETWORK_TIMEOUT`). The server then answers `503`: deferred
    /// with `Retry-After` when the write's pull was stopped or the remote does not hold the
    /// commit, or with none when the look failed too and the outcome is unknown. These are correct
    /// answers about a slow remote, not this test's subject, and `server_write` covers each:
    /// `stopped_pull::a_write_whose_pull_is_stopped_is_deferred`,
    /// `stopped_push::a_push_stopped_before_it_landed_is_deferred_and_put_back` and
    /// `stopped_push::a_push_stopped_whose_remote_cannot_be_read_is_unknown_and_not_deferred`. So
    /// the write is sent as the client sends it ([`send_write_untimed`]), and ends in `200`, in a
    /// deferral once the client would stop sending it again, or in the unknown outcome, each
    /// `503` matched by its reason; never in `504`, a default deadline this test exists to catch,
    /// never in `500`, and never in another `503`.
    #[test]
    fn a_request_with_no_deadline_is_served_as_before() -> Result<()> {
        let answers = waits_then_answers("none", false)?;
        let write = answers
            .iter()
            .find_map(|&(what, status)| (what == "a write waiting for the tree").then_some(status))
            .context("the write has no answer")?;
        assert!(
            matches!(write, 200 | 503),
            "the write was answered {write}, neither 200 nor a slow remote's 503: {answers:?}"
        );
        assert_eq!(
            answers,
            [
                ("a read waiting for the index", 200),
                ("a context read waiting for the index", 200),
                ("a read waiting for the tree", 200),
                ("a context read waiting for the tree", 200),
                ("a marker advance waiting for the tree", 400),
                ("a page record waiting for the tree", 400),
                ("a write waiting for the tree", write),
            ]
        );
        Ok(())
    }

    /// A write reloads the tree it wrote, and the reloaded tree keeps the state directory it
    /// was served with, so a test's write puts nothing in the user's own state directory.
    ///
    /// The body runs in a child ([`crate::test_environment::run_child`], which fails when the
    /// child runs no test) whose user state directory, `CTX_STATE_DIR`, is a scratch directory
    /// this test lists afterwards: a write there is one it sees. The child's `HOME` is scratch
    /// too, and it gets no `XDG_CONFIG_HOME` or `XDG_STATE_HOME`, no data directory, no lease
    /// bucket and no Cloud Run service name, so it reads no user configuration and touches no
    /// real share or lease.
    #[test]
    fn a_reloaded_tree_keeps_the_state_directory_it_was_served_with() -> Result<()> {
        let root = std::env::temp_dir().join(format!("ctx-reload-{}", std::process::id()));
        if crate::test_environment::isolated()? {
            let written = write_and_read_the_state_directory(&root);
            std::fs::remove_dir_all(&root)?;
            return written;
        }
        if root.exists() {
            std::fs::remove_dir_all(&root)?;
        }
        let users_state = root.join("users-state");
        let home = root.join("home");
        std::fs::create_dir_all(&users_state)?;
        std::fs::create_dir_all(&home)?;
        let name =
            anyhow::Context::context(std::thread::current().name(), "test thread has no name")?
                .to_owned();
        let path_text = |path: &std::path::Path| {
            anyhow::Context::context(
                path.to_str().map(str::to_owned),
                "a scratch path is not UTF-8",
            )
        };
        let child = crate::test_environment::run_child(
            &name,
            &[
                ("CTX_STATE_DIR", &path_text(&users_state)?),
                ("HOME", &path_text(&home)?),
            ],
            &[
                "XDG_CONFIG_HOME",
                "XDG_STATE_HOME",
                "CTX_DATA_DIR",
                "CTX_LEASE_BUCKET",
                "K_SERVICE",
            ],
        );
        let written: Vec<std::path::PathBuf> = std::fs::read_dir(&users_state)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<_>>()?;
        std::fs::remove_dir_all(&root)?;

        assert!(
            written.is_empty(),
            "a test's write put {written:?} in the user's state directory"
        );
        child
    }

    /// Serves a clone under `root` with its state under `root/state`, writes one record, and
    /// checks that the tree the write reloaded still keeps its state there.
    fn write_and_read_the_state_directory(root: &std::path::Path) -> Result<()> {
        let tree = served_clone(&root.join("served"))?;
        let state = root.join("state");
        let shared = Arc::new(Shared::new(Context::open_isolated(&tree, &state)?)?);
        shared.index_done();
        let (address, _runtime) = serving(Arc::clone(&shared))?;
        let written = joined(send(
            address,
            "/v1/records/put",
            Some(serde_json::json!({
                "content": "---\ntype: index\n---\n# Index, again\n",
                "path": "index.md",
                "session": "reload",
            })),
            None,
        ))?;
        let (_, reloaded) = dirs_of(&*shared.tree()?)?;
        anyhow::ensure!(written == 200, "the write was answered {written}");
        anyhow::ensure!(
            reloaded.root() == state.join("served"),
            "the reloaded tree keeps its state in {}, not in {}",
            reloaded.root().display(),
            state.join("served").display()
        );
        Ok(())
    }

    /// One `GET` of `url`: its status, the protocol version its header names, and its body, as
    /// JSON when it is JSON and as text otherwise.
    async fn ask_ready(
        client: &reqwest::Client,
        url: &str,
    ) -> Result<(u16, Option<String>, Value)> {
        let response = client.get(url).send().await?;
        let status = response.status().as_u16();
        let named = response
            .headers()
            .get(protocol::VERSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let text = response.text().await?;
        let body = serde_json::from_str(&text).unwrap_or(Value::String(text));
        Ok((status, named, body))
    }
}
