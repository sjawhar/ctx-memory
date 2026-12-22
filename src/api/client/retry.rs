//! The retry limits for one logical read. Callers send and charge each attempt.

use std::hash::{BuildHasher as _, RandomState};
use std::time::Duration;

const READ_WAIT_LIMIT: Duration = Duration::from_secs(5);

/// One transient retry allowance per logical read. Callers own the send loop so they can
/// charge each attempt and apply their existing rate-limit and credential rules.
pub(crate) struct ReadRetry<T> {
    retries: u32,
    waited: Duration,
    first: Option<T>,
}

impl<T> Default for ReadRetry<T> {
    fn default() -> Self {
        Self {
            retries: 0,
            waited: Duration::ZERO,
            first: None,
        }
    }
}

pub(crate) enum StopRetry<T> {
    Limit(T),
    Blocked(T),
}

impl<T> StopRetry<T> {
    pub(crate) fn failure(self) -> T {
        match self {
            Self::Limit(failure) | Self::Blocked(failure) => failure,
        }
    }
}

impl<T> ReadRetry<T> {
    pub(crate) const ATTEMPTS: u32 = 3;

    pub(crate) const fn attempt(&self) -> u32 {
        self.retries + 1
    }

    /// Waits before a new attempt, or returns the original failure. Only callers with
    /// budget to send the request may wait.
    pub(crate) fn after_failure(
        &mut self,
        failure: T,
        minimum_wait: Duration,
        allowed: bool,
        pause: impl FnOnce(u32, Duration, &T),
    ) -> Result<(), StopRetry<T>> {
        let attempt = self.attempt();
        if attempt >= Self::ATTEMPTS {
            return Err(StopRetry::Limit(self.original(failure)));
        }
        let base = 200 << self.retries;
        let jitter = RandomState::new().hash_one(()) % base;
        let delay = Duration::from_millis(base + jitter).max(minimum_wait);
        if delay > READ_WAIT_LIMIT.saturating_sub(self.waited) {
            return Err(StopRetry::Limit(self.original(failure)));
        }
        if !allowed {
            return Err(StopRetry::Blocked(self.original(failure)));
        }
        pause(attempt, delay, &failure);
        self.first.get_or_insert(failure);
        self.waited += delay;
        self.retries += 1;
        Ok(())
    }

    pub(crate) fn original(&mut self, failure: T) -> T {
        self.first.take().unwrap_or(failure)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_retry_waits_cannot_exceed_five_seconds_in_total() {
        let mut retry = ReadRetry::default();
        let mut waits = Vec::new();
        let mut record = |_, wait, _: &&str| waits.push(wait);
        assert!(retry
            .after_failure("first", Duration::from_secs(4), true, &mut record)
            .is_ok());
        assert!(matches!(
            retry.after_failure("second", Duration::from_secs(2), true, record),
            Err(StopRetry::Limit("first"))
        ));
        assert_eq!(waits, [Duration::from_secs(4)]);
    }

    #[test]
    fn transient_read_never_waits_for_a_third_retry() {
        let mut retry = ReadRetry::default();
        let mut waits = Vec::new();
        let mut record = |_, wait, _: &&str| waits.push(wait);
        for failure in ["first", "second"] {
            assert!(retry
                .after_failure(failure, Duration::from_secs(1), true, &mut record)
                .is_ok());
        }
        assert!(matches!(
            retry.after_failure("third", Duration::ZERO, true, record),
            Err(StopRetry::Limit("first"))
        ));
        assert_eq!(waits, [Duration::from_secs(1); 2]);
    }
}
