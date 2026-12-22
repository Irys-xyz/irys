use std::time::Instant;

use super::config::CircuitBreakerConfig;
use super::state::CircuitState;
use super::{has_timeout_elapsed, now};

#[derive(Debug)]
pub(super) struct CircuitBreaker {
    state: CircuitState,
    failure_count: u32,
    last_failure_time: Option<Instant>,
    last_access_time: Instant,
    /// When the latest half-open trial was granted. The open cooldown uses
    /// `last_failure_time`, and a refusal refreshes `last_access_time`,
    /// so neither can mark a trial. An exhausted window starts again once
    /// `cooldown_duration` has passed since this stamp.
    last_trial_granted: Option<Instant>,
    half_open_trial_count: u32,
    config: CircuitBreakerConfig,
}

impl CircuitBreaker {
    pub(super) fn new(config: &CircuitBreakerConfig) -> Self {
        Self {
            state: CircuitState::Closed,
            failure_count: 0,
            last_failure_time: None,
            last_access_time: now(),
            last_trial_granted: None,
            half_open_trial_count: 0,
            config: *config,
        }
    }

    #[inline]
    pub(super) fn record_success(&mut self) {
        self.failure_count = 0;
        self.half_open_trial_count = 0;
        self.last_failure_time = None;
        self.last_trial_granted = None;
        self.last_access_time = now();
        self.state = CircuitState::Closed;
    }

    #[inline]
    pub(super) fn record_failure(&mut self) {
        let current = now();
        self.last_failure_time = Some(current);
        self.last_access_time = current;

        if self.state == CircuitState::HalfOpen {
            // Leave the trial count. A recorded failure must not open a new
            // window: `begin_probe` ignores the open cooldown, so a zeroed
            // count would grant another `recovery_attempts` at once.
            // `grant_half_open_trial` refills only after `cooldown_duration`
            // since the last grant. `record_success` still zeroes the count,
            // so Closed → Open by the failure threshold starts from zero.
            self.state = CircuitState::Open;
            return;
        }

        self.failure_count = self.failure_count.saturating_add(1);
        if self.failure_count >= self.config.failure_threshold.get() {
            self.state = CircuitState::Open;
        }
    }

    #[inline]
    fn should_attempt_recovery(&self) -> bool {
        has_timeout_elapsed(self.last_failure_time, self.config.cooldown_duration)
    }

    /// Take one half-open trial. When the window is exhausted and the cooldown
    /// has passed since the last grant, start a new window instead of refusing.
    /// One unrecorded trial then blocks the peer for at most one cooldown.
    fn grant_half_open_trial(&mut self) -> bool {
        if self.half_open_trial_count < self.config.recovery_attempts.get() {
            self.half_open_trial_count += 1;
            self.last_trial_granted = Some(now());
            return true;
        }
        if has_timeout_elapsed(self.last_trial_granted, self.config.cooldown_duration) {
            self.half_open_trial_count = 1;
            self.last_trial_granted = Some(now());
            return true;
        }
        false
    }

    #[must_use = "ignoring availability check defeats the purpose of circuit breaker"]
    pub(super) fn is_available(&mut self) -> bool {
        self.last_access_time = now();

        match self.state {
            CircuitState::Closed => true,
            CircuitState::Open => {
                if !self.should_attempt_recovery() {
                    return false;
                }
                self.state = CircuitState::HalfOpen;
                self.grant_half_open_trial()
            }
            // The open cooldown still applies. Only `begin_probe` may spend a
            // trial before it elapses. A push or a normal pull must not.
            CircuitState::HalfOpen => {
                self.should_attempt_recovery() && self.grant_half_open_trial()
            }
        }
    }

    /// Non-consuming availability check. Does not change state, grant a trial,
    /// or refresh last access.
    pub(super) fn would_allow(&self) -> bool {
        match self.state {
            CircuitState::Closed => true,
            CircuitState::Open => self.should_attempt_recovery(),
            // Same gate as `is_available`: cooldown, then a trial left or a
            // window that can reset. A filter must not select a refused peer.
            CircuitState::HalfOpen => {
                self.should_attempt_recovery()
                    && (self.half_open_trial_count < self.config.recovery_attempts.get()
                        || has_timeout_elapsed(
                            self.last_trial_granted,
                            self.config.cooldown_duration,
                        ))
            }
        }
    }

