//! One writer per role, across machines.
//!
//! Two roles write what every machine shares: the fetch job writes windows, cursors and
//! per-source state on the share, and the server writes the marker and its page record on the
//! share and pushes the graph repository. Three local commands write the same files, and take the
//! same leases: `ctx delta --write` replaces a window's delta files, which the fetch writes, so it
//! takes the fetch lease; `ctx marker advance` and `ctx marker page` run without a server move the
//! marker and record its page, which the server writes, so they take the server lease. The share
//! is NFS without file locks, and both roles can be started twice at once: a Cloud Run rollout
//! starts the new server copy before the old one stops, and Cloud Scheduler can start a fetch
//! while the last one still runs. A small Cloud Storage object is the arbiter.
//!
//! A scheduled job that must never run beside a second copy of itself takes a role of its own
//! for as long as its program runs ([`run`], `ctx lease run <role> -- <program>`): the ingest
//! cycle takes `ingest`, and each maintenance pass `maintain-<pass>`, so a pass never waits on a
//! cycle.
//!
//! `embeddings/` on the share is the one thing several writers share without a lease: the
//! fetch job, the server and any machine that searches or reads a delta each add the vectors
//! they compute. Each file holds the vector one model gives one text, is named by that text's
//! hash and is replaced atomically, so two writers that use one model write the same thing.
//!
//! The object holds its holder and the time that holder last renewed it. Every write of it
//! carries a precondition, which is what makes the rule safe rather than hopeful: a copy
//! creates the object with `ifGenerationMatch=0`, and takes a lease over with
//! `ifGenerationMatch=<the generation it read>`, so of two copies that both decide to take
//! over, exactly one wins (cloud.google.com/storage/docs/request-preconditions).
//!
//! The holder renews every 30 seconds and another copy may take over only after 120 seconds
//! without a renewal. A holder stops writing 30 seconds before that, so the copy that cannot
//! renew has stopped before any other copy is allowed to start. `check()` runs before every
//! write batch and also asks Cloud Storage whether the object is still at the generation this
//! copy holds, or at a newer one in this copy's exact holder name, which is this copy's own
//! write whose answer it never recorded; a holder that lost the lease to a takeover stops at
//! its next batch.
//!
//! A tree with no `CTX_LEASE_BUCKET` takes no lease, for a role or a local command: a dev box
//! shares its data directory with nobody, and its fetch is single by its own `flock`. A server
//! or a fetch job on Cloud Run is never such a tree, and refuses to start without one.

use std::hash::{BuildHasher as _, Hasher as _};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::thread::JoinHandle;
use std::time::Duration as Wait;

use anyhow::{anyhow, bail, Context as _, Result};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use serde::Deserialize;
use serde_json::json;

use crate::credentials;
use crate::redact::one_line;

mod run;
pub use run::{run, run_with};

/// Google's Cloud Storage JSON API.
const STORAGE_API: &str = "https://storage.googleapis.com";

/// Seconds between one renewal and the next.
const RENEW: i64 = 30;

/// Seconds without a renewal after which another copy may take the lease over.
const TAKEOVER: i64 = 120;

/// What one copy reads as "now".
///
/// Production reads the system clock. A test hands in a clock it moves itself, so the two
/// minutes a takeover waits for cost a test nothing.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>);

impl Clock {
    /// The system clock, which every running copy uses.
    #[must_use]
    pub fn system() -> Self {
        Self(Arc::new(Utc::now))
    }

    /// A clock a caller drives.
    #[must_use]
    pub fn from_fn(now: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    fn now(&self) -> DateTime<Utc> {
        (self.0)()
    }
}

impl std::fmt::Debug for Clock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Clock")
    }
}

/// A held lease. It is renewed in the background until it is released or dropped, unless it
/// was taken with [`Renewal::ByHand`].
#[derive(Debug)]
pub struct Lease {
    held: Arc<Held>,
    renewal: Option<JoinHandle<()>>,
}

/// How a taken lease is renewed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Renewal {
    /// A background thread renews it every `interval`: every 30 seconds for a lease taken with
    /// [`Lease::acquire`] or [`Lease::acquire_with`].
    Every(Wait),
    /// No background thread: only [`Lease::renew`] renews it. For a test that drives each
    /// renewal itself, so that a slow machine adds none in the middle.
    ByHand,
}

