//! The leases this process holds, each by the holder name it reserved.
//!
//! A lease's name is reserved before its acquisition makes any request, and given back only once
//! the lease has been given up and its object freed. Two leases in one name would each take the
//! other's writes as their own ([`super::Held::own_write_newer_than`]), so while a name is
//! reserved, a second lease in it is refused.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use anyhow::{bail, Result};

use super::Held;

/// The leases this process holds, from the moment an acquisition reserves each one's name until
/// that reservation is dropped.
static HOLDING: Mutex<Vec<Arc<Held>>> = Mutex::new(Vec::new());

/// One lease's hold on its name. Dropping it gives the name back, so an acquisition that fails,
/// or whose clock panics, leaves nothing reserved. A [`super::Lease`] keeps it as a field, which
/// is dropped only after the lease's own drop has freed the object.
#[derive(Debug)]
pub(super) struct Reservation(Arc<Held>);

impl Reservation {
    /// Reserves `held`'s name for it.
    ///
    /// # Errors
    ///
    /// Returns an error when this process already has a lease of the same object in the same
    /// bucket and name, whatever state that lease is in.
    pub(super) fn take(held: &Arc<Held>) -> Result<Self> {
        let mut holding = holding();
        if holding.iter().any(|other| {
            other.bucket == held.bucket
                && other.object == held.object
                && other.holder == held.holder
        }) {
            bail!(
                "this process already holds the {} lease in the name {}",
                held.object,
                held.holder
            );
        }
        holding.push(Arc::clone(held));
        Ok(Self(Arc::clone(held)))
    }

    /// A reservation that reserves nothing, for a unit test that builds a [`super::Lease`]
    /// around a [`Held`] of its own: the tests that do run side by side in one process, under
    /// one name.
    #[cfg(test)]
    pub(super) fn unregistered(held: &Arc<Held>) -> Self {
        Self(Arc::clone(held))
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        give_back(&self.0);
    }
}

/// Gives back the name `held` reserved. A [`Reservation`]'s drop is the one caller, so that the
/// name is given back exactly once, after the lease's object is freed.
pub(super) fn give_back(held: &Held) {
    holding().retain(|other| !std::ptr::eq(Arc::as_ptr(other), held));
}

/// Whether any lease this process holds answers `matches`.
pub(super) fn any(matches: impl FnMut(&Arc<Held>) -> bool) -> bool {
    holding().iter().any(matches)
}

/// The list of held leases, whatever a holder that panicked left: every change to it is one
/// `push` or `retain`, so it is never left half made.
fn holding() -> MutexGuard<'static, Vec<Arc<Held>>> {
    HOLDING.lock().unwrap_or_else(PoisonError::into_inner)
}
