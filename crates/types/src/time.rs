use alloy_rlp::{Decodable, Encodable};
use bytes::Buf as _;
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db::DatabaseError;
#[cfg(feature = "db")]
use reth_db::table::{Decode, Encode};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Instant, SystemTime};

/// Zero-cost newtype wrapper for Unix timestamps in seconds
///
/// Represents seconds since the Unix epoch (1970-01-01 00:00:00 UTC).
/// Uses u64 internally for maximum range
///
/// # Examples
///
/// ```
/// use irys_types::UnixTimestamp;
///
/// // Get current timestamp
/// let now = UnixTimestamp::now().unwrap();
///
/// // Create from seconds
/// let ts = UnixTimestamp::from_secs(1609459200); // 2021-01-01 00:00:00 UTC
///
/// // Convert to seconds
/// let secs: u64 = ts.as_secs();
/// ```
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(transparent)]
pub struct UnixTimestamp(u64);

impl UnixTimestamp {
    /// Creates a UnixTimestamp from the current system time
    ///
    /// # Security Considerations
    ///
    /// System clock can be manipulated by privileged users, NTP, or manual changes.
    ///
    /// **Safe for**:
    /// - Cache eviction
    /// - Logging timestamps
    /// - Non-security-critical time tracking
    ///
    /// For distributed systems, ensure time synchronization (NTP) for consistency.
    ///
    /// # Errors
    ///
    /// Returns an error if the system time is before the Unix epoch.
    ///
    /// Note: this reads the real OS clock and is NOT routed through the test
    /// [`Clock`]. The accelerated test clock is read explicitly only where block
    /// timestamps are produced/validated (see `block_producer::current_timestamp`
    /// and `block_validation::timestamp_is_valid`), so virtual time never
    /// outruns real-time bookkeeping (cache TTLs, p2p, data-sync).
    #[inline]
    pub fn now() -> Result<Self, std::time::SystemTimeError> {
        Ok(Self(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_secs(),
        ))
    }

    /// Creates a UnixTimestamp from seconds since Unix epoch
    #[inline]
    pub const fn from_secs(secs: u64) -> Self {
        Self(secs)
    }

    /// Returns the number of seconds since Unix epoch
    #[inline]
    pub const fn as_secs(self) -> u64 {
        self.0
    }

    /// Saturating subtraction of duration in seconds
    #[inline]
    pub const fn saturating_sub_secs(self, secs: u64) -> Self {
        Self(self.0.saturating_sub(secs))
    }

    /// Returns the saturated number of seconds between two timestamps
    #[inline]
    pub const fn saturating_seconds_since(self, other: Self) -> u64 {
        self.0.saturating_sub(other.0)
    }
}

// Display as Unix timestamp in seconds
impl fmt::Display for UnixTimestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

// Allow conversion from u64
impl From<u64> for UnixTimestamp {
    #[inline]
    fn from(secs: u64) -> Self {
        Self(secs)
    }
}

// Allow conversion to u64
impl From<UnixTimestamp> for u64 {
    #[inline]
    fn from(ts: UnixTimestamp) -> Self {
        ts.0
    }
}

// Database encoding (reth_db compatibility)
// Uses big-endian (network byte order) for cross-platform compatibility
#[cfg(feature = "db")]
impl Encode for UnixTimestamp {
    type Encoded = [u8; 8];

    /// Encodes as big-endian bytes for database portability
    ///
    #[inline]
    fn encode(self) -> Self::Encoded {
        self.0.to_be_bytes()
    }
}

#[cfg(feature = "db")]
impl Decode for UnixTimestamp {
    /// Decodes from big-endian bytes
    #[inline]
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        if value.len() != 8 {
            return Err(DatabaseError::Decode);
        }
        let bytes: [u8; 8] = value.try_into().map_err(|_| DatabaseError::Decode)?;
        Ok(Self(u64::from_be_bytes(bytes)))
    }
}