/// Everything the holder and its renewal thread share.
#[derive(Debug)]
struct Held {
    bucket: String,
    object: String,
    holder: String,
    base: String,
    clock: Clock,
    client: reqwest::blocking::Client,
    state: Mutex<State>,
    stopping: Mutex<bool>,
    wake: Condvar,
}

/// What this copy holds right now.
#[derive(Debug)]
struct State {
    /// The generation this copy wrote last; the precondition of its next write.
    generation: i64,
    /// When this copy last renewed, by its own clock.
    renewed_at: DateTime<Utc>,
    /// Why this copy no longer holds the lease, once another copy took it over: a renewal's
    /// write was refused, and the object named another holder, or this copy's one write again
    /// over its own unrecorded write was refused too.
    lost: Option<String>,
    /// Whether this copy has already given the lease up.
    released: bool,
}

/// The lease object's content.
#[derive(Debug, Deserialize)]
struct Written {
    holder: String,
    renewed_at: DateTime<Utc>,
}

/// The part of a Cloud Storage object resource a lease reads: Cloud Storage reports a
/// generation as a string, because it does not fit a JSON number everywhere.
#[derive(Deserialize)]
struct Metadata {
    generation: String,
}

/// What one precondition-carrying write did.
enum Wrote {
    /// The write landed, and the object is now at this generation.
    Generation(i64),
    /// The precondition did not hold: another copy owns the object, or a write of this copy's
    /// whose answer it never recorded moved the object on.
    Refused(String),
}

/// Another copy holds a lease it renewed too recently for this one to take it over.
///
/// Typed, so a server that meets it while it is new can tell a rollout's handover — the copy
/// it replaces still holds the lease — from any other reason it may not write.
#[derive(Debug)]
pub struct HeldElsewhere {
    object: String,
    holder: String,
    /// How long ago the holder last renewed, by this copy's clock.
    age: Duration,
}

impl HeldElsewhere {
    /// The copy that holds the lease, by the name it took it under.
    #[must_use]
    pub fn holder(&self) -> &str {
        &self.holder
    }

    /// Whole seconds until this copy may take the lease over, rounded up, from 1 to 120. A
    /// holder whose clock runs ahead of this copy's reads as renewed in the future; the answer
    /// is then the whole takeover window, never more.
    #[must_use]
    pub fn takeover_in(&self) -> u64 {
        let left = (Duration::seconds(TAKEOVER) - self.age)
            .num_milliseconds()
            .clamp(0, TAKEOVER * 1000);
        u64::try_from((left + 999) / 1000).unwrap_or(1).max(1)
    }
}

impl std::fmt::Display for HeldElsewhere {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the {} lease is held by {} (renewed {} seconds ago); another copy may take it over only after {TAKEOVER} seconds without a renewal",
            self.object,
            self.holder,
            self.age.num_seconds()
        )
    }
}

impl std::error::Error for HeldElsewhere {}

/// The lease object changed while this copy was taking it: its holder gave it up between this
/// copy's two reads, or another copy wrote it between this copy's read and its write. The next
/// try reads it afresh. Typed, so a server that meets it while it is new defers the write for a
/// moment, as it does for [`HeldElsewhere`].
#[derive(Debug)]
pub struct ChangedWhileTaken(String);

