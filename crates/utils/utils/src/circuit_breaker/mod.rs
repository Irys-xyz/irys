//! Generic circuit breaker implementation for failure handling.
//!
//! Prevents cascading failures by detecting and temporarily blocking requests to failing resources.

use std::time::{Duration, Instant};

mod breaker;
mod config;
mod manager;
mod metrics;
mod state;
#[cfg(test)]
mod test_utils;

pub use config::{BreakerCapacity, CircuitBreakerConfig, FailureThreshold, RecoveryAttempts};
pub use manager::CircuitBreakerManager;
pub use metrics::CircuitBreakerMetrics;
pub use state::CircuitState;

#[inline]
fn now() -> Instant {
    #[cfg(test)]
    if let Some(instant) = test_utils::test_now() {
        return instant;
    }
    Instant::now()
}

#[inline]
#[must_use = "timeout check result determines circuit breaker behavior"]
fn has_timeout_elapsed(since: Option<Instant>, timeout: Duration) -> bool {
    since.is_some_and(|t| now().saturating_duration_since(t) >= timeout)
}

#[cfg(test)]
mod time_tests {
    use super::*;
    use crate::circuit_breaker::test_utils::{TestTimeGuard, advance_test_time, reset_test_time};
    use proptest::prelude::*;
    use serial_test::serial;

    proptest! {
        #[test]
        #[serial]
        fn prop_none_never_times_out(timeout_ms in 1_u64..10000) {
            reset_test_time();
            prop_assert!(!has_timeout_elapsed(None, Duration::from_millis(timeout_ms)));
        }
    }

    #[test]
    #[serial]
    fn test_timeout_elapsed_is_monotonic() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let start = Some(now());
        assert!(!has_timeout_elapsed(start, Duration::from_millis(100)));
        advance_test_time(Duration::from_millis(99));
        assert!(!has_timeout_elapsed(start, Duration::from_millis(100)));
        advance_test_time(Duration::from_millis(1));
        assert!(has_timeout_elapsed(start, Duration::from_millis(100)));
    }
}