// Compact encoding for database storage (reth_codecs compatibility)
impl Compact for UnixTimestamp {
    /// Compact encoding using big-endian for consistency with `Encode` trait
    ///
    /// Note: `buf.put_u64()` from bytes crate uses big-endian by default,
    /// maintaining compatibility with `Encode::encode()`
    #[inline]
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        buf.put_u64(self.0);
        8
    }

    #[inline]
    fn from_compact(mut buf: &[u8], _len: usize) -> (Self, &[u8]) {
        let val = buf.get_u64();
        (Self(val), buf)
    }
}

/// Zero-cost newtype wrapper for Unix timestamps in milliseconds
///
/// Represents milliseconds since the Unix epoch (1970-01-01 00:00:00 UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
#[repr(transparent)]
pub struct UnixTimestampMs(u128);

impl UnixTimestampMs {
    /// Creates a UnixTimestampMs from the current system time.
    ///
    /// Reads the real OS clock (NOT the test [`Clock`] funnel — see
    /// [`UnixTimestamp::now`]).
    #[inline]
    pub fn now() -> Result<Self, std::time::SystemTimeError> {
        Ok(Self(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_millis(),
        ))
    }

    /// Creates a UnixTimestampMs from milliseconds since Unix epoch
    #[inline]
    pub const fn from_millis(millis: u128) -> Self {
        Self(millis)
    }

    /// Returns the number of milliseconds since Unix epoch
    #[inline]
    pub const fn as_millis(self) -> u128 {
        self.0
    }

    /// Converts to seconds (lossy - truncates sub-second precision)
    #[inline]
    pub const fn to_secs(self) -> UnixTimestamp {
        let secs = self.0 / 1000;
        UnixTimestamp::from_secs(if secs > u64::MAX as u128 {
            u64::MAX
        } else {
            secs as u64
        })
    }

    /// Creates from a UnixTimestamp (lossless - extends with zero milliseconds)
    #[inline]
    pub const fn from_timestamp(ts: UnixTimestamp) -> Self {
        Self(ts.as_secs() as u128 * 1000)
    }

    /// Saturating subtraction of duration in milliseconds
    #[inline]
    pub const fn saturating_sub_millis(self, millis: u128) -> Self {
        Self(self.0.saturating_sub(millis))
    }

    /// Saturating addition of duration in milliseconds
    #[inline]
    pub const fn saturating_add_millis(self, millis: u128) -> Self {
        Self(self.0.saturating_add(millis))
    }

    /// Returns the saturated number of milliseconds between two timestamps
    #[inline]
    pub const fn saturating_millis_since(self, other: Self) -> u128 {
        self.0.saturating_sub(other.0)
    }

    /// Returns a mutable reference to the underlying bytes (for testing purposes)
    #[inline]
    pub fn as_mut_bytes(&mut self) -> &mut [u8] {
        bytemuck::bytes_of_mut(&mut self.0)
    }
}

impl fmt::Display for UnixTimestampMs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<u128> for UnixTimestampMs {
    #[inline]
    fn from(millis: u128) -> Self {
        Self(millis)
    }
}

impl From<UnixTimestampMs> for u128 {
    #[inline]
    fn from(ts: UnixTimestampMs) -> Self {
        ts.0
    }
}

// Custom serde: always use string format (matches existing block header JSON format)
impl Serialize for UnixTimestampMs {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.0.to_string())
    }
}

impl<'de> Deserialize<'de> for UnixTimestampMs {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;
        u128::from_str(&s)
            .map(Self)
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(feature = "db")]
impl Encode for UnixTimestampMs {
    type Encoded = [u8; 16];

    #[inline]
    fn encode(self) -> Self::Encoded {
        self.0.to_be_bytes()
    }
}

#[cfg(feature = "db")]
impl Decode for UnixTimestampMs {
    #[inline]
    fn decode(value: &[u8]) -> Result<Self, DatabaseError> {
        if value.len() != 16 {
            return Err(DatabaseError::Decode);
        }
        let bytes: [u8; 16] = value.try_into().map_err(|_| DatabaseError::Decode)?;
        Ok(Self(u128::from_be_bytes(bytes)))
    }
}

