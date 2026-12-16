use std::{
    fmt,
    ops::{Add, AddAssign, Deref, DerefMut, Rem},
};

use crate::RelativeChunkOffset;
use derive_more::{Add, Div, From, Into, Mul, Sub};
pub use nodit::{
    DiscreteFinite, InclusiveInterval, Interval,
    interval::{ie, ii},
};
use reth_codecs::Compact;
#[cfg(feature = "db")]
use reth_db::table::{Decode, Encode};
use serde::{Deserialize, Serialize};

pub const MEGABYTE: usize = 1024 * 1024;
pub const GIGABYTE: usize = MEGABYTE * 1024;
pub const TERABYTE: usize = GIGABYTE * 1024;

/// MDBX geometry upper bound for irys-owned databases in `RunMode::Test`.
///
/// MDBX maps the geometry's *upper bound* as virtual address space at open time
/// (it pre-reserves the whole range so the mapping base never moves, keeping its
/// zero-copy value pointers valid as the DB grows). The production caps are huge
/// (consensus inherits reth's 8 TiB default; submodules use 2 TiB) — harmless as
/// sparse reservations on a real disk, but when many test nodes run concurrently
/// (each mapping several such envs) the summed reservations can exhaust the
/// process's ~128 TiB user address space → `mmap` `ENOMEM` at DB open. Tests hold
/// only KB–MB, so a few GB is ample headroom (the cap is a hard ceiling — exceeding
/// it is `MDBX_MAP_FULL`, not an auto-grow) while shrinking the reservation ~1000x.
pub const TEST_DB_GEOMETRY_MAX_SIZE: usize = 4 * GIGABYTE;

/// Partition relative chunk offsets
#[derive(
    Default,
    Debug,
    Serialize,
    Deserialize,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Add,
    Sub,
    Div,
    From,
    Into,
    Hash,
    Compact,
)]
pub struct PartitionChunkOffset(pub u32);

/// Allow conversion from RelativeChunkOffset to PartitionChunkOffset for some calculations
impl From<PartitionChunkOffset> for RelativeChunkOffset {
    fn from(offset: PartitionChunkOffset) -> Self {
        Self::from(offset.0 as i32)
    }
}

#[macro_export]
macro_rules! partition_chunk_offset_ii {
    ($start:expr, $end:expr) => {
        ii(
            PartitionChunkOffset::from($start),
            PartitionChunkOffset::from($end),
        )
    };
}

#[macro_export]
macro_rules! partition_chunk_offset_ie {
    ($start:expr, $end:expr) => {
        $crate::storage::ie(
            PartitionChunkOffset::from($start),
            PartitionChunkOffset::from($end),
        )
    };
}

#[cfg(feature = "db")]
impl Decode for PartitionChunkOffset {
    fn decode(value: &[u8]) -> Result<Self, reth_db::DatabaseError> {
        if value.len() != 4 {
            return Err(reth_db::DatabaseError::Other(
                "Expected 4 bytes, got a different length".to_string(),
            ));
        }
        // Attempt to convert the byte slice into a u32 (big-endian format)
        let decoded_value = u32::from_be_bytes(
            value
                .try_into()
                .map_err(|_| reth_db::DatabaseError::Decode)?,
        );
        Ok(Self(decoded_value))
    }
}
#[cfg(feature = "db")]
impl Encode for PartitionChunkOffset {
    type Encoded = [u8; std::mem::size_of::<Self>()];
    fn encode(self) -> Self::Encoded {
        self.0.to_be_bytes()
    }
}