impl std::fmt::Display for ChangedWhileTaken {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ChangedWhileTaken {}

/// Another copy took this copy's lease over: a renewal's write was refused, and the object
/// named another holder or this copy's one write again over its own unrecorded write was
/// refused too, so the role is already another copy's. Typed, so `ctx lease run` kills its
/// program at once instead of granting the shutdown grace that a lease which only went
/// unrenewed gets.
#[derive(Debug)]
struct TakenOver(String);

impl std::fmt::Display for TakenOver {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for TakenOver {}

impl Lease {
    /// Takes the lease named `object` in `bucket`, or reports who holds it.
    ///
    /// The name `holder` is reserved for this lease from before the first request until the
    /// lease has been given up, so this process never has two leases in one name. An object in
    /// this copy's exact name is then this copy's own write: an earlier acquisition whose
    /// answer was lost, or a lease this copy gave up without freeing ([`Lease::forsake`]). It
    /// is taken at once, with that generation as the precondition, rather than waited out as
    /// another copy's. When this acquisition's own write gets no answer, the object is read
    /// again, and a newer generation in this copy's exact name is taken as that write.
    ///
    /// # Errors
    ///
    /// Returns an error when another copy holds a lease it still renews, when this process
    /// already has a lease of `object` in the name `holder` that it has not given up, when
    /// Cloud Storage cannot be reached, or when another copy wins the same takeover.
    pub fn acquire(bucket: &str, object: &str, holder: &str) -> Result<Self> {
        Self::acquire_with(bucket, object, holder, Clock::system())
    }

    /// Takes the lease, reading "now" from `clock`, and renews it in the background every 30
    /// seconds.
    ///
    /// # Errors
    ///
    /// As [`Lease::acquire`].
    pub fn acquire_with(bucket: &str, object: &str, holder: &str, clock: Clock) -> Result<Self> {
        Self::acquire_with_renewal(
            bucket,
            object,
            holder,
            clock,
            Renewal::Every(Wait::from_secs(RENEW.unsigned_abs())),
        )
    }

    /// Takes the lease as [`Lease::acquire_with`] does, renewed as `renewal` says.
    ///
    /// # Errors
    ///
    /// As [`Lease::acquire`].
    pub fn acquire_with_renewal(
        bucket: &str,
        object: &str,
        holder: &str,
        clock: Clock,
        renewal: Renewal,
    ) -> Result<Self> {
        let held = Arc::new(Held::new(bucket, object, holder, clock)?);
        // Two leases in one name would each take the other's writes as their own. So the name
        // is reserved before any request, and stays reserved until the lease has been given up
        // (`Drop`): a second lease in it is refused meanwhile, whatever state the first is in.
        {
            let mut holding = HOLDING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let reserved = holding.iter().any(|other| {
                other.bucket == held.bucket
                    && other.object == held.object
                    && other.holder == held.holder
            });
            if reserved {
                bail!("this process already holds the {object} lease in the name {holder}");
            }
            holding.push(Arc::clone(&held));
        }
        match Self::take(&held, renewal) {
            Ok(renewal) => Ok(Self { held, renewal }),
            Err(error) => {
                unregister(&held);
                Err(error)
            }
        }
    }

    /// Takes the lease whose name `held` reserved, and starts its renewal unless `renewal` says
    /// it is renewed by hand.
    fn take(held: &Arc<Held>, renewal: Renewal) -> Result<Option<JoinHandle<()>>> {
        let object = &held.object;
        let now = held.clock.now();
        // The generation is read before the content, never after: a content read that is newer
        // than the generation already read makes this copy's precondition fail, which refuses
        // a takeover rather than racing one. The other order would take over a live lease.
        let (expected, previous) = match held.generation()? {
            None => (0, None),
            Some(generation) => {
                let written = held.written()?.ok_or_else(|| {
                    ChangedWhileTaken(format!(
                        "the {object} lease was released while it was read; try again"
                    ))
                })?;
                (generation, Some(written))
            }
        };
        let own = previous
            .as_ref()
            .is_some_and(|written| written.holder == held.holder);
        if let Some(written) = previous.filter(|_| !own) {
            let age = now - written.renewed_at;
            if age < Duration::seconds(TAKEOVER) {
                return Err(HeldElsewhere {
                    object: object.clone(),
                    holder: written.holder,
                    age,
                }
                .into());
            }
        }
        let generation = match held.write(expected, now) {
            Ok(Wrote::Generation(generation)) => {
                if own {
                    held.took_own_write("the acquisition", None, expected);
                }
                generation
            }
            Ok(Wrote::Refused(detail)) => {
                return Err(ChangedWhileTaken(format!(
                    "another copy took the {object} lease first: {detail}"
                ))
                .into())
            }
            // A write whose answer never came may still have landed: the object is then newer
            // than this call read, in this copy's exact name, and so this call's own write,
            // since the name is reserved and no other process writes in it.
            Err(unanswered) => match held.own_write_newer_than(expected) {
                Ok(Some(landed)) => {
                    held.took_own_write("the acquisition", None, landed);
                    landed
                }
                Ok(None) => return Err(unanswered),
                Err(unread) => {
                    return Err(unanswered.context(format!(
                        "reading the {object} lease object after that failed too: {unread:#}"
                    )))
                }
            },
        };
        held.set(State {
            generation,
            renewed_at: now,
            lost: None,
            released: false,
        })?;
        let Renewal::Every(interval) = renewal else {
            return Ok(None);
        };
        let renewing = Arc::clone(held);
        std::thread::Builder::new()
            .name(format!("ctx-lease-{object}"))
            .spawn(move || renew_until_stopped(&renewing, interval))
            .map(Some)
            .with_context(|| format!("starting the renewal of the {object} lease"))
    }