impl Compact for UnixTimestampMs {
    #[inline]
    fn to_compact<B>(&self, buf: &mut B) -> usize
    where
        B: bytes::BufMut + AsMut<[u8]>,
    {
        self.0.to_compact(buf)
    }

    #[inline]
    fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
        let (val, remaining) = u128::from_compact(buf, len);
        (Self(val), remaining)
    }
}

impl Encodable for UnixTimestampMs {
    #[inline]
    fn encode(&self, out: &mut dyn bytes::BufMut) {
        Encodable::encode(&self.0, out);
    }

    #[inline]
    fn length(&self) -> usize {
        Encodable::length(&self.0)
    }
}

impl Decodable for UnixTimestampMs {
    #[inline]
    fn decode(buf: &mut &[u8]) -> alloy_rlp::Result<Self> {
        <u128 as Decodable>::decode(buf).map(Self)
    }
}

/// Free-running virtual clock for tests. `now_ms()` advances on its own:
/// `anchor_wall_ms + monotonic_elapsed * factor + manual_offset`.
///
/// Elapsed is measured with a monotonic `Instant` (not `SystemTime`) so it is
/// immune to WSL2 CLOCK_REALTIME skew; the anchor and result are wall-clock,
/// which is the correct domain for block timestamps / hardfork activation.
#[derive(Debug)]
pub struct TestClock {
    anchor_wall_ms: u64,
    anchor_instant: Instant,
    factor: u64,
    offset_ms: AtomicU64,
}

impl TestClock {
    /// `anchor_wall_ms`: virtual wall time at install (typically real `now()`).
    /// `factor`: acceleration multiplier (virtual ms per real ms); clamped to >= 1.
    pub fn new(anchor_wall_ms: u64, factor: u64) -> Self {
        Self {
            anchor_wall_ms,
            anchor_instant: Instant::now(),
            factor: factor.max(1),
            offset_ms: AtomicU64::new(0),
        }
    }

    pub fn now_ms(&self) -> UnixTimestampMs {
        // Saturating u128 -> u64: elapsed ms only exceeds u64 after ~584M years,
        // and saturating keeps time monotonically increasing rather than wrapping.
        let elapsed_ms =
            u64::try_from(self.anchor_instant.elapsed().as_millis()).unwrap_or(u64::MAX);
        let virtual_ms = self
            .anchor_wall_ms
            .saturating_add(elapsed_ms.saturating_mul(self.factor))
            .saturating_add(self.offset_ms.load(Ordering::Relaxed));
        UnixTimestampMs::from_millis(u128::from(virtual_ms))
    }

    pub fn factor(&self) -> u64 {
        self.factor
    }

    /// Jump virtual time forward by `millis` (used by the harness `advance_time`).
    pub fn advance_millis(&self, millis: u64) {
        self.offset_ms.fetch_add(millis, Ordering::Relaxed);
    }
}

/// Process-wide time source. `Real` reads the OS clock (production default);
/// `Test` reads a virtual clock. Cloning `Test` shares the same atomic counter.
#[derive(Clone, Debug)]
pub enum Clock {
    Real,
    Test(Arc<TestClock>),
}

impl Clock {
    pub fn now_ms(&self) -> Result<UnixTimestampMs, std::time::SystemTimeError> {
        match self {
            Self::Real => Ok(UnixTimestampMs::from_millis(
                SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_millis(),
            )),
            Self::Test(t) => Ok(t.now_ms()),
        }
    }

    /// Real sleep duration needed for `virtual_ms` of virtual time to elapse.
    /// Real clock: 1:1. Test clock: divided by the acceleration factor (min 1ms
    /// so callers never busy-spin).
    pub fn real_duration_for_virtual_ms(&self, virtual_ms: u64) -> std::time::Duration {
        match self {
            Self::Real => std::time::Duration::from_millis(virtual_ms),
            Self::Test(t) => std::time::Duration::from_millis((virtual_ms / t.factor()).max(1)),
        }
    }
}