impl DiscreteFinite for PartitionChunkOffset {
    const MIN: Self = Self(0);
    const MAX: Self = Self(u32::MAX);
    fn up(self) -> Option<Self> {
        self.0.checked_add(1).map(PartitionChunkOffset)
    }
    fn down(self) -> Option<Self> {
        self.0.checked_sub(1).map(PartitionChunkOffset)
    }
}
impl Deref for PartitionChunkOffset {
    type Target = u32;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl DerefMut for PartitionChunkOffset {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<RelativeChunkOffset> for PartitionChunkOffset {
    fn from(value: RelativeChunkOffset) -> Self {
        Self::from(*value)
    }
}
impl From<LedgerChunkOffset> for PartitionChunkOffset {
    fn from(value: LedgerChunkOffset) -> Self {
        Self::from(*value)
    }
}

impl From<PartitionChunkOffset> for u64 {
    fn from(value: PartitionChunkOffset) -> Self {
        value.0 as Self
    }
}

impl Add<u32> for PartitionChunkOffset {
    type Output = Self;
    fn add(self, rhs: u32) -> Self::Output {
        Self(self.0 + rhs)
    }
}

impl Rem<u32> for PartitionChunkOffset {
    type Output = Self;
    fn rem(self, rhs: u32) -> Self::Output {
        Self(self.0 % rhs)
    }
}

impl From<u8> for PartitionChunkOffset {
    fn from(value: u8) -> Self {
        Self(value.into())
    }
}
impl From<u64> for PartitionChunkOffset {
    fn from(value: u64) -> Self {
        Self(value as u32)
    }
}
impl From<i32> for PartitionChunkOffset {
    fn from(value: i32) -> Self {
        Self(value as u32)
    }
}
impl fmt::Display for PartitionChunkOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl TryFrom<PartitionChunkOffset> for usize {
    type Error = &'static str;
    fn try_from(value: PartitionChunkOffset) -> Result<Self, Self::Error> {
        let value_u32 = value.0;
        value_u32
            .try_into()
            .map_err(|_| "Conversion to usize failed")
    }
}
/// Partition relative chunk interval/ranges
#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionChunkRange(pub Interval<PartitionChunkOffset>);

impl Deref for PartitionChunkRange {
    type Target = Interval<PartitionChunkOffset>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl From<Interval<PartitionChunkOffset>> for PartitionChunkRange {
    fn from(interval: Interval<PartitionChunkOffset>) -> Self {
        Self(interval)
    }
}
impl InclusiveInterval<PartitionChunkOffset> for PartitionChunkRange {
    fn start(&self) -> PartitionChunkOffset {
        self.0.start()
    }
    fn end(&self) -> PartitionChunkOffset {
        self.0.end()
    }
}
impl InclusiveInterval<u32> for PartitionChunkRange {
    fn start(&self) -> u32 {
        self.0.start().0 // Extracts u32 from PartitionChunkOffset
    }

    fn end(&self) -> u32 {
        self.0.end().0 // Extracts u32 from PartitionChunkOffset
    }
}
impl From<Interval<u32>> for PartitionChunkRange {
    fn from(interval: Interval<u32>) -> Self {
        Self(partition_chunk_offset_ii!(interval.start(), interval.end()))
    }
}

/// Ledger Relative chunk offsets

#[derive(
    Default,
    Debug,
    Serialize,
    Deserialize,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Add,
    Sub,
    Mul,
    Div,
    From,
    Into,
    Hash,
    Compact,
)]
pub struct LedgerChunkOffset(u64);

impl DiscreteFinite for LedgerChunkOffset {
    const MIN: Self = Self(0);
    const MAX: Self = Self(u64::MAX);
    fn up(self) -> Option<Self> {
        self.0.checked_add(1).map(LedgerChunkOffset)
    }
    fn down(self) -> Option<Self> {
        self.0.checked_sub(1).map(LedgerChunkOffset)
    }
}
impl Deref for LedgerChunkOffset {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Add<u32> for LedgerChunkOffset {
    type Output = Self;

    fn add(self, rhs: u32) -> Self::Output {
        Self::from(*self + rhs as u64)
    }
}
impl Add<u64> for LedgerChunkOffset {
    type Output = Self;

