use std::{
    fmt,
    ops::{Add, AddAssign, Deref, DerefMut, Rem},
    path::PathBuf,
};

use crate::{ConsensusConfig, RelativeChunkOffset};
use derive_more::{Add, Div, From, Into, Mul, Sub};
use irys_macros_compact::IrysCompact;
pub use nodit::{
    DiscreteFinite, InclusiveInterval, Interval,
    interval::{ie, ii},
};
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
    IrysCompact,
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
    fn min_value() -> Self {
        Self(0)
    }
    fn max_value() -> Self {
        Self(u32::MAX)
    }
    fn up(&self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
    fn down(&self) -> Option<Self> {
        self.0.checked_sub(1).map(Self)
    }
}
impl PartitionChunkOffset {
    pub fn from_be_bytes(bytes: [u8; 4]) -> Self {
        Self(u32::from_be_bytes(bytes))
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
    fn start(&self) -> &PartitionChunkOffset {
        self.0.start()
    }
    fn end(&self) -> &PartitionChunkOffset {
        self.0.end()
    }
}
impl InclusiveInterval<u32> for PartitionChunkRange {
    fn start(&self) -> &u32 {
        &self.0.start().0 // Extracts u32 from PartitionChunkOffset
    }

    fn end(&self) -> &u32 {
        &self.0.end().0 // Extracts u32 from PartitionChunkOffset
    }
}
impl From<Interval<u32>> for PartitionChunkRange {
    fn from(interval: Interval<u32>) -> Self {
        Self(partition_chunk_offset_ii!(
            *interval.start(),
            *interval.end()
        ))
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
    IrysCompact,
)]
pub struct LedgerChunkOffset(u64);

impl DiscreteFinite for LedgerChunkOffset {
    fn min_value() -> Self {
        Self(0)
    }
    fn max_value() -> Self {
        Self(u64::MAX)
    }
    fn up(&self) -> Option<Self> {
        self.0.checked_add(1).map(Self)
    }
    fn down(&self) -> Option<Self> {
        self.0.checked_sub(1).map(Self)
    }
}
impl Deref for LedgerChunkOffset {
    type Target = u64;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
impl LedgerChunkOffset {
    pub fn from_be_bytes(bytes: [u8; 8]) -> Self {
        Self(u64::from_be_bytes(bytes))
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
    fn start(&self) -> &LedgerChunkOffset {
        self.0.start()
    }

    fn end(&self) -> &LedgerChunkOffset {
        self.0.end()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
/// Storage provider config
pub struct PartitionStorageProviderConfig {
    /// vec of intervals to storage module configurations
    pub sm_paths_offsets: Vec<(Interval<u32>, StorageModuleConfig)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]

pub struct StorageModuleConfig {
    pub directory_path: PathBuf,
    pub size_bytes: u64,
}

impl StorageModuleConfig {
    pub fn new(config: &ConsensusConfig) -> Self {
        Self {
            directory_path: "/tmp".into(),
            size_bytes: 100 * config.chunk_size,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntervalState {
    // common fields:
    pub chunk_state: ChunkState,
}

impl IntervalState {
    pub fn new(chunk_state: ChunkState) -> Self {
        Self { chunk_state }
    }

    pub fn packed() -> Self {
        Self {
            chunk_state: ChunkState::Packed,
        }
    }
}

// wrapper struct so we can "contain" the custom Eq impl that works off the state enum
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct IntervalStateWrapped {
    pub inner: IntervalState,
}

impl Deref for IntervalStateWrapped {
    type Target = IntervalState;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for IntervalStateWrapped {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl IntervalStateWrapped {
    pub fn new(state: IntervalState) -> Self {
        Self { inner: state }
    }
}

impl PartialEq for IntervalStateWrapped {
    fn eq(&self, other: &Self) -> bool {
        // compare the state enum variant, not inner state
        std::mem::discriminant(&self.inner.chunk_state)
            == std::mem::discriminant(&other.inner.chunk_state)
    }
}

impl Eq for IntervalStateWrapped {}

#[derive(Clone, Debug, Copy, Serialize, Deserialize)]
pub enum ChunkState {
    Unpacked,
    Packed,
    Data,
    Writing,
}

/// Splits an interval into n equal-sized intervals
///
/// # Arguments
/// * `interval` - The interval to split
/// * `step` - Number of elements in each chunk
///
/// # Returns
/// * `Result<Vec<Interval>, IntervalSplitError>` - Vector of split chunks
///
/// # Examples
/// ```
/// use nodit::interval::ii;
/// use irys_types::storage::{PartitionChunkRange, PartitionChunkOffset, split_interval};
/// let interval = PartitionChunkRange(ii(PartitionChunkOffset::from(0), PartitionChunkOffset::from(4)));
/// let splits = split_interval(&interval, 3).unwrap();
/// assert_eq!(splits.len(), 2);
/// assert_eq!(splits[0], PartitionChunkRange(ii(PartitionChunkOffset::from(0), PartitionChunkOffset::from(2))));
/// assert_eq!(splits[1], PartitionChunkRange(ii(PartitionChunkOffset::from(3), PartitionChunkOffset::from(4))));
/// ```
pub fn split_interval(
    interval: &PartitionChunkRange,
    step: u32,
) -> eyre::Result<Vec<PartitionChunkRange>> {
    if step == 0 {
        return Err(eyre::eyre!("Invalid zero step for split interval"));
    }

    let start = *interval.start();
    let end = *interval.end();

    if start > end {
        return Err(eyre::eyre!("Invalid interval bounds: [{}, {}]", start, end));
    } else if start == end {
        return Ok(vec![PartitionChunkRange(ii(start, end))]);
    }

    let n = if (end - start + 1) % step == PartitionChunkOffset(0) {
        ((end - start + 1) / step).try_into().unwrap()
    } else {
        ((end - start + 1) / step + 1).try_into().unwrap()
    };

    let mut intervals = Vec::with_capacity(n);

    for i in 0..n {
        let interval_start = start + i as u32 * step;
        let interval_end = if i == n - 1 {
            end + 1 // exclusive end, last chunk may not be full
        } else {
            start + (i as u32 + 1) * step
        };

        intervals.push(PartitionChunkRange(ie(interval_start, interval_end)));
    }
    Ok(intervals)
}

#[cfg(test)]
mod tests {
    use nodit::interval::ii;

    use super::*;

    #[test]
    fn test_split_interval() {
        // interval with just one element
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(3, 3));
        let splits = split_interval(&interval, 3).unwrap();
        assert_eq!(splits.len(), 1);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(3, 3))
        );

        // even interval
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(0, 3));
        let splits = split_interval(&interval, 3).unwrap();
        assert_eq!(splits.len(), 2);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(0, 2))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(3, 3))
        );

        // odd interval
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(0, 4));
        let splits = split_interval(&interval, 1).unwrap();
        assert_eq!(splits.len(), 5);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(0, 0))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(1, 1))
        );
        assert_eq!(
            splits[2],
            PartitionChunkRange(partition_chunk_offset_ii!(2, 2))
        );
        assert_eq!(
            splits[3],
            PartitionChunkRange(partition_chunk_offset_ii!(3, 3))
        );
        assert_eq!(
            splits[4],
            PartitionChunkRange(partition_chunk_offset_ii!(4, 4))
        );