static GLOBAL_CLOCK: OnceLock<Clock> = OnceLock::new();
static REAL_CLOCK: Clock = Clock::Real;

/// The installed process clock, or `Real` if none was installed. Always Real in
/// production because nothing outside test harness code calls `install_clock`.
pub fn global_clock() -> &'static Clock {
    GLOBAL_CLOCK.get().unwrap_or(&REAL_CLOCK)
}

/// Install the process clock. Test-only. Idempotent: returns `false` (and keeps
/// the existing clock) if one is already installed.
#[cfg(any(test, feature = "test-utils"))]
pub fn install_clock(clock: Clock) -> bool {
    GLOBAL_CLOCK.set(clock).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn test_now() {
        let ts = UnixTimestamp::now().expect("Failed to get current time");
        assert!(ts.as_secs() > 0);
    }

    #[test]
    fn test_big_endian_encoding_format() {
        // Critical: Verify big-endian format (cross-platform compatibility)
        let ts = UnixTimestamp::from_secs(0x0102030405060708);
        let encoded = ts.encode();

        // Big-endian: most significant byte first
        assert_eq!(encoded, [0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);

        // Verify round-trip preserves big-endian
        let decoded = UnixTimestamp::decode(&encoded).unwrap();
        assert_eq!(decoded, ts);
    }

    #[rstest]
    #[case(&[], true)]
    #[case(&[0], true)]
    #[case(&[0, 1, 2, 3, 4, 5, 6], true)]
    #[case(&[0, 1, 2, 3, 4, 5, 6, 7, 8], true)]
    #[case(&[0; 7], true)]
    #[case(&[0; 9], true)]
    #[case(&[0; 8], false)]
    #[case(&[0xFF; 8], false)]
    fn test_decode_error_handling(#[case] input: &[u8], #[case] should_error: bool) {
        let result = UnixTimestamp::decode(input);
        assert_eq!(result.is_err(), should_error);

        if !should_error {
            // Verify the decoded values are correct
            if input == [0; 8] {
                assert_eq!(result.unwrap(), UnixTimestamp::from_secs(0));
            } else if input == [0xFF; 8] {
                assert_eq!(result.unwrap(), UnixTimestamp::from_secs(u64::MAX));
            }
        }
    }

    #[test]
    fn test_testclock_free_running_advances() {
        let c = TestClock::new(1_000_000, 1_000);
        let a = c.now_ms().as_millis();
        assert!(a >= 1_000_000, "now must be >= anchor");
        assert_eq!(c.factor(), 1_000);

        std::thread::sleep(std::time::Duration::from_millis(5));
        let b = c.now_ms().as_millis();
        assert!(b > a, "free-running clock must advance on its own");

        c.advance_millis(10_000);
        assert!(
            c.now_ms().as_millis() >= b + 10_000,
            "manual advance must apply on top of free-running time"
        );
    }

    #[test]
    fn test_clock_enum_now_ms() {
        // Real is close to SystemTime.
        let real = Clock::Real.now_ms().unwrap().as_millis();
        let sys = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis();
        assert!(sys.abs_diff(real) < 5_000);

        // Test reads its virtual value (factor 1 so it tracks ~anchor + elapsed).
        let t = Clock::Test(std::sync::Arc::new(TestClock::new(42_000, 1)));
        assert!(t.now_ms().unwrap().as_millis() >= 42_000);
    }

    #[test]
    fn test_global_clock_defaults_to_real_then_installs() {
        // NOTE: touches the process-global clock. nextest runs each test in its
        // own process, so this is isolated. Keep this the ONLY test in this
        // crate that installs a global clock.
        let sys = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        };

        // now() is NOT funneled through the clock — it always reads the OS clock.
        assert!(sys().abs_diff(UnixTimestampMs::now().unwrap().as_millis()) < 5_000);
        // global_clock() defaults to Real (~OS time).
        assert!(sys().abs_diff(global_clock().now_ms().unwrap().as_millis()) < 5_000);

        // After install, global_clock() returns virtual time...
        assert!(install_clock(Clock::Test(std::sync::Arc::new(
            TestClock::new(7_000_000, 1,)
        ))));
        assert!(global_clock().now_ms().unwrap().as_millis() >= 7_000_000);
        // ...while now() still reads the OS clock, unaffected by the install.
        assert!(sys().abs_diff(UnixTimestampMs::now().unwrap().as_millis()) < 5_000);

        // A second install is a no-op.
        assert!(!install_clock(Clock::Real));
        assert!(global_clock().now_ms().unwrap().as_millis() >= 7_000_000);
    }
}