    fn add(self, rhs: u64) -> Self::Output {
        Self::from(*self + rhs)
    }
}

impl Rem<u64> for LedgerChunkOffset {
    type Output = Self;
    fn rem(self, rhs: u64) -> Self::Output {
        Self(self.0 % rhs)
    }
}

impl AddAssign<u64> for LedgerChunkOffset {
    fn add_assign(&mut self, rhs: u64) {
        self.0 = *(*self + rhs);
    }
}

impl From<u8> for LedgerChunkOffset {
    fn from(value: u8) -> Self {
        Self(value.into())
    }
}
impl From<u32> for LedgerChunkOffset {
    fn from(value: u32) -> Self {
        Self(value.into())
    }
}
impl From<i32> for LedgerChunkOffset {
    fn from(value: i32) -> Self {
        Self(value.try_into().expect("Value must be non-negative"))
    }
}
impl From<i64> for LedgerChunkOffset {
    fn from(value: i64) -> Self {
        Self(value.try_into().expect("Value must be non-negative"))
    }
}

impl fmt::Display for LedgerChunkOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl TryFrom<LedgerChunkOffset> for usize {
    type Error = &'static str;
    fn try_from(value: LedgerChunkOffset) -> Result<Self, Self::Error> {
        let value_u32 = value.0;
        value_u32
            .try_into()
            .map_err(|_| "Conversion to usize failed")
    }
}

/// Builds an **inclusive-inclusive** (`ii`) `LedgerChunkOffset` interval.
///
/// NOTE: the ledger-expiry consumers treat the resulting interval's `.end()` as
/// **exclusive** (loops use `< end`, trims use `>= end`). That is self-consistent
/// across those call sites today, but a future caller using nodit's `.contains()`
/// on this `ii` interval would double-count the boundary chunk. Reach for
/// `ledger_chunk_offset_ie!` (exclusive end) if you need half-open semantics.
#[macro_export]
macro_rules! ledger_chunk_offset_ii {
    ($start:expr, $end:expr) => {
        ii(
            LedgerChunkOffset::from($start),
            LedgerChunkOffset::from($end),
        )
    };
}
#[macro_export]
macro_rules! ledger_chunk_offset_ie {
    ($start:expr, $end:expr) => {
        $crate::storage::ie(
            LedgerChunkOffset::from($start),
            LedgerChunkOffset::from($end),
        )
    };
}

/// Ledger Relative chunk interval/ranges
#[derive(Debug, Copy, Clone)]
pub struct LedgerChunkRange(pub Interval<LedgerChunkOffset>);

impl Deref for LedgerChunkRange {
    type Target = Interval<LedgerChunkOffset>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl From<Interval<LedgerChunkOffset>> for LedgerChunkRange {
    fn from(interval: Interval<LedgerChunkOffset>) -> Self {
        Self(interval)
    }
}

/// Add impl `Into<Interval<u64>>` for owned conversion
impl From<LedgerChunkRange> for Interval<LedgerChunkOffset> {
    fn from(range: LedgerChunkRange) -> Self {
        range.0
    }
}

// Add Deref implementation to convert to Interval<u64>
impl AsRef<Interval<LedgerChunkOffset>> for LedgerChunkRange {
    fn as_ref(&self) -> &Interval<LedgerChunkOffset> {
        &self.0
    }
}

impl InclusiveInterval<LedgerChunkOffset> for LedgerChunkRange {
    fn start(&self) -> LedgerChunkOffset {
        self.0.start()
    }

    fn end(&self) -> LedgerChunkOffset {
        self.0.end()
    }
}

#[cfg(test)]
mod tests {
    use nodit::interval::ii;

    use super::*;

    #[test]
    // test macro ledger_chunk_offset_ie
    fn ledger_chunk_offset_ie_builds_inclusive_exclusive_range() {
        let interval: Interval<LedgerChunkOffset> = ledger_chunk_offset_ie!(0_u64, 10_u64);
        let expected = ie(
            LedgerChunkOffset::from(0_u64),
            LedgerChunkOffset::from(10_u64),
        );
        assert_eq!(interval, expected);
        assert!(interval.contains_point(LedgerChunkOffset::from(0_u64)));
        assert!(!interval.contains_point(LedgerChunkOffset::from(10_u64)));
    }

    #[test]
    // test macro ledger_chunk_offset_ii
    fn ledger_chunk_offset_ii_builds_inclusive_inclusive_range() {
        let interval: Interval<LedgerChunkOffset> = ledger_chunk_offset_ii!(0_u64, 10_u64);
        let expected = ii(
            LedgerChunkOffset::from(0_u64),
            LedgerChunkOffset::from(10_u64),
        );
        assert_eq!(interval, expected);
        assert!(interval.contains_point(LedgerChunkOffset::from(0_u64)));
        assert!(interval.contains_point(LedgerChunkOffset::from(10_u64)));
    }
}
