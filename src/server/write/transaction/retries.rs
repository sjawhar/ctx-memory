//! When a write makes again a pull or a push that did not go through, and the line it prints
//! each time.

use std::time::{Duration, Instant};

use crate::redact::one_line;

/// How many times, in all, a write makes again a pull whose fetch was stopped at its time
/// limit, or a push that failed on the remote's side or was stopped at its time limit without
/// landing.
///
/// A remote whose backend failed for a moment takes the next push; one that is down for
/// minutes is waited out by the client, which sends the write again after the `Retry-After`
/// the server answers with, while the writer lock is free for other writes. The count is the
/// write's, not each pull's or push's: a write rebased onto a merge publishes twice and shares
/// it, and so do its pull and its pushes.
pub(super) const RETRIES: u32 = 2;

/// The pause before each pull or push made again. The writer lock is held through it and the
/// caller waits in its request, so it is kept short: the two add 4 seconds to a write the
/// remote fails, against the client's 120 second request timeout.
pub(super) const RETRY_PAUSE: Duration = Duration::from_secs(2);

/// How long after the server took its request a write may still make a pull or a push again.
///
/// The client gives up on a request after 120 seconds, and a write its caller gave up on runs
/// on: a retry that landed after that would publish a record whose caller was told the request
/// timed out. Each pull's fetch, each push, and the fetch after a failed push may take up to
/// `git::NETWORK_TIMEOUT` (25 s) and then a second while git is asked to stop, and the lease
/// check before each push reads Cloud Storage, so a retry is not bounded by its own count.
/// Instead a pull or a push is made again only when the request has been in the server less
/// than this, the identification of its caller and its waits for the index and the tree
/// included. A write that would be past it once the pause is over is deferred before the pause
/// ([`Retries::another`]), and one whose pause, and lease check for a push, took it past this is
/// deferred right before the retry ([`Retries::inside`]). So every retry starts within 30
/// seconds of the request reaching the server: a push made again and its fetch then spend at most
/// 26 + 26 seconds more in git, and a pull made again comes before anything is written. A remote
/// that fails fast, as the one that refused with `(failure)` did, is retried; a write that got
/// there slowly is deferred to the client at once.
pub(super) const RETRY_DEADLINE: Duration = Duration::from_secs(30);

/// What one write may still spend on pulls and pushes made again: when its request reached
/// the server, and how many retries it has made ([`RETRIES`], [`RETRY_DEADLINE`]).
pub(super) struct Retries {
    pub(super) started: Instant,
    pub(super) made: u32,
}

impl Retries {
    /// Whether a pull or a push that did not go through at `now` is to be made again: the
    /// write has retries left, and the request will still have been in the server less than
    /// [`RETRY_DEADLINE`] once [`RETRY_PAUSE`] has passed. A write that would only wait out the
    /// pause and then be deferred is deferred at once, so it does not hold the writer lock
    /// through the pause: a push stopped at git's 25 s limit is nearly always such a write.
    pub(super) fn another(&self, now: Instant) -> bool {
        self.made < RETRIES
            && now
                .checked_add(RETRY_PAUSE)
                .is_some_and(|after| self.inside(after))
    }

    /// Whether a retry about to start at `now`, after its pause and, for a push, its lease
    /// check, still starts inside [`RETRY_DEADLINE`]. A thread that woke late from the pause, or
    /// a slow lease read, can take a write [`Retries::another`] let through past it.
    pub(super) fn inside(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.started) < RETRY_DEADLINE
    }
}

/// The line printed right before a write makes a pull or a push (`what`) again, the `retry`th
/// time, one line as [`one_line`] makes it: `<what> retried (<retry> of 2, after 2 s): <why>`,
/// where `why` says what went wrong the time before; for a push, that the remote does not hold
/// the commit and what git printed. It is short ahead of `why`, so the line's 300 characters
/// reach git's own line for the ref. It does not start `write failed:`, which an alert matches:
/// the write may still land.
pub(super) fn retry_line(what: &str, retry: u32, why: &str) -> String {
    one_line(&format!(
        "{what} retried ({retry} of {RETRIES}, after {} s): {why}",
        RETRY_PAUSE.as_secs()
    ))
}