    /// The name this copy holds the lease under.
    #[must_use]
    pub fn holder(&self) -> &str {
        &self.held.holder
    }

    /// Renews the lease once, which the renewal thread also does every 30 seconds.
    ///
    /// # Errors
    ///
    /// Returns an error when the lease was taken over or Cloud Storage cannot be reached.
    pub fn renew(&self) -> Result<()> {
        self.held.renew_once()
    }

    /// Confirms this copy may write, which it must do before every write batch.
    ///
    /// The age of the last renewal is judged when the check ends, after Cloud Storage has
    /// answered: that read takes as long as it takes, and an age sampled before it could pass
    /// a holder that crossed the line while it waited. An object newer than what this copy
    /// holds and in its exact name is this copy's own write whose answer it has not recorded,
    /// late or lost, and the check takes its generation ([`Held::own_write_newer_than`]).
    ///
    /// # Errors
    ///
    /// Returns an error when the lease was taken over, when it has not been renewed for long
    /// enough that another copy may take it over, or when Cloud Storage cannot be reached. A
    /// caller that sees an error must write nothing.
    pub fn check(&self) -> Result<()> {
        let reserve = Wait::from_secs(RENEW.unsigned_abs());
        let held_before = self.check_local(reserve)?;
        let current = self.held.generation()?;
        let held_after = self.check_local(reserve)?;
        // The renewal thread may have recorded a new generation while Cloud Storage answered;
        // both the generation before the read and the one after it are this copy's.
        match current {
            Some(current) if current == held_before || current == held_after => Ok(()),
            Some(current) => match self.held.own_write_newer_than(held_after)? {
                // A renewal of this copy's whose write landed but whose answer is late or lost
                // left the object a generation on, in this copy's name: that write is this
                // copy's to take, and so is a later one of its renewals that landed while the
                // check read. This copy writes only over a generation it holds or took in its
                // own name, so no other copy wrote between `held_after` and `own`.
                Some(own) if own >= current => {
                    self.held.took_own_write("the check", Some(held_after), own);
                    {
                        let mut state = self.held.state()?;
                        state.generation = state.generation.max(own);
                    }
                    // Those reads take as long as Cloud Storage takes, so the age and the loss
                    // are judged again after them, as after the read above.
                    self.check_local(reserve).map(|_| ())
                }
                _ => bail!(
                    "the {} lease was taken over: it is at generation {current}, not the {held_after} this copy holds",
                    self.held.object
                ),
            },
            None => bail!(
                "the {} lease object is gone, so this copy no longer holds it",
                self.held.object
            ),
        }
    }

    fn check_local(&self, reserve: Wait) -> Result<i64> {
        let state = self.held.state()?;
        if let Some(reason) = &state.lost {
            return Err(TakenOver(format!(
                "this copy no longer holds the {} lease: {reason}",
                self.held.object
            ))
            .into());
        }
        let (age, left) = self.held.renewal_age(&state);
        if left <= reserve {
            bail!(
                "the {} lease has not been renewed for {} seconds; another copy may take it over after {TAKEOVER} seconds, so this copy stops writing",
                self.held.object,
                age.num_seconds()
            );
        }
        Ok(state.generation)
    }