#[cfg(test)]
mod property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Property: Database encoding roundtrip preserves all values
        ///
        /// Note: This is the actual storage format, must never fail.
        #[test]
        fn encode_decode_roundtrip(secs in any::<u64>()) {
            let original = UnixTimestamp::from_secs(secs);
            let encoded = original.encode();
            let decoded = UnixTimestamp::decode(&encoded).unwrap();
            prop_assert_eq!(original, decoded);
        }

        /// Property: Compact encoding roundtrip preserves all values
        ///
        /// Tests the reth_codecs Compact trait implementation.
        #[test]
        fn compact_roundtrip(secs in any::<u64>()) {
            use bytes::BytesMut;

            let original = UnixTimestamp::from_secs(secs);
            let mut buf = BytesMut::with_capacity(8);
            let len = original.to_compact(&mut buf);

            let (decoded, remaining) = UnixTimestamp::from_compact(&buf[..], len);
            prop_assert_eq!(original, decoded);
            prop_assert_eq!(remaining.len(), 0);
            prop_assert_eq!(len, 8);
        }

        /// Property: Serde serialization roundtrip preserves all values
        ///
        /// Tests that any UnixTimestamp can be serialized to JSON
        /// and deserialized back to the exact same value.
        #[test]
        fn serde_json_roundtrip(secs in any::<u64>()) {
            let original = UnixTimestamp::from_secs(secs);

            // JSON roundtrip
            let json = serde_json::to_string(&original).unwrap();
            let from_json: UnixTimestamp = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(original, from_json);
        }

        /// Property: saturating_sub always succeeds and is <= original
        #[test]
        fn saturating_sub_monotonic(secs in any::<u64>(), duration in any::<u64>()) {
            let ts = UnixTimestamp::from_secs(secs);
            let result = ts.saturating_sub_secs(duration);

            // Result should be <= original (monotonic)
            prop_assert!(result <= ts);
        }

        /// Property: saturating_seconds_since is consistent with subtraction
        #[test]
        fn saturating_seconds_since_consistent(a in any::<u64>(), b in any::<u64>()) {
            let ts_a = UnixTimestamp::from_secs(a);
            let ts_b = UnixTimestamp::from_secs(b);

            prop_assert_eq!(ts_a.saturating_seconds_since(ts_b), a.saturating_sub(b));
        }
    }
}

#[cfg(test)]
mod unix_timestamp_ms_tests {
    use super::*;
    use bytes::BytesMut;

    #[test]
    fn test_compact_variable_length() {
        // Zero should encode to 0 bytes
        let zero = UnixTimestampMs::from_millis(0);
        let mut buf = BytesMut::with_capacity(16);
        let len = zero.to_compact(&mut buf);
        assert_eq!(len, 0);
        let (decoded, _) = UnixTimestampMs::from_compact(&buf[..], len);
        assert_eq!(decoded, zero);

        // Small value should use fewer bytes
        let small = UnixTimestampMs::from_millis(255); // fits in 1 byte
        buf.clear();
        let len = small.to_compact(&mut buf);
        assert_eq!(len, 1);
        let (decoded, _) = UnixTimestampMs::from_compact(&buf[..], len);
        assert_eq!(decoded, small);

        // Max value should use all 16 bytes
        let max = UnixTimestampMs::from_millis(u128::MAX);
        buf.clear();
        let len = max.to_compact(&mut buf);
        assert_eq!(len, 16);
        let (decoded, _) = UnixTimestampMs::from_compact(&buf[..], len);
        assert_eq!(decoded, max);
    }