    /// Grant one trial even when the open cooldown has not elapsed.
    ///
    /// Closed returns true and does not consume a trial. Open moves to
    /// half-open and consumes one trial. Grants stay bounded by
    /// `recovery_attempts` for the current window.
    pub(super) fn begin_probe(&mut self) -> bool {
        self.last_access_time = now();
        match self.state {
            CircuitState::Closed => true,
            CircuitState::HalfOpen => self.grant_half_open_trial(),
            CircuitState::Open => {
                self.state = CircuitState::HalfOpen;
                self.grant_half_open_trial()
            }
        }
    }

    #[inline]
    pub(super) fn is_stale(&self) -> bool {
        has_timeout_elapsed(Some(self.last_access_time), self.config.stale_timeout)
    }

    #[inline]
    pub(super) fn state(&self) -> CircuitState {
        self.state
    }

    #[cfg(test)]
    pub(super) fn failure_count(&self) -> u32 {
        self.failure_count
    }

    #[cfg(test)]
    fn trial_count(&self) -> u32 {
        self.half_open_trial_count
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::{TestConfigBuilder, TestTimeGuard, advance_test_time};
    use super::*;
    use serial_test::serial;
    use std::time::Duration;

    fn test_config_with_recovery_attempts(attempts: u32) -> CircuitBreakerConfig {
        TestConfigBuilder::default()
            .recovery_attempts(attempts)
            .build()
    }

    fn test_config_with_stale_timeout(timeout: Duration) -> CircuitBreakerConfig {
        TestConfigBuilder::default().stale_timeout(timeout).build()
    }

    #[test]
    #[serial]
    fn test_half_open_transition_after_cooldown() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = TestConfigBuilder::default().build();
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);

        advance_test_time(Duration::from_millis(150));