    /// How long until another copy may take this lease over, by this copy's clock and its last
    /// renewal: zero once it may.
    ///
    /// # Errors
    ///
    /// Returns an error when the lease state was poisoned.
    pub fn until_takeover(&self) -> Result<Wait> {
        let state = self.held.state()?;
        Ok(self.held.renewal_age(&state).1)
    }

    /// Whether another copy has taken this lease over: a renewal's write was refused, and the
    /// object named another holder or the one write again over this copy's own unrecorded
    /// write was refused too. A lease whose state was poisoned reads as taken over, since this
    /// copy can no longer tell.
    #[must_use]
    pub fn taken_over(&self) -> bool {
        self.held.state().map_or(true, |state| state.lost.is_some())
    }

    /// Stops renewing the lease without giving it up, which a copy whose check failed does.
    ///
    /// When the check failed by age, the object is still this copy's, and freeing it would let
    /// the next copy start at once while a push of this one may still be in flight. Left
    /// alone, it lets another copy in after the takeover window, as a killed copy's does, and
    /// this process's next acquisition in the same name takes it back at once
    /// ([`Lease::acquire_with`]).
    pub fn forsake(self) {
        self.held
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .released = true;
        // Dropping stops the renewal thread, and frees nothing of a lease marked released.
    }

    /// Gives the lease up, so the next copy takes it without waiting out the takeover window.
    ///
    /// A dropped lease is given up the same way; this is the form that reports a failure.
    ///
    /// # Errors
    ///
    /// Returns an error when Cloud Storage cannot be reached. A lease this copy no longer
    /// holds is left alone. An object at a newer generation in this copy's exact name is this
    /// copy's own write whose answer it never recorded, and is removed at that generation.
    pub fn release(mut self) -> Result<()> {
        self.stop();
        self.held.free()
    }