    #[test]
    fn test_to_secs_saturates_on_overflow() {
        let ts = UnixTimestampMs::from_millis((u64::MAX as u128 + 1) * 1000);
        assert_eq!(ts.to_secs(), UnixTimestamp::from_secs(u64::MAX));
    }

    #[test]
    fn test_serde_json_string_format() {
        // Verify JSON serializes as string (matches string_u128 format)
        let ts = UnixTimestampMs::from_millis(1609459200000);
        let json = serde_json::to_string(&ts).unwrap();
        assert_eq!(json, "\"1609459200000\"");

        // Deserialize from string
        let from_str: UnixTimestampMs = serde_json::from_str("\"1609459200000\"").unwrap();
        assert_eq!(from_str, ts);

        // Numbers should be rejected
        assert!(serde_json::from_str::<UnixTimestampMs>("12345").is_err());
    }
}

#[cfg(test)]
mod unix_timestamp_ms_property_tests {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #[test]
        fn compact_roundtrip_ms(millis in any::<u128>()) {
            use bytes::BytesMut;

            let original = UnixTimestampMs::from_millis(millis);
            let mut buf = BytesMut::with_capacity(16);
            let len = original.to_compact(&mut buf);

            let (decoded, remaining) = UnixTimestampMs::from_compact(&buf[..], len);
            prop_assert_eq!(original, decoded);
            prop_assert_eq!(remaining.len(), 0);
            // Variable-length: len depends on value (0-16 bytes)
            prop_assert!(len <= 16);
        }

        #[test]
        fn serde_json_roundtrip_ms(millis in any::<u128>()) {
            let original = UnixTimestampMs::from_millis(millis);

            let json = serde_json::to_string(&original).unwrap();
            let from_json: UnixTimestampMs = serde_json::from_str(&json).unwrap();
            prop_assert_eq!(original, from_json);
        }

        #[test]
        fn to_secs_consistent_with_saturating_division(millis in any::<u128>()) {
            let ts = UnixTimestampMs::from_millis(millis);
            let secs = millis / 1000;
            let expected_secs = if secs > u64::MAX as u128 {
                u64::MAX
            } else {
                secs as u64
            };
            prop_assert_eq!(ts.to_secs().as_secs(), expected_secs);
        }

        #[test]
        fn from_timestamp_to_secs_roundtrip(secs in any::<u64>()) {
            let original = UnixTimestamp::from_secs(secs);
            let ms = UnixTimestampMs::from_timestamp(original);
            prop_assert_eq!(ms.to_secs(), original);
        }

        /// Property: Our Compact impl produces identical output to native u128
        #[test]
        fn compact_matches_native_u128(millis in any::<u128>()) {
            use bytes::BytesMut;

            let ts = UnixTimestampMs::from_millis(millis);

            // Our impl
            let mut our_buf = BytesMut::with_capacity(16);
            let our_len = ts.to_compact(&mut our_buf);

            // Native u128 impl
            let mut native_buf = BytesMut::with_capacity(16);
            let native_len = millis.to_compact(&mut native_buf);

            // Must produce identical bytes and length
            prop_assert_eq!(our_len, native_len);
            prop_assert_eq!(&our_buf[..], &native_buf[..]);

            // Both must decode to same value
            let (our_decoded, _) = UnixTimestampMs::from_compact(&our_buf[..], our_len);
            let (native_decoded, _) = u128::from_compact(&native_buf[..], native_len);
            prop_assert_eq!(our_decoded.as_millis(), native_decoded);
        }
    }

    #[rstest::rstest]
    #[case::empty(&[])]
    #[case::too_short(&[0_u8; 15])]
    #[case::too_long(&[0_u8; 17])]
    fn unix_timestamp_ms_decode_rejects_wrong_length(#[case] bytes: &[u8]) {
        assert!(<UnixTimestampMs as reth_db::table::Decode>::decode(bytes).is_err());
    }
}
