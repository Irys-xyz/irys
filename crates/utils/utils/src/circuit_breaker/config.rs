use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

macro_rules! non_zero_newtype {
    ($name:ident, $nz:ty, $prim:ty) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct $name($nz);

        impl $name {
            #[inline]
            pub const fn new(value: $nz) -> Self {
                Self(value)
            }

            #[inline]
            pub const fn get(&self) -> $prim {
                self.0.get()
            }
        }
    };
}

non_zero_newtype!(BreakerCapacity, NonZeroUsize, usize);
non_zero_newtype!(FailureThreshold, NonZeroU32, u32);
non_zero_newtype!(RecoveryAttempts, NonZeroU32, u32);

#[derive(Debug, Clone, Copy)]
pub struct CircuitBreakerConfig {
    pub capacity: BreakerCapacity,
    pub failure_threshold: FailureThreshold,
    pub cooldown_duration: Duration,
    pub stale_timeout: Duration,
    pub recovery_attempts: RecoveryAttempts,
}

impl Default for CircuitBreakerConfig {
    fn default() -> Self {
        Self::p2p_defaults()
    }
}

impl CircuitBreakerConfig {
    pub fn p2p_defaults() -> Self {
        Self {
            capacity: BreakerCapacity::new(NonZeroUsize::new(1000).unwrap()),
            failure_threshold: FailureThreshold::new(NonZeroU32::new(5).unwrap()),
            cooldown_duration: Duration::from_secs(30),
            stale_timeout: Duration::from_secs(600),
            recovery_attempts: RecoveryAttempts::new(NonZeroU32::new(3).unwrap()),
        }
    }

    pub fn testing() -> Self {
        Self {
            capacity: BreakerCapacity::new(NonZeroUsize::new(100).unwrap()),
            failure_threshold: FailureThreshold::new(NonZeroU32::new(100).unwrap()),
            cooldown_duration: Duration::from_millis(100),
            stale_timeout: Duration::from_secs(60),
            recovery_attempts: RecoveryAttempts::new(NonZeroU32::new(50).unwrap()),
        }
    }
}