        assert!(breaker.is_available());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
    }

    #[test]
    #[serial]
    fn test_half_open_limits_recovery_attempts() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = test_config_with_recovery_attempts(2);
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }

        advance_test_time(Duration::from_millis(150));

        assert!(breaker.is_available());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        assert!(breaker.is_available());

        assert!(!breaker.is_available());
    }

    /// Unrecorded trials must not stick the breaker. Once the cooldown has
    /// passed since the last grant, a new window starts.
    #[test]
    #[serial]
    fn exhausted_half_open_trials_refresh_after_cooldown() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = test_config_with_recovery_attempts(3);
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);

        advance_test_time(Duration::from_millis(150));

        assert!(breaker.is_available());
        assert!(breaker.is_available());
        assert!(breaker.is_available());
        assert!(!breaker.is_available(), "trials in one window stay bounded");

        advance_test_time(Duration::from_millis(150));

        assert!(
            breaker.is_available(),
            "an exhausted half-open window must grant a trial after the cooldown"
        );
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
    }

    #[test]
    #[serial]
    fn half_open_failure_reopens_and_success_closes() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = TestConfigBuilder::default().build();
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }
        advance_test_time(Duration::from_millis(150));
        assert!(breaker.is_available());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        breaker.record_failure();
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.is_available());

        advance_test_time(Duration::from_millis(150));
        assert!(breaker.is_available());
        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert_eq!(breaker.trial_count(), 0);
        assert!(breaker.is_available());
    }

    #[test]
    #[serial]
    fn would_allow_does_not_change_state_or_consume_trials() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = test_config_with_recovery_attempts(2);
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }
        advance_test_time(Duration::from_millis(150));

        assert!(breaker.would_allow());
        assert_eq!(breaker.state(), CircuitState::Open);
        assert_eq!(breaker.trial_count(), 0);
        for _ in 0..20 {
            assert!(breaker.would_allow());
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        assert_eq!(breaker.trial_count(), 0);

        assert!(breaker.is_available());
        assert!(breaker.is_available());
        assert!(!breaker.is_available());
    }

    #[test]
    #[serial]
    fn would_allow_does_not_refresh_last_access() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = test_config_with_stale_timeout(Duration::from_millis(100));
        let breaker = CircuitBreaker::new(&config);

        advance_test_time(Duration::from_millis(60));
        assert!(breaker.would_allow());
        advance_test_time(Duration::from_millis(50));

        assert!(breaker.is_stale());
    }

    /// A push uses `is_available`. That must not spend the trials `begin_probe`
    /// opened while the open cooldown still has time left. The filter uses
    /// `would_allow` and must refuse the same peer.
    #[test]
    #[serial]
    fn half_open_ordinary_admission_keeps_the_open_cooldown() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let recovery_attempts = 3_u32;
        let config = test_config_with_recovery_attempts(recovery_attempts);
        let mut breaker = CircuitBreaker::new(&config);

        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.is_available());

        assert!(breaker.begin_probe());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert_eq!(breaker.trial_count(), 1);

        assert!(
            !breaker.is_available(),
            "a push must not take a half-open trial before the open cooldown"
        );
        assert_eq!(
            breaker.trial_count(),
            1,
            "a refused push must not consume a trial"
        );
        assert!(
            !breaker.would_allow(),
            "a filter must not select a peer that admission will refuse"
        );
        assert_eq!(breaker.trial_count(), 1);

        let mut probes = 1_u32;
        while breaker.begin_probe() {
            probes += 1;
        }
        assert_eq!(
            probes, recovery_attempts,
            "begin_probe still grants until recovery_attempts during the cooldown"
        );
        assert_eq!(breaker.trial_count(), recovery_attempts);
        assert!(!breaker.is_available());

        advance_test_time(Duration::from_millis(150));

        assert!(breaker.would_allow());
        assert!(
            breaker.is_available(),
            "after the cooldown ordinary admission grants a trial"
        );
    }

    #[test]
    #[serial]
    fn begin_probe_ignores_open_cooldown_and_caps_trials() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = test_config_with_recovery_attempts(3);
        let mut breaker = CircuitBreaker::new(&config);

        assert!(breaker.begin_probe());
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert_eq!(breaker.trial_count(), 0);

        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        assert!(!breaker.would_allow());

        assert!(breaker.begin_probe());
        assert!(breaker.begin_probe());
        assert!(breaker.begin_probe());
        assert!(!breaker.begin_probe());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);
        assert_eq!(breaker.trial_count(), 3);
    }

    /// A recorded half-open failure must not start a new trial window.
    /// `begin_probe` ignores the open cooldown, so clearing the count would
    /// hand out another `recovery_attempts` at once. The window refills only
    /// after `cooldown_duration` since the last grant.
    #[test]
    #[serial]
    fn recorded_half_open_failure_does_not_refill_the_trial_window() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let recovery_attempts = 3_u32;
        let config = test_config_with_recovery_attempts(recovery_attempts);
        let mut breaker = CircuitBreaker::new(&config);

        // Closed → Open by the failure threshold starts from a fresh window.
        // `record_success` is what zeroes the count.
        assert_eq!(breaker.trial_count(), 0);
        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        assert_eq!(breaker.trial_count(), 0);

        // The open cooldown still gates `is_available`.
        assert!(!breaker.is_available());
        advance_test_time(Duration::from_millis(150));
        assert!(breaker.is_available());
        assert_eq!(breaker.state(), CircuitState::HalfOpen);

        breaker.record_success();
        assert_eq!(breaker.state(), CircuitState::Closed);
        assert_eq!(breaker.trial_count(), 0);

        for _ in 0..3 {
            breaker.record_failure();
        }
        assert_eq!(breaker.state(), CircuitState::Open);
        assert_eq!(breaker.trial_count(), 0);

        let mut grants = 0_u32;
        for _ in 0..(recovery_attempts + 2) {
            if breaker.begin_probe() {
                grants += 1;
                breaker.record_failure();
                assert_eq!(breaker.state(), CircuitState::Open);
            }
        }
        assert_eq!(
            grants, recovery_attempts,
            "recorded failures must not grant past recovery_attempts before the cooldown"
        );
        assert!(!breaker.begin_probe());

        advance_test_time(Duration::from_millis(150));
        assert!(
            breaker.begin_probe(),
            "after the cooldown one more grant is allowed"
        );

        breaker.record_success();
        assert_eq!(breaker.trial_count(), 0);
        assert_eq!(breaker.state(), CircuitState::Closed);
    }

    #[test]
    #[serial]
    fn test_is_stale_after_timeout() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = test_config_with_stale_timeout(Duration::from_millis(100));
        let breaker = CircuitBreaker::new(&config);

        assert!(!breaker.is_stale());

        advance_test_time(Duration::from_millis(150));

        assert!(breaker.is_stale());
    }

    #[test]
    #[serial]
    fn test_is_available_updates_access_time() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = test_config_with_stale_timeout(Duration::from_millis(100));
        let mut breaker = CircuitBreaker::new(&config);

        advance_test_time(Duration::from_millis(60));

        let _ = breaker.is_available();

        assert!(!breaker.is_stale());
    }

    mod proptests {
        use super::super::super::test_utils::{
            TestConfigBuilder, TestTimeGuard, advance_test_time,
        };
        use super::*;
        use proptest::prelude::*;
        use serial_test::serial;

        fn proptest_config(failure_threshold: u32) -> CircuitBreakerConfig {
            TestConfigBuilder::default()
                .failure_threshold(failure_threshold)
                .cooldown_duration(Duration::from_millis(50))
                .stale_timeout(Duration::from_secs(10))
                .build()
        }

        fn proptest_config_with_recovery(
            failure_threshold: u32,
            recovery_attempts: u32,
        ) -> CircuitBreakerConfig {
            TestConfigBuilder::default()
                .failure_threshold(failure_threshold)
                .cooldown_duration(Duration::from_millis(50))
                .stale_timeout(Duration::from_secs(10))
                .recovery_attempts(recovery_attempts)
                .build()
        }

        proptest! {
            #[test]
            fn prop_success_always_resets_to_closed(
                failure_threshold in 1_u32..20,
                num_failures in 0_u32..50,
            ) {
                let config = proptest_config(failure_threshold);
                let mut breaker = CircuitBreaker::new(&config);

                for _ in 0..num_failures {
                    breaker.record_failure();
                }

                breaker.record_success();
                prop_assert_eq!(breaker.state(), CircuitState::Closed);
                prop_assert_eq!(breaker.failure_count(), 0);
            }

            #[test]
            fn prop_never_exceed_threshold_without_opening(
                failure_threshold in 2_u32..20,
                num_failures in 0_u32..50,
            ) {
                let config = proptest_config(failure_threshold);
                let mut breaker = CircuitBreaker::new(&config);

                for _ in 0..num_failures {
                    breaker.record_failure();
                    let state = breaker.state();
                    let count = breaker.failure_count();

                    // Invariant: If closed, count < threshold
                    if state == CircuitState::Closed {
                        prop_assert!(count < failure_threshold);
                    }
                }
            }

            #[test]
            #[serial]
            fn prop_half_open_single_failure_reopens(
                failure_threshold in 1_u32..20,
            ) {
                let _guard = TestTimeGuard::new(1_000_000_000);

                let config = proptest_config(failure_threshold);
                let mut breaker = CircuitBreaker::new(&config);

                for _ in 0..failure_threshold {
                    breaker.record_failure();
                }
                prop_assert_eq!(breaker.state(), CircuitState::Open);

                advance_test_time(Duration::from_millis(60));

                let _ = breaker.is_available();
                prop_assert_eq!(breaker.state(), CircuitState::HalfOpen);

                breaker.record_failure();
                prop_assert_eq!(breaker.state(), CircuitState::Open);
            }

            #[test]
            #[serial]
            fn prop_recovery_attempts_bounded(
                failure_threshold in 1_u32..20,
                recovery_attempts in 1_u32..10,
                extra_attempts in 0_u32..20,
            ) {
                let _guard = TestTimeGuard::new(1_000_000_000);

                let config = proptest_config_with_recovery(failure_threshold, recovery_attempts);
                let mut breaker = CircuitBreaker::new(&config);

                for _ in 0..failure_threshold {
                    breaker.record_failure();
                }

                advance_test_time(Duration::from_millis(60));
                let _ = breaker.is_available();
                prop_assert_eq!(breaker.state(), CircuitState::HalfOpen);

                let mut successful_attempts = 0;
                for _ in 0..(recovery_attempts + extra_attempts) {
                    if breaker.is_available() {
                        successful_attempts += 1;
                    }
                }
                prop_assert!(successful_attempts <= recovery_attempts);
            }

            #[test]
            fn prop_state_transitions_are_valid(
                operations in prop::collection::vec(
                    prop::bool::ANY,
                    0..100
                )
            ) {
                let config = TestConfigBuilder::default()
                    .cooldown_duration(Duration::from_millis(10))
                    .stale_timeout(Duration::from_secs(10))
                    .recovery_attempts(2)
                    .build();
                let mut breaker = CircuitBreaker::new(&config);

                for is_success in operations {
                    let before_state = breaker.state();

                    if is_success {
                        breaker.record_success();
                        // Success always leads to Closed
                        prop_assert_eq!(breaker.state(), CircuitState::Closed);
                    } else {
                        breaker.record_failure();
                        let after_state = breaker.state();

                        // Valid transitions: Closed→Open, HalfOpen→Open, or stay same
                        match (before_state, after_state) {
                            (CircuitState::Closed, CircuitState::Closed | CircuitState::Open)
                            | (CircuitState::Open | CircuitState::HalfOpen, CircuitState::Open) => {
                            }
                            _ => prop_assert!(false, "Invalid state transition"),
                        }
                    }
                }
            }
        }
    }
}