        // odd interval, with step size bigger than it
        let interval = PartitionChunkRange(partition_chunk_offset_ie!(0, 4));
        let splits = split_interval(&interval, 8).unwrap();
        assert_eq!(splits.len(), 1);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ie!(0, 4))
        );

        // zero step error
        let interval = PartitionChunkRange(partition_chunk_offset_ie!(0, 4));
        let splits = split_interval(&interval, 0);
        assert!(splits.is_err());

        // even interval not starting in zero, all complete splits
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(2, 7));
        let splits = split_interval(&interval, 3).unwrap();
        assert_eq!(splits.len(), 2);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(2, 4))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(5, 7))
        );

        // odd interval not starting in zero, not all complete splits
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(3, 6));
        let splits = split_interval(&interval, 1).unwrap();
        assert_eq!(splits.len(), 4);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(3, 3))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(4, 4))
        );
        assert_eq!(
            splits[2],
            PartitionChunkRange(partition_chunk_offset_ii!(5, 5))
        );
        assert_eq!(
            splits[3],
            PartitionChunkRange(partition_chunk_offset_ii!(6, 6))
        );

        // odd interval not starting in zero not all complete
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(5, 8));
        let splits = split_interval(&interval, 3).unwrap();
        assert_eq!(splits.len(), 2);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(5, 7))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(8, 8))
        );

        // even interval not starting in zero, odd intervals, not all complete splits
        let interval = PartitionChunkRange(partition_chunk_offset_ii!(3, 7));
        let splits = split_interval(&interval, 2).unwrap();
        assert_eq!(splits.len(), 3);
        assert_eq!(
            splits[0],
            PartitionChunkRange(partition_chunk_offset_ii!(3, 4))
        );
        assert_eq!(
            splits[1],
            PartitionChunkRange(partition_chunk_offset_ii!(5, 6))
        );
        assert_eq!(
            splits[2],
            PartitionChunkRange(partition_chunk_offset_ii!(7, 7))
        );
    }

    #[test]
    // test macro ledger_chunk_offset_ie
    fn ledger_chunk_offset_ie_builds_inclusive_exclusive_range() {
        let interval: Interval<LedgerChunkOffset> = ledger_chunk_offset_ie!(0_u64, 10_u64);
        let expected = ie(
            LedgerChunkOffset::from(0_u64),
            LedgerChunkOffset::from(10_u64),
        );
        assert_eq!(interval, expected);
        assert!(interval.contains_point(&LedgerChunkOffset::from(0_u64)));
        assert!(!interval.contains_point(&LedgerChunkOffset::from(10_u64)));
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
        assert!(interval.contains_point(&LedgerChunkOffset::from(0_u64)));
        assert!(interval.contains_point(&LedgerChunkOffset::from(10_u64)));
    }
}
