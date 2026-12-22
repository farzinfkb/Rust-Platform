//! Per-route circuit breaker state (pure; time is passed in).

use std::time::{Duration, Instant};

#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct BreakerState {
    pub consecutive_failures: u32,
    open_until: Option<Instant>,
}

impl BreakerState {
    pub(crate) fn is_open(&self, now: Instant) -> bool {
        self.open_until.is_some_and(|until| now < until)
    }

    /// Opens the breaker once `threshold` consecutive failures are reached.
    /// After the cooldown the route is tried again (half-open): the failure
    /// count is kept, so a single further failure re-opens it, and a success
    /// (which removes the state) closes it.
    pub(crate) fn on_failure(&mut self, now: Instant, threshold: u32, cooldown: Duration) {
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        if self.consecutive_failures >= threshold {
            // `EgressConfig` caps the cooldown; an instant out of range must still not panic.
            self.open_until = now.checked_add(cooldown).or(self.open_until);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_after_threshold_and_recovers_after_cooldown() {
        let t0 = Instant::now();
        let cd = Duration::from_secs(10);
        let mut s = BreakerState::default();
        s.on_failure(t0, 3, cd);
        s.on_failure(t0, 3, cd);
        assert!(!s.is_open(t0));
        s.on_failure(t0, 3, cd);
        assert!(s.is_open(t0));
        assert!(s.is_open(t0 + Duration::from_secs(9)));
        let later = t0 + Duration::from_secs(10);
        assert!(!s.is_open(later));
        // Half-open: one more failure re-opens immediately.
        s.on_failure(later, 3, cd);
        assert!(s.is_open(later));
    }

    #[test]
    fn a_huge_cooldown_does_not_panic() {
        let now = Instant::now();
        let mut s = BreakerState::default();
        s.on_failure(now, 1, Duration::from_secs(u64::MAX));
        assert_eq!(s.consecutive_failures, 1);
    }
}
