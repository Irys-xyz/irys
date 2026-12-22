use std::collections::HashMap;
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::breaker::CircuitBreaker;
use super::config::CircuitBreakerConfig;
use super::metrics::CircuitBreakerMetrics;
use super::state::CircuitState;

#[derive(Debug)]
pub struct CircuitBreakerManager<K>
where
    K: Eq + Hash + Clone + Debug,
{
    breakers: Arc<Mutex<HashMap<K, CircuitBreaker>>>,
    capacity: usize,
    config: CircuitBreakerConfig,
}

impl<K> CircuitBreakerManager<K>
where
    K: Eq + Hash + Clone + Debug,
{
    pub fn new(config: CircuitBreakerConfig) -> Self {
        Self {
            breakers: Arc::new(Mutex::new(HashMap::new())),
            capacity: config.capacity.get(),
            config,
        }
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<K, CircuitBreaker>> {
        self.breakers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn retain_fresh(breakers: &mut HashMap<K, CircuitBreaker>) {
        let before = breakers.len();
        breakers.retain(|_, breaker| !breaker.is_stale());
        let removed = before - breakers.len();
        if removed > 0 {
            tracing::debug!(removed, "cleaned up stale circuit breakers");
        }
    }

    fn get_or_create<'a>(
        breakers: &'a mut HashMap<K, CircuitBreaker>,
        key: &K,
        capacity: usize,
        config: &CircuitBreakerConfig,
    ) -> Option<&'a mut CircuitBreaker> {
        if breakers.contains_key(key) {
            return breakers.get_mut(key);
        }

        if breakers.len() >= capacity {
            Self::retain_fresh(breakers);
            if breakers.len() >= capacity {
                tracing::warn!(
                    ?key,
                    capacity,
                    current = breakers.len(),
                    "circuit breaker capacity reached, cannot create new breaker"
                );
                return None;
            }
        }

        tracing::trace!(?key, "created new circuit breaker");
        Some(
            breakers
                .entry(key.clone())
                .or_insert_with(|| CircuitBreaker::new(config)),
        )
    }

    #[must_use = "ignoring availability check defeats the purpose of circuit breaker"]
    pub fn is_available(&self, key: &K) -> bool {
        let mut breakers = self.lock();
        if let Some(breaker) = breakers.get_mut(key) {
            let available = breaker.is_available();
            tracing::trace!(?key, available, "circuit breaker availability check");
            return available;
        }

        match Self::get_or_create(&mut breakers, key, self.capacity, &self.config) {
            Some(breaker) => breaker.is_available(),
            None => false, // Capacity reached, fail-closed
        }
    }

    /// Whether a filter may select this key.
    ///
    /// Filters use this. It does not change state, consume a half-open trial,
    /// or refresh last access. A caller that is about to send must use
    /// [`Self::is_available`], which grants the trial.
    #[must_use]
    pub fn would_allow(&self, key: &K) -> bool {
        let breakers = self.lock();
        match breakers.get(key) {
            Some(breaker) => breaker.would_allow(),
            // No insert. A missing key is selectable only when admission
            // could create a breaker. At capacity it fail-closes.
            None => breakers.len() < self.capacity,
        }
    }

    /// Grant one recovery probe, ignoring the open cooldown.
    ///
    /// A closed breaker returns true and does not consume a trial. An open
    /// breaker moves to half-open and consumes one trial even when the cooldown
    /// has not elapsed. Grants stay bounded by `recovery_attempts` per window.
    /// The source-peer body pull and the announced-chunk fetch use this.
    /// Every other send uses [`Self::is_available`].
    #[must_use]
    pub fn begin_probe(&self, key: &K) -> bool {
        match self.lock().get_mut(key) {
            Some(breaker) => breaker.begin_probe(),
            // Closed, and not yet tracked. Do not consume a trial or create one.
            None => true,
        }
    }

    pub fn record_success(&self, key: &K) {
        if let Some(breaker) = self.lock().get_mut(key) {
            breaker.record_success();
            tracing::trace!(?key, "recorded success");
        }
    }

    pub fn record_failure(&self, key: &K) {
        let mut breakers = self.lock();
        if let Some(breaker) = Self::get_or_create(&mut breakers, key, self.capacity, &self.config)
        {
            breaker.record_failure();
            let state = breaker.state();
            tracing::debug!(?key, ?state, "recorded failure");
        }
    }

    pub fn cleanup_stale(&self) {
        Self::retain_fresh(&mut self.lock());
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn metrics(&self) -> CircuitBreakerMetrics<K> {
        let breakers = self.lock();
        let mut metrics = CircuitBreakerMetrics::default();

        for (key, breaker) in breakers.iter() {
            metrics.total_count += 1;
            match breaker.state() {
                CircuitState::Closed => metrics.closed_count += 1,
                CircuitState::Open => {
                    metrics.open_count += 1;
                    metrics.open_keys.push(key.clone());
                }
                CircuitState::HalfOpen => metrics.half_open_count += 1,
            }
        }

        metrics
    }
}

impl<K> Clone for CircuitBreakerManager<K>
where
    K: Eq + Hash + Clone + Debug,
{
    fn clone(&self) -> Self {
        Self {
            breakers: Arc::clone(&self.breakers),
            capacity: self.capacity,
            config: self.config,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_utils::{TestConfigBuilder, TestTimeGuard, advance_test_time};
    use super::*;
    use serial_test::serial;
    use std::time::Duration;

    #[derive(Debug, Clone, Hash, Eq, PartialEq)]
    struct TestKey(String);

    fn test_config() -> CircuitBreakerConfig {
        TestConfigBuilder::default()
            .cooldown_duration(Duration::from_secs(10))
            .build()
    }

    fn test_config_with_stale_timeout(timeout: Duration) -> CircuitBreakerConfig {
        TestConfigBuilder::default().stale_timeout(timeout).build()
    }

    #[tokio::test]
    async fn test_is_available_creates_breaker() {
        let config = CircuitBreakerConfig::default();
        let p2p = CircuitBreakerConfig::p2p_defaults();
        assert_eq!(config.capacity, p2p.capacity);
        assert_eq!(config.failure_threshold, p2p.failure_threshold);
        assert_eq!(config.cooldown_duration, p2p.cooldown_duration);
        assert_eq!(config.stale_timeout, p2p.stale_timeout);
        assert_eq!(config.recovery_attempts, p2p.recovery_attempts);

        let testing = CircuitBreakerConfig::testing();
        assert_eq!(testing.capacity.get(), 100);
        assert_eq!(testing.failure_threshold.get(), 100);
        assert_eq!(testing.cooldown_duration, Duration::from_millis(100));
        assert_eq!(testing.stale_timeout, Duration::from_secs(60));
        assert_eq!(testing.recovery_attempts.get(), 50);

        let manager = CircuitBreakerManager::<TestKey>::new(config);
        assert!(manager.is_empty());

        let key = TestKey("test1".to_string());
        assert!(manager.is_available(&key));
        assert!(!manager.is_empty());
        assert_eq!(manager.len(), 1);
    }

    #[tokio::test]
    async fn test_record_failure_trips_circuit() {
        let config = test_config();
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        let key = TestKey("test1".to_string());

        for _ in 0..3 {
            manager.record_failure(&key);
        }

        assert!(!manager.is_available(&key));
    }

    #[tokio::test]
    async fn test_record_success_closes_circuit() {
        let config = test_config();
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        let key = TestKey("test1".to_string());

        for _ in 0..3 {
            manager.record_failure(&key);
        }
        assert!(!manager.is_available(&key));

        manager.record_success(&key);
        assert!(manager.is_available(&key));
    }

    #[test]
    #[serial]
    fn test_cleanup_removes_stale_breakers() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = test_config_with_stale_timeout(Duration::from_millis(100));
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        let key1 = TestKey("test1".to_string());
        let key2 = TestKey("test2".to_string());

        let _ = manager.is_available(&key1);
        let _ = manager.is_available(&key2);
        assert_eq!(manager.len(), 2);

        advance_test_time(Duration::from_millis(150));

        manager.cleanup_stale();
        assert!(manager.is_empty());
        assert_eq!(manager.len(), 0);
    }

    #[test]
    #[serial]
    fn test_cleanup_keeps_active_breakers() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = test_config_with_stale_timeout(Duration::from_millis(200));
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        let key1 = TestKey("test1".to_string());
        let key2 = TestKey("test2".to_string());

        let _ = manager.is_available(&key1);
        let _ = manager.is_available(&key2);

        advance_test_time(Duration::from_millis(100));

        // Refresh key1's access time
        let _ = manager.is_available(&key1);

        // Advance past key2's stale timeout (key2 last accessed at t=1s, now t=1.35s)
        advance_test_time(Duration::from_millis(150));

        // Cleanup should only remove key2
        manager.cleanup_stale();
        assert_eq!(manager.len(), 1);

        // key1 should still work
        assert!(manager.is_available(&key1));
    }

    #[tokio::test]
    async fn test_capacity_enforcement_fail_closed() {
        let config = TestConfigBuilder::default().capacity(3).build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        // Fill to capacity
        let key1 = TestKey("test1".to_string());
        let key2 = TestKey("test2".to_string());
        let key3 = TestKey("test3".to_string());

        let _ = manager.is_available(&key1);
        let _ = manager.is_available(&key2);
        let _ = manager.is_available(&key3);
        assert_eq!(manager.len(), 3);

        // Attempt to create 4th breaker should fail-closed
        let key4 = TestKey("test4".to_string());
        use tracing_subscriber::layer::SubscriberExt as _;
        let sink_subscriber = tracing_subscriber::Registry::default()
            .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink));
        tracing::subscriber::with_default(sink_subscriber, || {
            assert!(!manager.is_available(&key4));
            assert_eq!(manager.len(), 3);

            // Record failure on new key should be ignored
            manager.record_failure(&key4);
            assert_eq!(manager.len(), 3);
        });
    }

    #[test]
    #[serial]
    fn test_capacity_enforcement_allows_after_cleanup() {
        let _guard = TestTimeGuard::new(1_000_000_000);

        let config = TestConfigBuilder::default()
            .capacity(2)
            .stale_timeout(Duration::from_millis(100))
            .build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        // Fill to capacity
        let key1 = TestKey("test1".to_string());
        let key2 = TestKey("test2".to_string());

        let _ = manager.is_available(&key1);
        let _ = manager.is_available(&key2);
        assert_eq!(manager.len(), 2);

        // Advance past stale timeout
        advance_test_time(Duration::from_millis(150));

        // New key should trigger cleanup and succeed
        let key3 = TestKey("test3".to_string());
        assert!(manager.is_available(&key3));
        assert_eq!(manager.len(), 1);
    }

    #[test]
    fn would_allow_refuses_an_untracked_key_at_capacity() {
        let config = TestConfigBuilder::default().capacity(2).build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);

        let first = TestKey("tracked-1".to_string());
        let second = TestKey("tracked-2".to_string());
        assert!(manager.is_available(&first));
        assert!(manager.is_available(&second));
        assert_eq!(manager.len(), 2);

        let missing = TestKey("untracked".to_string());
        assert!(
            !manager.would_allow(&missing),
            "a full map must not select a key that admission cannot track"
        );
        assert_eq!(manager.len(), 2);
        assert!(!manager.lock().contains_key(&missing));

        let room =
            CircuitBreakerManager::<TestKey>::new(TestConfigBuilder::default().capacity(2).build());
        let open_slot = TestKey("open-slot".to_string());
        assert!(room.is_available(&TestKey("one".to_string())));
        assert!(
            room.would_allow(&open_slot),
            "a free slot must still let a filter select an untracked key"
        );
        assert_eq!(room.len(), 1);
        assert!(!room.lock().contains_key(&open_slot));
    }

    #[test]
    #[serial]
    fn would_allow_does_not_create_a_breaker_or_consume_trials() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = TestConfigBuilder::default()
            .cooldown_duration(Duration::from_millis(100))
            .recovery_attempts(2)
            .build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);
        let key = TestKey("peer".to_string());

        assert!(manager.would_allow(&key));
        assert_eq!(manager.len(), 0);

        for _ in 0..3 {
            manager.record_failure(&key);
        }
        assert!(!manager.would_allow(&key));
        let len = manager.len();

        advance_test_time(Duration::from_millis(150));
        assert!(manager.would_allow(&key));
        assert_eq!(manager.len(), len);
        assert_eq!(manager.metrics().half_open_count, 0);
        assert_eq!(manager.metrics().open_count, 1);

        assert!(manager.is_available(&key));
        assert_eq!(manager.metrics().half_open_count, 1);
        assert!(manager.is_available(&key));
        assert!(!manager.is_available(&key));
    }

    #[test]
    #[serial]
    fn begin_probe_before_cooldown_grants_at_most_recovery_attempts() {
        let _guard = TestTimeGuard::new(1_000_000_000);
        let config = TestConfigBuilder::default()
            .cooldown_duration(Duration::from_secs(10))
            .recovery_attempts(3)
            .build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);
        let key = TestKey("peer".to_string());

        for _ in 0..3 {
            manager.record_failure(&key);
        }
        assert!(!manager.would_allow(&key));

        assert!(manager.begin_probe(&key));
        assert!(manager.begin_probe(&key));
        assert!(manager.begin_probe(&key));
        assert!(!manager.begin_probe(&key));

        let other = TestKey("other".to_string());
        assert!(manager.begin_probe(&other));
        assert_eq!(manager.len(), 1);
    }

    /// One expired window, many threads. At most `recovery_attempts` grants.
    #[test]
    #[serial]
    fn half_open_window_reset_grants_at_most_recovery_attempts() {
        use std::sync::atomic::{AtomicU32, Ordering};
        use std::thread;

        let _guard = TestTimeGuard::new(1_000_000_000);
        let recovery_attempts = 3_u32;
        let config = TestConfigBuilder::default()
            .recovery_attempts(recovery_attempts)
            .build();
        let manager = CircuitBreakerManager::<TestKey>::new(config);
        let key = TestKey("peer".to_string());

        for _ in 0..3 {
            manager.record_failure(&key);
        }
        advance_test_time(Duration::from_millis(150));
        assert!(manager.begin_probe(&key));
        assert!(manager.begin_probe(&key));
        assert!(manager.begin_probe(&key));
        assert!(
            !manager.begin_probe(&key),
            "the first window is full and the cooldown has not elapsed"
        );

        advance_test_time(Duration::from_millis(150));

        let grants = Arc::new(AtomicU32::new(0));
        let mut handles = Vec::new();
        for _ in 0..8 {
            let manager = manager.clone();
            let key = key.clone();
            let grants = Arc::clone(&grants);
            handles.push(thread::spawn(move || {
                for _ in 0..8 {
                    if manager.begin_probe(&key) {
                        grants.fetch_add(1, Ordering::SeqCst);
                    }
                }
            }));
        }
        for handle in handles {
            handle.join().expect("grant thread");
        }

        let total = grants.load(Ordering::SeqCst);
        assert!(
            total >= 1,
            "an expired window must grant at least one trial"
        );
        assert!(
            total <= recovery_attempts,
            "one window grants at most recovery_attempts, got {total}"
        );
    }

    #[tokio::test]
    async fn test_manager_clone_shares_state() {
        let config = CircuitBreakerConfig::p2p_defaults();
        let manager1 = CircuitBreakerManager::<TestKey>::new(config);

        let key = TestKey("test1".to_string());
        let _ = manager1.is_available(&key);

        // Clone should share the same state across async tasks
        let manager2 = manager1.clone();
        let key_clone = key.clone();
        let handle = tokio::spawn(async move {
            assert_eq!(manager2.len(), 1);
            manager2.record_failure(&key_clone);
        });

        handle.await.unwrap();
        // Both should see the updated state
        assert_eq!(manager1.len(), 1);

        // Exercise signal shutdown helpers across every select branch.
        use irys_types::ShutdownReason;
        use tracing::instrument::WithSubscriber as _;
        use tracing_subscriber::layer::SubscriberExt as _;

        let subscriber = || {
            tracing_subscriber::Registry::default()
                .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink))
        };

        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let completed = crate::signal::run_until_ctrl_c_or_channel_message(
            async { Ok(()) },
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await
        .unwrap();
        assert!(matches!(
            completed,
            ShutdownReason::ServiceCompleted(ref name) if name == "test-service"
        ));

        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let failed = crate::signal::run_until_ctrl_c_or_channel_message(
            async { Err(eyre::eyre!("worker failed")) },
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await
        .unwrap();
        assert!(matches!(
            failed,
            ShutdownReason::FatalError(ref msg) if msg == "worker failed"
        ));

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        tx.send(ShutdownReason::ServiceExited).await.unwrap();
        let from_channel = crate::signal::run_until_ctrl_c_or_channel_message(
            std::future::pending(),
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await
        .unwrap();
        assert!(matches!(from_channel, ShutdownReason::ServiceExited));

        let (tx, rx) = tokio::sync::mpsc::channel(1);
        drop(tx);
        let closed = crate::signal::run_until_ctrl_c_or_channel_message(
            std::future::pending(),
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await
        .unwrap();
        assert!(matches!(closed, ShutdownReason::ShutdownChannelClosed));

        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let ctrl_c = crate::signal::run_until_shutdown(
            std::future::pending(),
            std::future::ready(()),
            std::future::pending::<()>(),
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await;
        assert!(matches!(ctrl_c, ShutdownReason::CtrlC));

        let (_tx, rx) = tokio::sync::mpsc::channel(1);
        let sigterm = crate::signal::run_until_shutdown(
            std::future::pending(),
            std::future::pending::<()>(),
            std::future::ready(()),
            rx,
            "test-service",
        )
        .with_subscriber(subscriber())
        .await;
        assert!(matches!(sigterm, ShutdownReason::SigTerm));
    }

    mod proptests {
        use super::*;
        use proptest::prelude::*;

        proptest! {

            #[test]
            fn prop_success_after_failure_always_available(
                num_failures in 0_u32..20,
            ) {
                let config = test_config();
                let manager = CircuitBreakerManager::<String>::new(config);

                let key = "test-key".to_string();

                for _ in 0..num_failures {
                    manager.record_failure(&key);
                }

                manager.record_success(&key);

                // Invariant: After success, circuit is available
                prop_assert!(manager.is_available(&key));
            }

            #[test]
            fn prop_metrics_counts_match_reality(
                operations in prop::collection::vec(
                    (prop::bool::ANY, 0_usize..10),
                    0..50
                )
            ) {
                let config = CircuitBreakerConfig::p2p_defaults();
                let manager = CircuitBreakerManager::<String>::new(config);

                for (is_success, key_idx) in operations {
                    let key = format!("key-{}", key_idx);
                    if is_success {
                        manager.record_success(&key);
                    } else {
                        manager.record_failure(&key);
                    }
                }

                let metrics = manager.metrics();

                // Invariant: Metrics counts sum to total
                prop_assert_eq!(
                    metrics.total_count,
                    metrics.closed_count + metrics.open_count + metrics.half_open_count
                );

                // Invariant: open_keys length matches open_count
                prop_assert_eq!(metrics.open_keys.len(), metrics.open_count);

                // Invariant: Health ratio between 0.0 and 1.0
                let health = metrics.health_ratio();
                prop_assert!((0.0..=1.0).contains(&health));
            }

            #[test]
            fn prop_state_consistency_under_operations(
                operations in prop::collection::vec(
                    prop::bool::ANY,
                    1..20
                )
            ) {
                let config = CircuitBreakerConfig::p2p_defaults();
                let manager = CircuitBreakerManager::<String>::new(config);

                let key = "shared-key".to_string();

                for is_success in operations.iter() {
                    if *is_success {
                        manager.record_success(&key);
                    } else {
                        manager.record_failure(&key);
                    }
                }

                // Invariant: Manager state remains consistent
                let metrics = manager.metrics();
                prop_assert_eq!(
                    metrics.total_count,
                    metrics.closed_count + metrics.open_count + metrics.half_open_count
                );

                // Invariant: Availability check is consistent
                let _ = manager.is_available(&key);
            }
        }
    }
}