    /// Stops the renewal thread and waits for it.
    fn stop(&mut self) {
        {
            let Ok(mut stopping) = self.held.stopping.lock() else {
                return;
            };
            *stopping = true;
        }
        self.held.wake.notify_all();
        if let Some(renewal) = self.renewal.take() {
            let _ = renewal.join();
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.stop();
        // A copy that stops of its own accord frees the lease, so the next one starts at
        // once instead of waiting out the takeover window. A copy that is killed cannot,
        // which is what the window is for.
        if let Err(error) = self.held.free() {
            eprintln!(
                "releasing the {} lease: {}",
                self.held.object,
                one_line(&format!("{error:#}"))
            );
        }
        // The name is given back only now: a lease taken in it while this one still freed the
        // object would find the object in its own name and take it, and this free would then
        // remove that lease's object as its own write.
        unregister(&self.held);
    }
}

/// Gives back the name `held` reserved ([`Lease::acquire_with`]).
fn unregister(held: &Arc<Held>) {
    HOLDING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .retain(|other| !Arc::ptr_eq(other, held));
}

/// Takes the lease of one role when this deployment leases at all.
///
/// Returns `None` when `CTX_LEASE_BUCKET` is unset, which is how a local tree runs: it is
/// single by the `flock` the fetch takes, and it shares its files with nobody.
///
/// # Errors
///
/// Returns an error when another copy holds the role's lease or Cloud Storage cannot be
/// reached.
pub fn for_role(role: &str) -> Result<Option<Lease>> {
    let Some(bucket) = bucket() else {
        return Ok(None);
    };
    Lease::acquire(&bucket, role, &holder_name(role)).map(Some)
}

/// The leases this process holds, each from the moment an acquisition reserves its name until
/// the lease has been given up, so code that may act only as a role's holder can ask
/// ([`holds`]), and a second lease in one name is refused ([`Lease::acquire_with`]).
static HOLDING: Mutex<Vec<Arc<Held>>> = Mutex::new(Vec::new());

/// Whether this process holds `role`'s lease now: it took it, has not given it up, has not lost
/// it to a takeover, and renewed it recently enough that no other copy may take it over yet (the
/// rule [`Lease::check`] applies). Without `CTX_LEASE_BUCKET` no process holds any lease. This
/// answers from what this copy knows; [`Lease::check`] also asks Cloud Storage.
#[must_use]
pub fn holds(role: &str) -> bool {
    HOLDING.lock().is_ok_and(|holding| {
        holding.iter().any(|held| {
            held.object == role
                && held.state().is_ok_and(|state| {
                    state.lost.is_none()
                        && !state.released
                        && held.clock.now() - state.renewed_at < Duration::seconds(TAKEOVER - RENEW)
                })
        })
    })
}

/// The bucket this deployment keeps its leases in, when it leases at all.
#[must_use]
pub fn bucket() -> Option<String> {
    std::env::var("CTX_LEASE_BUCKET")
        .ok()
        .filter(|bucket| !bucket.is_empty())
}

/// A name that is unique to this process and tells an operator which copy holds the lease.
fn holder_name(role: &str) -> String {
    let place = std::env::var("K_REVISION")
        .or_else(|_| std::env::var("CLOUD_RUN_EXECUTION"))
        .ok()
        .filter(|place| !place.is_empty())
        .unwrap_or_else(host);
    format!("{role}@{place}/{}.{}", std::process::id(), *NONCE)
}

/// This machine's name, for a copy that runs outside Cloud Run.
fn host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|name| name.trim().to_owned())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Two copies of one role can share a machine name and a process id (Cloud Run gives every
/// container the same ones), so the holder name carries a value drawn once per process.
static NONCE: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("{:016x}", hasher.finish())
});

/// Renews every `interval` until the lease is released, dropped, or lost.
fn renew_until_stopped(held: &Held, interval: Wait) {
    loop {
        match held.sleep_until_renewal(interval) {
            Ok(true) | Err(_) => return,
            Ok(false) => {}
        }
        if let Err(error) = held.renew_once() {
            // A renewal that fails is not fatal by itself: the next one may land well inside
            // the takeover window. What stops this copy writing is `check()`, which refuses
            // once the lease is lost or too old.
            // Cloud Storage's answer is pretty-printed JSON over many lines, and on Cloud Run
            // each line of standard error is its own log entry: the line is one line.
            eprintln!(
                "renewing the {} lease: {}",
                held.object,
                one_line(&format!("{error:#}"))
            );
            if held.state().is_ok_and(|state| state.lost.is_some()) {
                return;
            }
        }
    }
}

impl Held {
    fn new(bucket: &str, object: &str, holder: &str, clock: Clock) -> Result<Self> {
        if bucket.is_empty() {
            bail!("a lease needs a bucket");
        }
        if object.is_empty()
            || !object
                .chars()
                .all(|letter| letter.is_ascii_alphanumeric() || "-_.".contains(letter))
        {
            bail!("a lease object is named with letters, digits, '-', '_' and '.': got {object:?}");
        }
        Ok(Self {
            bucket: bucket.to_owned(),
            object: object.to_owned(),
            holder: holder.to_owned(),
            base: storage_base(),
            clock,
            client: credentials::client()?,
            state: Mutex::new(State {
                generation: 0,
                renewed_at: DateTime::<Utc>::MIN_UTC,
                lost: None,
                released: false,
            }),
            stopping: Mutex::new(false),
            wake: Condvar::new(),
        })
    }

    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("the {} lease state was poisoned", self.object))
    }

    fn set(&self, state: State) -> Result<()> {
        *self.state()? = state;
        Ok(())
    }

    /// The age of `state`'s last renewal by this copy's clock, read once, and how long is left
    /// before another copy may take the lease over: zero once it may.
    fn renewal_age(&self, state: &State) -> (Duration, Wait) {
        let age = self.clock.now() - state.renewed_at;
        let left = (Duration::seconds(TAKEOVER) - age)
            .to_std()
            .unwrap_or_default();
        (age, left)
    }

    /// Waits `interval` for the next renewal, and reports whether the lease is stopping instead.
    fn sleep_until_renewal(&self, interval: Wait) -> Result<bool> {
        let stopping = self
            .stopping
            .lock()
            .map_err(|_| anyhow!("the {} lease state was poisoned", self.object))?;
        let (stopping, _) = self
            .wake
            .wait_timeout_while(stopping, interval, |stopping| !*stopping)
            .map_err(|_| anyhow!("the {} lease state was poisoned", self.object))?;
        Ok(*stopping)
    }

    /// Writes the lease object again, keeping it this copy's.
    fn renew_once(&self) -> Result<()> {
        let (generation, lost) = {
            let state = self.state()?;
            (state.generation, state.lost.clone())
        };
        if let Some(reason) = lost {
            bail!(
                "this copy no longer holds the {} lease: {reason}",
                self.object
            );
        }
        let now = self.clock.now();
        match self.write(generation, now)? {
            Wrote::Generation(generation) => {
                self.recorded(generation, now)?;
                Ok(())
            }
            Wrote::Refused(detail) => {
                // A refusal can come from this copy's own earlier write, whose answer was lost:
                // the object is then a generation on, in this copy's name. The renewal writes
                // again once, over that generation, so a wrong reading is refused in turn.
                let detail = match self.own_write_newer_than(generation) {
                    Ok(Some(own)) => match self.write(own, now)? {
                        Wrote::Generation(written) => {
                            self.took_own_write("the renewal", Some(generation), own);
                            self.recorded(written, now)?;
                            return Ok(());
                        }
                        Wrote::Refused(again) => again,
                    },
                    Ok(None) => detail,
                    Err(unread) => format!("{detail}; reading the object failed too: {unread:#}"),
                };
                let reason = format!("it was taken over ({detail})");
                self.state()?.lost = Some(reason.clone());
                bail!(
                    "the {} lease is no longer this copy's: {reason}",
                    self.object
                );
            }
        }
    }

    /// Records a renewal's write: the generation it got and the time it wrote.
    fn recorded(&self, generation: i64, now: DateTime<Utc>) -> Result<()> {
        let mut state = self.state()?;
        state.generation = generation;
        state.renewed_at = now;
        Ok(())
    }

    /// Says on standard error, in one line, that `path` took generation `own`, an object in this
    /// copy's exact name at a generation this handle did not hold: a write whose answer never
    /// came, or a lease this process gave up without freeing. `held` is the generation the
    /// handle held (`None` for an acquisition). Said once the take has landed. Without the line
    /// a lost answer would leave no trace.
    fn took_own_write(&self, path: &str, held: Option<i64>, own: i64) {
        let held = held.map_or_else(
            || "none".to_owned(),
            |generation| format!("generation {generation}"),
        );
        eprintln!(
            "the {} lease: {path} took generation {own} in this copy's name ({}); it held {held}",
            self.object,
            one_line(&self.holder)
        );
    }

    /// The object's generation when it is newer than `held` and the object carries this copy's
    /// exact holder name: a write of this copy's whose answer it never recorded, since every
    /// other process writes in a name of its own ([`holder_name`]) and this process reserves
    /// each name for one lease at a time ([`Lease::acquire_with`]). `None` for any other
    /// object. The generation is read before the content, as [`Lease::acquire_with`] reads
    /// them: a content newer than the generation read is another write, and a takeover's names
    /// its own holder.
    fn own_write_newer_than(&self, held: i64) -> Result<Option<i64>> {
        let Some(generation) = self.generation()? else {
            return Ok(None);
        };
        if generation <= held {
            return Ok(None);
        }
        let Some(written) = self.written()? else {
            return Ok(None);
        };
        Ok((written.holder == self.holder).then_some(generation))
    }

    /// The generation of the lease object, or `None` when no copy holds it.
    fn generation(&self) -> Result<Option<i64>> {
        let url = self.object_url();
        let response = self
            .client
            .get(&url)
            .bearer_auth(token()?)
            .send()
            .with_context(|| format!("reading {url}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("reading {url} failed: {status} {}", detail(response));
        }
        let metadata: Metadata = response
            .json()
            .with_context(|| format!("decoding the metadata of {url}"))?;
        Ok(Some(metadata.generation.parse().with_context(|| {
            format!("{url} has an unreadable generation")
        })?))
    }

    /// The holder and renewal time the lease object carries.
    fn written(&self) -> Result<Option<Written>> {
        let url = self.object_url();
        let response = self
            .client
            .get(&url)
            .query(&[("alt", "media")])
            .bearer_auth(token()?)
            .send()
            .with_context(|| format!("reading {url}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !status.is_success() {
            bail!("reading {url} failed: {status} {}", detail(response));
        }
        Ok(Some(response.json().with_context(|| {
            format!("decoding the lease object {}", self.object)
        })?))
    }

    /// Writes the lease object, but only while it is at `expected`.
    fn write(&self, expected: i64, now: DateTime<Utc>) -> Result<Wrote> {
        let url = format!("{}/upload/storage/v1/b/{}/o", self.base, self.bucket);
        let body = json!({
            "version": 1,
            "holder": self.holder,
            "renewed_at": now.to_rfc3339_opts(SecondsFormat::Secs, true),
        });
        let response = self
            .client
            .post(&url)
            .query(&[
                ("uploadType", "media"),
                ("name", self.object.as_str()),
                ("ifGenerationMatch", expected.to_string().as_str()),
            ])
            .bearer_auth(token()?)
            .json(&body)
            .send()
            .with_context(|| format!("writing {url}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(Wrote::Refused(detail(response)));
        }
        if !status.is_success() {
            bail!("writing {url} failed: {status} {}", detail(response));
        }
        let metadata: Metadata = response
            .json()
            .with_context(|| format!("decoding the answer of {url}"))?;
        Ok(Wrote::Generation(
            metadata
                .generation
                .parse()
                .with_context(|| format!("{url} answered with an unreadable generation"))?,
        ))
    }

    /// Gives the lease up once, if this copy still holds it: at the generation it recorded, or,
    /// when the object is a newer write in this copy's exact name whose answer it never
    /// recorded, at that write's generation.
    fn free(&self) -> Result<()> {
        let generation = {
            let mut state = self.state()?;
            if state.released || state.lost.is_some() {
                return Ok(());
            }
            state.released = true;
            state.generation
        };
        if !self.delete(generation)? {
            return Ok(());
        }
        match self.own_write_newer_than(generation)? {
            Some(own) => {
                // Refused again, the object has moved on to another copy's write since the
                // read, and is left alone.
                if !self.delete(own)? {
                    self.took_own_write("the release", Some(generation), own);
                }
                Ok(())
            }
            None => Ok(()),
        }
    }

    /// Removes the lease object, but only while it is at `expected`. Answers whether the
    /// precondition refused the removal, the object being at another generation; an object
    /// already gone leaves nothing to remove.
    fn delete(&self, expected: i64) -> Result<bool> {
        let url = self.object_url();
        let response = self
            .client
            .delete(&url)
            .query(&[("ifGenerationMatch", expected.to_string())])
            .bearer_auth(token()?)
            .send()
            .with_context(|| format!("releasing {url}"))?;
        let status = response.status();
        if status == reqwest::StatusCode::PRECONDITION_FAILED {
            return Ok(true);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(false);
        }
        if !status.is_success() {
            bail!("releasing {url} failed: {status} {}", detail(response));
        }
        Ok(false)
    }

    fn object_url(&self) -> String {
        format!(
            "{}/storage/v1/b/{}/o/{}",
            self.base, self.bucket, self.object
        )
    }
}

/// The access token of the identity this copy runs as.
fn token() -> Result<String> {
    Ok(credentials::metadata_token()?.expose().to_owned())
}

/// The body of a failed answer, which carries Cloud Storage's own reason.
fn detail(response: reqwest::blocking::Response) -> String {
    response.text().unwrap_or_default()
}

/// Where the Cloud Storage JSON API is, which a test points at its own.
fn storage_base() -> String {
    std::env::var("CTX_STORAGE_URL")
        .ok()
        .filter(|url| !url.is_empty())
        .unwrap_or_else(|| STORAGE_API.to_owned())
}

#[cfg(test)]
mod tests {
    use super::holder_name;

    #[test]
    fn a_holder_name_carries_the_role_and_the_process() {
        let name = holder_name("fetch");
        assert!(name.starts_with("fetch@"), "unexpected holder name: {name}");
        assert!(
            name.contains(&std::process::id().to_string()),
            "the holder name does not name the process: {name}"
        );
    }

    #[test]
    fn one_process_keeps_one_holder_name() {
        assert_eq!(holder_name("server"), holder_name("server"));
    }
}
