//! RocksDB submodule index.
//!
//! One database, one column family per table. `update` holds the write mutex
//! and commits a `WriteBatch` only when the closure returns `Ok`. Reads in
//! that closure see the overlay. `view` uses a snapshot and does not take
//! the mutex.
//!
//! Gap scans walk placement intervals. With an overlay, key counts are not
//! O(1), so a heal scan reads the intervals that touch the window.
//!
//! Path values stay in SST blocks so LZ4 can share neighbouring proofs.
//! The `blobs` preset extracts values at or above [`BLOB_MIN_BYTES`].
//! Compaction inlines an old blob file. A trivial move does not.
//! rust-rocksdb 0.24 cannot clear `allow_fallocate`. WAL recycle,
//! `wal_bytes_per_sync`, `use_fsync`, and `max_total_wal_size` are the
//! durability knobs this binding exposes. Every open keeps SST readers
//! (`max_open_files=-1`): a finite cap drops table readers and reloads the
//! filter. Production shares one block cache, one write-buffer manager, and
//! the process Env pools. There is no separate blob cache for new values.
//! A bench preset can keep a private cache.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eyre::WrapErr as _;
use irys_types::{
    ChunkDataPath, ChunkPathHash, DataCommitment, DataRoot, DatabaseConfig, H256,
    PartitionChunkOffset, TxPathHash, data_tree::Geometry,
};
use reth_db::table::{Decode as _, Encode};
use rocksdb::{
    BlockBasedIndexType, BlockBasedOptions, DB, DBCompactionStyle, DBCompressionType, Direction,
    IteratorMode, Options, ReadOptions, WriteBatch, WriteOptions,
};

use super::group::{EnableStep, EngineLifetime, GroupCommit};
use super::interval::{IntervalRow, coalesce_inclusive_spans, combine_hashes, coverage_gaps};
use super::packing::{PackingRecord, packing_params_valid_for_module};
use super::records::{self, ChunkIntervalRow, ChunkIntervalType};
use super::tables::{
    CHUNK_META_BY_OFFSET_CF, ChunkPathHashes, DataRootInfo, DataRootInfos, OffsetMeta,
    PackedOffsetRow, Placement, SUBMODULE_SCHEMA_ROCKS_ROW, SUBMODULE_SCHEMA_ROCKS_V1,
    TxLeafBinding, unrecognised_rocks_layout,
};
use crate::metadata::MetadataKey;

/// Rows removed from the offset-meta presence family.
///
/// A presence row says the bytes at that offset are durable data. Tx-path
/// intervals, data-root rows, and metadata rows are not presence.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PresenceReconcile {
    pub path_hash_rows: u64,
    pub data_path_rows: u64,
}

impl PresenceReconcile {
    pub fn rows_removed(self) -> u64 {
        self.path_hash_rows.saturating_add(self.data_path_rows)
    }
}

/// User-data block size. Uncompressed. Reads of the offset index pull this much.
const BLOCK_BYTES: usize = 64 * 1024;
/// Private block cache for an open that opts out of [`RocksResources`].
/// Production baseline does not use this size. Inline path blocks use this
/// cache on that open. It is not a separate blob-cache budget.
pub const BLOCK_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Uncompressed size at or above which the `blobs` preset writes a path
/// value to a blob file. Baseline stores that value in the SST.
pub const BLOB_MIN_BYTES: u64 = 2048;
/// Blob GC cutoff when new blob files are off. 1.0 marks every existing
/// blob file old, so a rewrite inlines it. A trivial move does not.
const LEGACY_BLOB_GC_AGE_CUTOFF: f64 = 1.0;
/// Per-database background-job cap. The process Env pools are separate.
/// The bench can select another preset.
const BACKGROUND_JOBS: i32 = 2;
/// Refill period for an optional flush and compaction rate limiter.
const RATE_LIMIT_REFILL_PERIOD_US: i64 = 100_000;
/// Fairness of that limiter. Matches the binding's example.
const RATE_LIMIT_FAIRNESS: i32 = 10;
/// Leveled SST target. Compaction output preallocation uses this as a cap.
const TARGET_FILE_BYTES: u64 = 256 * 1024 * 1024;
/// Live WAL cap for the rotate presets. Small enough that a bench step
/// switches logs and then runs on reused files. Each switch flushes every
/// family that still holds data in the old log.
#[cfg(any(test, feature = "bench"))]
const WAL_ROTATE_BYTES: u64 = 1024 * 1024;
/// Live SST files on one column family that start a whole-range compact
/// in `fdatasync-wal-rotate-compact`. Baseline keeps `0` (the hook off).
#[cfg(any(test, feature = "bench"))]
const SMALL_FILE_COMPACT_THRESHOLD: usize = 64;
/// How often the compact thread rechecks live SST counts.
const SMALL_FILE_COMPACT_POLL: Duration = Duration::from_millis(100);
/// Levels counted by `rocksdb.num-files-at-level<N>` (RocksDB default).
const SST_LEVELS: usize = 7;
const SCHEMA_FILE: &str = "SCHEMA";

/// Live files in one column family after a bench settle.
#[cfg(any(test, feature = "bench"))]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ColumnFileUsage {
    pub name: String,
    pub sst_files: u64,
    pub sst_bytes: u64,
    pub blob_files: u64,
    pub blob_bytes: u64,
}

/// One RocksDB open. Production uses [`RocksTuning::baseline`].
///
/// Each other preset changes one field, except `full-filters`,
/// `fdatasync-wal-rotate`, and `fdatasync-wal-rotate-compact`.
/// `share_resources` selects the process cache and is not one of those
/// fields. Options are fixed at open. An existing SST keeps its filter
/// until compaction rewrites it. A family with no filter policy skips a
/// stored filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RocksTuning {
    pub name: &'static str,
    pub block_bytes: usize,
    pub block_cache_bytes: usize,
    /// `2^bits` block-cache shards. `-1` caps at 64 shards. `0` is one shard.
    /// A filter block must fit in one shard or RocksDB inserts it and drops it.
    pub cache_shard_bits: i32,
    /// `true` is LZ4 on SST blocks and, when blob files are on, on blob files.
    /// `false` stores both uncompressed.
    pub compress: bool,
    /// Blob files for new path values at or above [`BLOB_MIN_BYTES`].
    /// `false` keeps them in the SST. An existing blob file is still read,
    /// and compaction inlines it.
    pub blobs: bool,
    /// Direct I/O for flush and compaction. Reads stay buffered.
    pub direct_io: bool,
    pub background_jobs: i32,
    pub target_file_bytes: u64,
    /// Universal compaction. `false` is leveled compaction.
    pub universal: bool,
    /// Partitioned filters and a two-level index. `false` is one full filter
    /// per SST, which does not fit in one shard of the 64 MiB cache.
    pub partition_filters: bool,
    /// Retired WAL files to overwrite. Baseline is 4. `0` allocates a new file.
    ///
    /// A `disableWAL` write is rejected while this count is non-zero.
    /// The converting open sets it to 0. `WAL_ttl_seconds` or
    /// `WAL_size_limit_MB` would also force it to 0. Recovery stays
    /// `kPointInTimeRecovery`, which keeps a non-zero count.
    pub recycle_log_file_num: usize,
    /// `true` uses `fsync` for the WAL, MANIFEST, SST, and blob files.
    /// `false` uses `fdatasync`. RocksDB treats them as equally durable.
    /// Directory sync uses `FsyncWithDirOptions` and ignores this flag.
    /// Baseline is `true`.
    pub use_fsync: bool,
    /// Live WAL bytes that force a memtable switch and a flush.
    /// `0` lets RocksDB pick about 4 GiB, so a bench step never rotates.
    /// RocksDB applies a non-zero cap only when there is more than one
    /// column family. The switch flushes every family that still references
    /// the oldest log.
    pub max_total_wal_size: u64,
    /// Live SST files that start one `compact_range` with bottommost force.
    /// `0` leaves the hook off. The call runs off the write lock, one at a time.
    pub small_file_compact_threshold: usize,
    /// `true`: 10-bit bloom on every family. `false`: only families whose
    /// point or prefix lookups can miss. `DataRootPlacements` and
    /// `ChunkOffsetsByContentHash` always use a 32-byte prefix bloom. A
    /// whole-key bloom cannot answer those seeks.
    /// Does not change `partition_filters`.
    pub bloom_all_families: bool,
    /// Bloom on `ChunkMetaByOffset`. A proof write reads the stored row first,
    /// and a new offset misses. Off by default: a full-partition measurement
    /// did not change proof-write time. The `datapath-bloom` preset turns it on.
    pub data_path_bloom: bool,
    /// Process-wide cache, write buffer, and Env pools. `false` builds a
    /// private cache of `block_cache_bytes` and skips the write-buffer manager.
    /// Preset diffs do not count this flag.
    pub share_resources: bool,
}

impl RocksTuning {
    pub const fn baseline() -> Self {
        Self {
            name: "baseline",
            block_bytes: BLOCK_BYTES,
            block_cache_bytes: BLOCK_CACHE_BYTES,
            cache_shard_bits: -1,
            compress: true,
            blobs: false,
            direct_io: false,
            background_jobs: BACKGROUND_JOBS,
            target_file_bytes: TARGET_FILE_BYTES,
            universal: false,
            partition_filters: true,
            recycle_log_file_num: 4,
            use_fsync: true,
            max_total_wal_size: 0,
            small_file_compact_threshold: 0,
            bloom_all_families: false,
            data_path_bloom: false,
            share_resources: true,
        }
    }

    /// Named opens. `baseline` matches [`Self::baseline`].
    #[cfg(any(test, feature = "bench"))]
    pub const fn presets() -> [Self; 16] {
        let base = Self::baseline();
        [
            base,
            Self {
                name: "block-16k",
                block_bytes: 16 * 1024,
                ..base
            },
            Self {
                name: "block-256k",
                block_bytes: 256 * 1024,
                ..base
            },
            Self {
                name: "cache-1g",
                block_cache_bytes: 1024 * 1024 * 1024,
                share_resources: false,
                ..base
            },
            Self {
                name: "blobs",
                blobs: true,
                ..base
            },
            Self {
                name: "no-compress",
                compress: false,
                ..base
            },
            Self {
                name: "direct-io",
                direct_io: true,
                ..base
            },
            Self {
                name: "universal",
                universal: true,
                ..base
            },
            // One full filter. One shard so the filter can use the whole
            // cache. 64 shards would turn 128 MiB into 2 MiB shards and
            // drop the block on insert.
            Self {
                name: "full-filters",
                partition_filters: false,
                block_cache_bytes: 128 * 1024 * 1024,
                cache_shard_bits: 0,
                share_resources: false,
                ..base
            },
            // RocksDB 10.4 does not scale this count with buffers or families.
            Self {
                name: "no-wal-recycle",
                recycle_log_file_num: 0,
                ..base
            },
            Self {
                name: "fdatasync-wal",
                use_fsync: false,
                ..base
            },
            // A full log switches, and the next log reuses that file.
            Self {
                name: "fdatasync-wal-rotate",
                use_fsync: false,
                max_total_wal_size: WAL_ROTATE_BYTES,
                ..base
            },
            // Same cap with baseline `fsync`, so a run can separate the two.
            Self {
                name: "fsync-wal-rotate",
                max_total_wal_size: WAL_ROTATE_BYTES,
                ..base
            },
            // Rotate plus a count-triggered CompactRange. WAL switches flush
            // tiny memtables. Offset keys do not overlap, so those files
            // trivial-move to L6 and stay there. Force-rewriting the bottom
            // level merges them once a family has more than 64 live SSTs.
            Self {
                name: "fdatasync-wal-rotate-compact",
                use_fsync: false,
                max_total_wal_size: WAL_ROTATE_BYTES,
                small_file_compact_threshold: SMALL_FILE_COMPACT_THRESHOLD,
                ..base
            },
            Self {
                name: "all-blooms",
                bloom_all_families: true,
                ..base
            },
            Self {
                name: "datapath-bloom",
                data_path_bloom: true,
                ..base
            },
        ]
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn preset(name: &str) -> eyre::Result<Self> {
        Self::presets()
            .into_iter()
            .find(|preset| preset.name == name)
            .ok_or_else(|| eyre::eyre!("unknown rocks preset {name}; use {}", Self::preset_names()))
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn preset_names() -> String {
        Self::presets()
            .iter()
            .map(|preset| preset.name)
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Replace the cache after a preset is chosen. The name stays.
    ///
    /// The replacement is private. The process cache would ignore `bytes`.
    #[cfg(any(test, feature = "bench"))]
    pub fn with_block_cache(mut self, bytes: usize) -> Self {
        self.block_cache_bytes = bytes;
        self.share_resources = false;
        self
    }

    /// Replace the small-file compact threshold after a preset is chosen.
    /// `0` leaves the hook off. The name stays.
    #[cfg(any(test, feature = "bench"))]
    pub fn with_small_file_compact_threshold(mut self, threshold: usize) -> Self {
        self.small_file_compact_threshold = threshold;
        self
    }

    #[cfg(any(test, feature = "bench"))]
    pub fn describe(self) -> String {
        let compression = if self.compress { "lz4" } else { "none" };
        let blob = if self.blobs {
            format!("on blob_min_bytes={BLOB_MIN_BYTES}")
        } else {
            "off".to_string()
        };
        let direct_io = if self.direct_io { "on" } else { "off" };
        let compaction = if self.universal { "universal" } else { "level" };
        let filters = if self.partition_filters {
            "partitioned"
        } else {
            "full"
        };
        let blooms = if self.bloom_all_families {
            "all"
        } else if self.data_path_bloom {
            "miss+datapath"
        } else {
            "miss"
        };
        let shared = if self.share_resources { "on" } else { "off" };
        format!(
            "rocks={} recycle_log_file_num={} use_fsync={} max_total_wal_size={} small_file_compact_threshold={} compression={compression} block_bytes={} blob={blob} direct_io={direct_io} compaction={compaction} filters={filters} blooms={blooms} jobs={} target_file_bytes={} block_cache_bytes={} cache_shard_bits={} shared_resources={shared}",
            self.name,
            self.recycle_log_file_num,
            self.use_fsync,
            self.max_total_wal_size,
            self.small_file_compact_threshold,
            self.block_bytes,
            self.background_jobs,
            self.target_file_bytes,
            self.block_cache_bytes,
            self.cache_shard_bits,
        )
    }

    /// Table knobs only. The name and `share_resources` are not knobs.
    /// `share_resources` selects the process cache. It does not change an SST.
    #[cfg(test)]
    fn knob_diffs(self, other: Self) -> usize {
        usize::from(self.block_bytes != other.block_bytes)
            + usize::from(self.block_cache_bytes != other.block_cache_bytes)
            + usize::from(self.cache_shard_bits != other.cache_shard_bits)
            + usize::from(self.compress != other.compress)
            + usize::from(self.blobs != other.blobs)
            + usize::from(self.direct_io != other.direct_io)
            + usize::from(self.background_jobs != other.background_jobs)
            + usize::from(self.target_file_bytes != other.target_file_bytes)
            + usize::from(self.universal != other.universal)
            + usize::from(self.partition_filters != other.partition_filters)
            + usize::from(self.recycle_log_file_num != other.recycle_log_file_num)
            + usize::from(self.use_fsync != other.use_fsync)
            + usize::from(self.max_total_wal_size != other.max_total_wal_size)
            + usize::from(self.small_file_compact_threshold != other.small_file_compact_threshold)
            + usize::from(self.bloom_all_families != other.bloom_all_families)
            + usize::from(self.data_path_bloom != other.data_path_bloom)
    }
}

/// Sizes for the process-wide RocksDB cache, write buffer, and Env pools.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RocksResourceLimits {
    pub block_cache_bytes: u64,
    pub write_buffer_bytes: u64,
    pub flush_threads: u32,
    pub compaction_threads: u32,
    /// `0` does not install a rate limiter.
    pub rate_limit_bytes_per_sec: u64,
}

impl RocksResourceLimits {
    pub const fn production() -> Self {
        Self {
            block_cache_bytes: irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES,
            write_buffer_bytes: irys_types::DEFAULT_ROCKSDB_WRITE_BUFFER_BYTES,
            flush_threads: irys_types::DEFAULT_ROCKSDB_FLUSH_THREADS,
            compaction_threads: irys_types::DEFAULT_ROCKSDB_COMPACTION_THREADS,
            rate_limit_bytes_per_sec: irys_types::DEFAULT_ROCKSDB_RATE_LIMIT_BYTES_PER_SEC,
        }
    }

    pub fn from_database(config: &DatabaseConfig) -> eyre::Result<Self> {
        let limits = Self {
            block_cache_bytes: config.rocksdb_block_cache_bytes,
            write_buffer_bytes: config.rocksdb_write_buffer_bytes,
            flush_threads: config.rocksdb_flush_threads,
            compaction_threads: config.rocksdb_compaction_threads,
            rate_limit_bytes_per_sec: config.rocksdb_rate_limit_bytes_per_sec,
        };
        limits.check()?;
        Ok(limits)
    }

    fn check(self) -> eyre::Result<()> {
        eyre::ensure!(
            self.block_cache_bytes > 0,
            "rocksdb_block_cache_bytes must be greater than 0"
        );
        eyre::ensure!(
            self.write_buffer_bytes > 0,
            "rocksdb_write_buffer_bytes must be greater than 0"
        );
        eyre::ensure!(
            self.write_buffer_bytes <= self.block_cache_bytes,
            "rocksdb_write_buffer_bytes ({}) exceeds rocksdb_block_cache_bytes ({})",
            self.write_buffer_bytes,
            self.block_cache_bytes
        );
        eyre::ensure!(
            self.flush_threads >= 1,
            "rocksdb_flush_threads must be greater than 0"
        );
        eyre::ensure!(
            self.compaction_threads >= 1,
            "rocksdb_compaction_threads must be greater than 0"
        );
        usize::try_from(self.block_cache_bytes)
            .wrap_err("rocksdb_block_cache_bytes does not fit in usize")?;
        usize::try_from(self.write_buffer_bytes)
            .wrap_err("rocksdb_write_buffer_bytes does not fit in usize")?;
        i32::try_from(self.flush_threads).wrap_err("rocksdb_flush_threads does not fit in i32")?;
        i32::try_from(self.compaction_threads)
            .wrap_err("rocksdb_compaction_threads does not fit in i32")?;
        if self.rate_limit_bytes_per_sec > 0 {
            i64::try_from(self.rate_limit_bytes_per_sec)
                .wrap_err("rocksdb_rate_limit_bytes_per_sec does not fit in i64")?;
        }
        Ok(())
    }

    fn flush_pool(self) -> i32 {
        i32::try_from(self.flush_threads).expect("flush threads checked")
    }

    fn compaction_pool(self) -> i32 {
        i32::try_from(self.compaction_threads).expect("compaction threads checked")
    }
}

/// Shared block cache, write-buffer manager, and process Env. Pools only grow.
///
/// The manager charges memtables to the cache and does not stall writers: a
/// stall waits for every writer that shares it. Each family keeps about 1 MiB
/// of arena that a flush replaces, so a stall cannot reclaim that floor.
/// Forty databases and seven families are about 280 MiB of the 512 MiB budget.
/// Path bytes sit in that arena until flush whether blob files are on.
pub struct RocksResources {
    limits: RocksResourceLimits,
    cache: rocksdb::Cache,
    write_buffer: rocksdb::WriteBufferManager,
    env: rocksdb::Env,
}

impl RocksResources {
    pub fn new(limits: RocksResourceLimits) -> eyre::Result<Arc<Self>> {
        limits.check()?;
        let cache_bytes = usize::try_from(limits.block_cache_bytes)
            .wrap_err("rocksdb_block_cache_bytes does not fit in usize")?;
        let mut cache_opts = rocksdb::LruCacheOptions::default();
        cache_opts.set_capacity(cache_bytes);
        // `-1` caps at 64 shards. 1 GiB is then 16 MiB per shard, which holds
        // a partitioned filter block. One shard would serialize every lookup.
        cache_opts.set_num_shard_bits(-1);
        let cache = rocksdb::Cache::new_lru_cache_opts(&cache_opts);
        let write_bytes = usize::try_from(limits.write_buffer_bytes)
            .wrap_err("rocksdb_write_buffer_bytes does not fit in usize")?;
        let write_buffer = rocksdb::WriteBufferManager::new_write_buffer_manager_with_cache(
            write_bytes,
            false,
            cache.clone(),
        );
        let env = rocksdb::Env::new().wrap_err("open the default rocksdb env")?;
        raise_default_env_threads(&env, limits.flush_pool(), limits.compaction_pool());
        Ok(Arc::new(Self {
            limits,
            cache,
            write_buffer,
            env,
        }))
    }

    pub fn limits(&self) -> RocksResourceLimits {
        self.limits
    }

    pub fn block_cache_usage(&self) -> u64 {
        u64::try_from(self.cache.get_usage()).unwrap_or(u64::MAX)
    }

    pub fn block_cache_pinned_usage(&self) -> u64 {
        u64::try_from(self.cache.get_pinned_usage()).unwrap_or(u64::MAX)
    }

    pub fn block_cache_capacity(&self) -> u64 {
        self.limits.block_cache_bytes
    }

    pub fn write_buffer_usage(&self) -> u64 {
        u64::try_from(self.write_buffer.get_usage()).unwrap_or(u64::MAX)
    }

    pub fn write_buffer_capacity(&self) -> u64 {
        u64::try_from(self.write_buffer.get_buffer_size()).unwrap_or(u64::MAX)
    }
}

/// First successful install wins. A later call with different sizes keeps
/// that set and logs the mismatch. Thread pools still only grow.
static PROCESS_ROCKS_RESOURCES: OnceLock<Arc<RocksResources>> = OnceLock::new();
/// Highest flush and compaction pool sizes this process has requested.
/// `SetBackgroundThreads` can shrink a pool. A later open must not do that.
static ENV_THREAD_POOLS: Mutex<(i32, i32)> = Mutex::new((0, 0));

/// Install the process set from node config. The first call creates it.
/// Later calls keep the first cache and write buffer.
pub fn install_process_rocks_resources(config: &DatabaseConfig) -> eyre::Result<()> {
    let limits = RocksResourceLimits::from_database(config)?;
    if let Some(existing) = PROCESS_ROCKS_RESOURCES.get() {
        note_existing_resources(existing, limits);
        return Ok(());
    }
    let created = RocksResources::new(limits)?;
    match PROCESS_ROCKS_RESOURCES.set(created) {
        Ok(()) => Ok(()),
        Err(loser) => {
            if let Some(existing) = PROCESS_ROCKS_RESOURCES.get() {
                note_existing_resources(existing, loser.limits);
            }
            Ok(())
        }
    }
}

fn note_existing_resources(existing: &RocksResources, requested: RocksResourceLimits) {
    if existing.limits != requested {
        tracing::warn!(
            installed_block_cache_bytes = existing.limits.block_cache_bytes,
            requested_block_cache_bytes = requested.block_cache_bytes,
            installed_write_buffer_bytes = existing.limits.write_buffer_bytes,
            requested_write_buffer_bytes = requested.write_buffer_bytes,
            "rocksdb process resources already installed; keeping the first set"
        );
    }
    raise_default_env_threads(
        &existing.env,
        requested.flush_pool(),
        requested.compaction_pool(),
    );
}

fn process_rocks_resources() -> eyre::Result<Arc<RocksResources>> {
    if let Some(existing) = PROCESS_ROCKS_RESOURCES.get() {
        return Ok(Arc::clone(existing));
    }
    let created = RocksResources::new(RocksResourceLimits::production())?;
    Ok(Arc::clone(PROCESS_ROCKS_RESOURCES.get_or_init(|| created)))
}

fn raise_default_env_threads(env: &rocksdb::Env, flush: i32, compaction: i32) {
    let mut guard = ENV_THREAD_POOLS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Clone so the setters can take `&mut`. Both wrappers point at the
    // process default Env. The bottom pool stays at zero.
    let mut env = env.clone();
    if flush > guard.0 {
        env.set_high_priority_background_threads(flush);
        guard.0 = flush;
    }
    if compaction > guard.1 {
        env.set_background_threads(compaction);
        guard.1 = compaction;
    }
}

const CF_COUNT: usize = 6;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cf {
    /// Offset row in `ChunkMetaByOffset`. The value is the versioned proof
    /// and checksum.
    OffsetMeta,
    DataRoots,
    /// Retired pending body migration queue (`PendingBodyMigrations`).
    /// `DataSyncService` is the sole `Entropy -> Data` owner, so nothing
    /// writes or reads this family. It is still opened so existing RocksDB v1
    /// directories keep their layout and open cleanly; writable open clears
    /// any pre-upgrade stale rows.
    Pending,
    Interval,
    /// Metadata key namespace:
    /// - 4-byte little-endian `MetadataKey` values (`1..=8`)
    /// - Reserved prefix `b'I'` (`0x49`): 5-byte `[b'I', start_u32_be]`
    ///   chunk-type interval rows, upper-bounded by `*b"J"` (`0x4A`).
    Metadata,
    /// Retired content-hash index: content_hash (32 bytes) ‖ partition
    /// offset (u32 big-endian), empty value. A data chunk proof holds no
    /// content hash, so nothing writes or reads this family. It is still
    /// opened with its prefix options, so an existing directory keeps its
    /// layout and opens.
    Content,
}

impl Cf {
    const ALL: [Self; CF_COUNT] = [
        Self::OffsetMeta,
        Self::DataRoots,
        Self::Pending,
        Self::Interval,
        Self::Metadata,
        Self::Content,
    ];

    fn index(self) -> usize {
        match self {
            Self::OffsetMeta => 0,
            Self::DataRoots => 1,
            Self::Pending => 2,
            Self::Interval => 3,
            Self::Metadata => 4,
            Self::Content => 5,
        }
    }

    /// On-disk family name. RocksDB v1 has one name per family.
    fn name(self) -> &'static str {
        match self {
            Self::Interval => "PlacementIntervals",
            Self::DataRoots => "DataRootPlacements",
            Self::Pending => "PendingBodyMigrations",
            Self::OffsetMeta => CHUNK_META_BY_OFFSET_CF,
            Self::Metadata => "Metadata",
            Self::Content => "ChunkOffsetsByContentHash",
        }
    }

    /// Offset rows may still live in a blob file from an earlier open.
    /// Baseline stores new values inline and garbage-collects that file.
    /// The `blobs` preset still writes one.
    fn uses_blobs(self) -> bool {
        matches!(self, Self::OffsetMeta)
    }

    /// A bloom can reject a miss. `bloom_all_families` forces one elsewhere.
    /// Data-commitment and content reads always use a 32-byte prefix bloom.
    fn uses_bloom(self, tuning: &RocksTuning) -> bool {
        matches!(self, Self::DataRoots | Self::Content)
            || tuning.bloom_all_families
            || (tuning.data_path_bloom && matches!(self, Self::OffsetMeta))
    }
}

/// Count-triggered whole-range compact. One thread per database.
///
/// `compact_range_cf` runs on RocksDB's pool. This thread waits. The write
/// mutex stays free. `threshold == 0` skips the thread.
struct SmallFileCompactor {
    state: Arc<CompactState>,
    join: Mutex<Option<JoinHandle<()>>>,
}

struct CompactState {
    stop: AtomicBool,
    wake: Condvar,
    wait: Mutex<()>,
    compactions: AtomicU64,
    files_before: AtomicU64,
    files_after: AtomicU64,
}

impl CompactState {
    fn new() -> Self {
        Self {
            stop: AtomicBool::new(false),
            wake: Condvar::new(),
            wait: Mutex::new(()),
            compactions: AtomicU64::new(0),
            files_before: AtomicU64::new(0),
            files_after: AtomicU64::new(0),
        }
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.compactions.load(Ordering::Relaxed),
            self.files_before.load(Ordering::Relaxed),
            self.files_after.load(Ordering::Relaxed),
        )
    }
}

impl SmallFileCompactor {
    fn start(db: Arc<DB>, threshold: usize, submodule: String) -> eyre::Result<Arc<Self>> {
        let state = Arc::new(CompactState::new());
        let this = Arc::new(Self {
            state: Arc::clone(&state),
            join: Mutex::new(None),
        });
        if threshold == 0 {
            return Ok(this);
        }
        let join = std::thread::Builder::new()
            .name("irys-idx-compact".into())
            .spawn(move || run_small_file_compact(&state, &db, threshold, &submodule))
            .wrap_err("spawn submodule index small-file compact thread")?;
        {
            let mut slot = this
                .join
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot.replace(join);
        }
        Ok(this)
    }
}

impl Drop for SmallFileCompactor {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        self.state.wake.notify_all();
        let join = self
            .join
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(join) = join
            && join.join().is_err()
        {
            tracing::error!("submodule index small-file compact thread panicked");
        }
    }
}

fn run_small_file_compact(state: &CompactState, db: &DB, threshold: usize, submodule: &str) {
    loop {
        if state.stop.load(Ordering::Acquire) {
            return;
        }
        compact_small_files(state, db, threshold, submodule);
        if state.stop.load(Ordering::Acquire) {
            return;
        }
        let guard = state
            .wait
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.stop.load(Ordering::Acquire) {
            return;
        }
        let (_guard, _) = state
            .wake
            .wait_timeout(guard, SMALL_FILE_COMPACT_POLL)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

fn compact_small_files(state: &CompactState, db: &DB, threshold: usize, submodule: &str) {
    if threshold == 0 {
        return;
    }
    let limit = threshold as u64;
    for cf in families() {
        if state.stop.load(Ordering::Acquire) {
            return;
        }
        let Ok(handle) = cf_handle(db, cf) else {
            continue;
        };
        let before = live_sst_count(db, handle);
        if before <= limit {
            continue;
        }
        // Live SST bytes of this family before the rewrite. That is the
        // input the compact reads.
        let bytes = live_sst_bytes(db, handle);
        let started = Instant::now();
        let mut opts = rocksdb::CompactOptions::default();
        opts.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
        opts.set_exclusive_manual_compaction(false);
        db.compact_range_cf_opt(&handle, None::<&[u8]>, None::<&[u8]>, &opts);
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let after = live_sst_count(db, handle);
        state.compactions.fetch_add(1, Ordering::Relaxed);
        state.files_before.fetch_add(before, Ordering::Relaxed);
        state.files_after.fetch_add(after, Ordering::Relaxed);
        tracing::info!(
            submodule,
            cf = cf.name(),
            files_before = before,
            files_after = after,
            bytes,
            elapsed_ms,
            "small-file compact_range"
        );
    }
}

fn live_sst_count(db: &DB, handle: &rocksdb::ColumnFamily) -> u64 {
    let mut total = 0_u64;
    for level in 0..SST_LEVELS {
        if let Ok(Some(count)) =
            db.property_int_value_cf(handle, rocksdb::properties::num_files_at_level(level))
        {
            total = total.saturating_add(count);
        }
    }
    total
}

fn live_sst_bytes(db: &DB, handle: &rocksdb::ColumnFamily) -> u64 {
    read_cf_u64(db, handle, rocksdb::properties::LIVE_SST_FILES_SIZE).unwrap_or(0)
}

/// Directories this process has open.
///
/// `fcntl` on `LOCK` is per process, so it does not stop a second open here.
/// The live handle compacts and deletes SST files that the second open has
/// already seen in the manifest. The keys are the canonical path and, when
/// that directory already exists, its `(st_dev, st_ino)`. A symlink or a
/// later name of that directory is the same open. A path whose last component
/// does not exist yet has no inode, so only the path is recorded. A clone
/// shares both counts. `mem::forget` leaves them, so an abandoned handle
/// still blocks that inode.
struct OpenDirectories {
    paths: HashMap<PathBuf, usize>,
    inodes: HashMap<(u64, u64), usize>,
}

fn open_directories() -> &'static Mutex<OpenDirectories> {
    static HELD: OnceLock<Mutex<OpenDirectories>> = OnceLock::new();
    HELD.get_or_init(|| {
        Mutex::new(OpenDirectories {
            paths: HashMap::new(),
            inodes: HashMap::new(),
        })
    })
}

struct OpenClaim {
    path: PathBuf,
    /// `Some((st_dev, st_ino))` when the directory existed at claim time.
    inode: Option<(u64, u64)>,
}

impl Clone for OpenClaim {
    fn clone(&self) -> Self {
        let mut held = open_directories()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let path = self.path.clone();
        *held.paths.entry(path.clone()).or_insert(0) += 1;
        if let Some(inode) = self.inode {
            *held.inodes.entry(inode).or_insert(0) += 1;
        }
        Self {
            path,
            inode: self.inode,
        }
    }
}

impl Drop for OpenClaim {
    fn drop(&mut self) {
        let mut held = open_directories()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = held.paths.get_mut(&self.path) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                held.paths.remove(&self.path);
            }
        }
        let Some(inode) = self.inode else {
            return;
        };
        let Some(count) = held.inodes.get_mut(&inode) else {
            return;
        };
        *count = count.saturating_sub(1);
        if *count == 0 {
            held.inodes.remove(&inode);
        }
    }
}

fn claim_open_directory(path: &Path) -> eyre::Result<OpenClaim> {
    let key = open_directory_key(path)?;
    let mut held = open_directories()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Stat under the same lock as the insert. A symlink or a renamed
    // directory is this inode even when its canonical path differs.
    let inode = directory_inode(&key)?;
    let path_held = held.paths.get(&key).copied().unwrap_or(0) > 0;
    let inode_held = inode.is_some_and(|id| held.inodes.get(&id).copied().unwrap_or(0) > 0);
    if path_held || inode_held {
        eyre::bail!(
            "rocksdb directory {} is already open in this process. Close that handle before opening it again.",
            path.display()
        );
    }
    held.paths.insert(key.clone(), 1);
    if let Some(id) = inode {
        held.inodes.insert(id, 1);
    }
    Ok(OpenClaim { path: key, inode })
}

#[cfg(test)]
thread_local! {
    static CLAIM_DIRECTORY_STATS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Stats of the candidate directory. One claim stats that path once.
/// It does not stat the other directories this process has open.
#[cfg(test)]
fn claim_directory_stats() -> u64 {
    CLAIM_DIRECTORY_STATS.with(std::cell::Cell::get)
}

/// `(st_dev, st_ino)` when `path` is a directory. `None` when the last
/// component does not exist yet: the parent inode is not the new directory.
fn directory_inode(path: &Path) -> eyre::Result<Option<(u64, u64)>> {
    #[cfg(test)]
    CLAIM_DIRECTORY_STATS.with(|cell| cell.set(cell.get().saturating_add(1)));
    match fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some((meta.dev(), meta.ino()))),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).wrap_err("stat rocksdb directory"),
    }
}

fn open_directory_key(path: &Path) -> eyre::Result<PathBuf> {
    if path.exists() {
        return fs::canonicalize(path).wrap_err("canonicalize rocksdb directory");
    }
    let name = path
        .file_name()
        .ok_or_else(|| eyre::eyre!("rocksdb path has no directory name"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = fs::canonicalize(parent).wrap_err("canonicalize rocksdb parent")?;
    Ok(parent.join(name))
}

#[derive(Clone)]
pub struct RocksSubmoduleStore {
    /// Dropped first so the delay thread joins before `db` closes.
    lifetime: Arc<EngineLifetime>,
    /// Joins next so a CompactRange finishes before `db` closes.
    compact: Arc<SmallFileCompactor>,
    db: Arc<DB>,
    /// Dropped after `db`. The directory stays claimed until close finishes
    /// deleting SST files. A second open in this process is refused until then.
    _open_claim: OpenClaim,
    /// Process cache and write-buffer manager when this open uses them.
    /// Declared after `db` so the database closes before this `Arc` drops.
    resources: Option<Arc<RocksResources>>,
    write: Arc<Mutex<()>>,
    group: Arc<GroupCommit>,
    path: PathBuf,
    /// Statistics object from the `Options` that opened this DB.
    ///
    /// The DB copies that shared pointer. Ticker reads have to use this
    /// object. Production open keeps it. Dump and persist periods are zero:
    /// a periodic stats write would show up as disk writes during a read sample.
    stats: Option<Arc<Options>>,
    /// Submodule directory name. Metric label. Not an absolute path.
    submodule: String,
    /// Cached `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` bit from `FeatureFlags`.
    /// Set on open/commit and cleared in `clear_chunk_intervals_authority_for_test`
    /// so `set_chunk_interval_spans` avoids reading `FeatureFlags` on every batch.
    chunk_intervals_authoritative: Arc<AtomicBool>,
}

/// Background work visible around one bench read shape.
///
/// Compaction and flush counters do not need statistics. `no_file_opens` is
/// cumulative since open and is present only when the bench enabled tickers.
#[cfg(any(test, feature = "bench"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RocksBackground {
    pub compactions: u64,
    pub flushes: u64,
    pub compaction_pending: u64,
    pub flush_pending: u64,
    pub no_file_opens: Option<u64>,
}

impl std::fmt::Debug for RocksSubmoduleStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RocksSubmoduleStore")
            .field("path", &self.path)
            .finish()
    }
}

impl RocksSubmoduleStore {
    pub fn open(path: impl AsRef<Path>) -> eyre::Result<Self> {
        Self::open_inner(path, RocksTuning::baseline(), true, false, None)
    }

    /// Same open as [`Self::open`], with a private block cache.
    ///
    /// The bench uses this to repeat a read test at more than one cache size.
    /// The private cache opts out of the process set, so `block_cache_bytes`
    /// is the cache that opens. Production [`Self::open`] uses the shared set.
    #[cfg(any(test, feature = "bench"))]
    pub fn open_with_block_cache(
        path: impl AsRef<Path>,
        block_cache_bytes: usize,
    ) -> eyre::Result<Self> {
        Self::open_with(
            path,
            RocksTuning::baseline().with_block_cache(block_cache_bytes),
        )
    }

    /// Open with an explicit preset. [`Self::open`] stays on the baseline.
    #[cfg(any(test, feature = "bench"))]
    pub fn open_with(path: impl AsRef<Path>, tuning: RocksTuning) -> eyre::Result<Self> {
        Self::open_inner(path, tuning, false, false, None)
    }

    /// Bench open. Same table cache as [`Self::open`], and it skips the
    /// table-property scan during `DB::Open`.
    ///
    /// Histograms and timers stay off. An empty directory is RocksDB v1.
    pub fn open_with_stats(path: impl AsRef<Path>, tuning: RocksTuning) -> eyre::Result<Self> {
        Self::open_inner(path, tuning, true, true, None)
    }

    /// Bench open. Same cache and table scan as [`Self::open_with_stats`].
    ///
    /// An empty directory is RocksDB v1. A schema file that is not that
    /// marker is refused.
    #[cfg(any(test, feature = "bench"))]
    pub fn open_bench(path: impl AsRef<Path>, tuning: RocksTuning) -> eyre::Result<Self> {
        Self::open_inner(path, tuning, true, true, None)
    }

    /// Baseline open on an explicit resource set.
    ///
    /// The set wins over the process `OnceLock`. Tests use this to measure
    /// one cache without depending on whatever this process installed first.
    pub fn open_with_resources(
        path: impl AsRef<Path>,
        resources: Arc<RocksResources>,
    ) -> eyre::Result<Self> {
        Self::open_inner(path, RocksTuning::baseline(), true, false, Some(resources))
    }

    /// `true` when this database uses a shared cache and write-buffer manager.
    pub fn uses_shared_resources(&self) -> bool {
        self.resources.is_some()
    }

    /// SST and blob files per column family. Blob counts use live files when
    /// RocksDB lists them, and the blob-file properties otherwise.
    #[cfg(any(test, feature = "bench"))]
    pub fn column_file_usage(&self) -> eyre::Result<Vec<ColumnFileUsage>> {
        let mut by_name: BTreeMap<String, ColumnFileUsage> = BTreeMap::new();
        for file in self.db.live_files().wrap_err("list live files")? {
            let entry = by_name
                .entry(file.column_family_name.clone())
                .or_insert_with(|| ColumnFileUsage {
                    name: file.column_family_name.clone(),
                    sst_files: 0,
                    sst_bytes: 0,
                    blob_files: 0,
                    blob_bytes: 0,
                });
            let bytes = u64::try_from(file.size).unwrap_or(u64::MAX);
            if file.name.ends_with(".blob") {
                entry.blob_files = entry.blob_files.saturating_add(1);
                entry.blob_bytes = entry.blob_bytes.saturating_add(bytes);
            } else {
                entry.sst_files = entry.sst_files.saturating_add(1);
                entry.sst_bytes = entry.sst_bytes.saturating_add(bytes);
            }
        }
        let names = DB::list_cf(&Options::default(), &self.path).unwrap_or_default();
        for name in names {
            let Some(handle) = self.db.cf_handle(&name) else {
                continue;
            };
            let entry = by_name
                .entry(name.clone())
                .or_insert_with(|| ColumnFileUsage {
                    name: name.clone(),
                    sst_files: 0,
                    sst_bytes: 0,
                    blob_files: 0,
                    blob_bytes: 0,
                });
            if entry.blob_files == 0 {
                entry.blob_files = cf_property_u64(&self.db, handle, "rocksdb.num-blob-files");
                entry.blob_bytes =
                    cf_property_u64(&self.db, handle, "rocksdb.total-blob-file-size");
            }
        }
        Ok(by_name.into_values().collect())
    }

    /// Replace offset-family values with these bytes. No codec.
    ///
    /// RocksDB v1 writes `ChunkMetaByOffset`.
    ///
    /// The bench uses this to compare record layouts. Production writes go
    /// through [`RocksWrite::write_packed_offset_rows`]. The WAL stays
    /// on: this open recycles log files, and that option rejects
    /// `disableWAL`. The caller compacts before it reads SST sizes, so the
    /// WAL is not part of the measurement.
    #[cfg(any(test, feature = "bench"))]
    pub fn write_raw_data_paths(
        &self,
        rows: impl IntoIterator<Item = (PartitionChunkOffset, Vec<u8>)>,
    ) -> eyre::Result<()> {
        let _guard = self.lock_write();
        let handle = cf_handle(&self.db, Cf::OffsetMeta)?;
        let mut batch = WriteBatch::default();
        let mut pending = 0_u32;
        for (offset, value) in rows {
            batch.put_cf(&handle, encode_key(offset), value);
            pending += 1;
            if pending == 4_096 {
                self.db
                    .write_opt(std::mem::take(&mut batch), &write_opts(false, false))
                    .wrap_err("write raw offset rows")?;
                pending = 0;
            }
        }
        if pending > 0 {
            self.db
                .write_opt(batch, &write_opts(false, false))
                .wrap_err("write raw offset rows")?;
        }
        Ok(())
    }

    /// Flush and compact the offset family, rewriting the bottom level.
    #[cfg(any(test, feature = "bench"))]
    pub fn compact_data_paths(&self) -> eyre::Result<()> {
        let _guard = self.lock_write();
        let handle = cf_handle(&self.db, Cf::OffsetMeta)?;
        self.db
            .flush_cf(&handle)
            .wrap_err("flush data path column")?;
        let mut opts = rocksdb::CompactOptions::default();
        opts.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
        opts.set_exclusive_manual_compaction(true);
        self.db
            .compact_range_cf_opt(&handle, None::<&[u8]>, None::<&[u8]>, &opts);
        Ok(())
    }

    fn open_inner(
        path: impl AsRef<Path>,
        tuning: RocksTuning,
        collect_stats: bool,
        preload_tables: bool,
        resources: Option<Arc<RocksResources>>,
    ) -> eyre::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let open_claim = claim_open_directory(&path)?;
        // An interrupted conversion from an earlier release can leave a sibling
        // `.rocks.close-scratch-marker` naming the parked index while `rocks/`
        // is missing or empty. Refuse before creating an empty index over it.
        refuse_unresolved_close_scratch(&path)?;
        // CURRENT without SCHEMA, or any other non-empty directory without
        // SCHEMA, is not a new database. Stamping it would hide a crash.
        refuse_incomplete_directory(&path)?;
        check_schema_marker(&path)?;
        let resources = shared_resources_for(tuning, resources)?;
        // An existing database (CURRENT is present) must already contain
        // every RocksDB v1 family. A missing one is not created empty.
        // A directory with no CURRENT is new and creates the families.
        let unknown = existing_unknown_families(&path)?;
        log_unknown_families(&path, &unknown);
        // Recovery flushes a non-empty memtable with the options of this
        // open. Default options drop a prefix extractor. Refuse before open.
        refuse_unknown_prefix_extractor(&path, &unknown)?;
        // That flush retires the WAL before the feature flags and the schema
        // row are checked, so a refusal keeps the new SST and manifest.
        // Read both through a read-only open: it applies the log in memory
        // and does not write it. A missing row is not stamped on that open.
        refuse_unwritable_recovery(&path)?;
        let create_missing = !path.join("CURRENT").is_file();
        let (db, stats) = open_db(
            &path,
            &tuning,
            collect_stats,
            preload_tables,
            resources.as_deref(),
            create_missing,
            &unknown,
        )?;
        ensure_feature_flags(&db, &path, true)?;
        let chunk_intervals_authoritative = read_feature_flags(&db)?
            .is_some_and(|flags| (flags.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) != 0);
        ensure_schema_row(&db, &path)?;
        clear_retired_pending_body_migrations(&db, &path)?;
        let marker = path.join(SCHEMA_FILE);
        if !marker.exists() {
            write_schema_marker_file(&path, SUBMODULE_SCHEMA_ROCKS_V1)?;
        }
        let group = GroupCommit::new();
        let db = Arc::new(db);
        let submodule = submodule_label(&path);
        Ok(Self {
            lifetime: EngineLifetime::new(Arc::clone(&group)),
            compact: SmallFileCompactor::start(
                Arc::clone(&db),
                tuning.small_file_compact_threshold,
                submodule.clone(),
            )?,
            db,
            _open_claim: open_claim,
            resources,
            write: Arc::new(Mutex::new(())),
            group,
            submodule,
            chunk_intervals_authoritative: Arc::new(AtomicBool::new(chunk_intervals_authoritative)),
            path,
            stats,
        })
    }

    /// Turn on group commit for this index. `txs_per_sync` of 0 is rejected.
    ///
    /// Registration writes stay visible before they return. The next synced
    /// write on that database, the WAL backstop, or clean shutdown makes the
    /// records durable. [`Self::set_wal_backstop`] sets the bound. An unset
    /// bound is one second.
    pub fn enable_group_commit(&self, txs_per_sync: u32) -> eyre::Result<()> {
        // A caller that already set the bound keeps it. Otherwise one second.
        if !self.group.delay_is_set() {
            self.group.set_delay(Duration::from_millis(
                irys_types::DEFAULT_INDEX_WAL_BACKSTOP_MS,
            ));
        }
        match self.group.prepare(txs_per_sync)? {
            EnableStep::On => Ok(()),
            EnableStep::Spawn => {
                if let Err(err) = self.spawn_delay() {
                    self.group.clear_spawned();
                    return Err(err);
                }
                self.group.finish_enable();
                Ok(())
            }
            EnableStep::Arm => {
                self.group.finish_enable();
                Ok(())
            }
        }
    }

    pub fn group_commit_enabled(&self) -> bool {
        self.group.is_enabled()
    }

    #[cfg(test)]
    pub(super) fn group_sync_count(&self) -> u64 {
        self.group.sync_count()
    }

    /// Sync an open group. Does nothing when group commit is off or the group is clean.
    pub fn sync_group(&self) -> eyre::Result<()> {
        if !self.group.is_enabled() {
            return Ok(());
        }
        self.ensure_writable()?;
        let _guard = self.lock_write();
        self.ensure_writable()?;
        sync_wal_locked(&self.db, &self.group, &self.submodule)
    }

    /// The next dirty WAL sync fails once. Later writes then fail.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_wal_sync(&self) {
        self.group.arm_fail_next_sync();
    }

    /// The next synced write or compaction WAL flush fails once.
    /// An unsynced group append does not take this.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn fail_next_synced_write(&self) {
        self.group.arm_fail_next_synced_write();
    }

    /// `true` after a RocksDB WAL sync failure until this index is dropped.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn wal_sync_failed(&self) -> bool {
        self.group.wal_failed()
    }

    /// Bound how long this index may leave an unsynced write in the page cache.
    ///
    /// [`Duration::ZERO`] makes the backstop thread sync as soon as it wakes.
    /// It does not sync on this thread. Call this before
    /// [`Self::enable_group_commit`] so the delay thread starts with the bound.
    /// A later call updates a running thread.
    pub fn set_wal_backstop(&self, delay: Duration) {
        self.group.set_delay(delay);
    }

    /// Covered writes visible so far. Not a durability watermark.
    pub fn published_generation(&self) -> u64 {
        self.group.generation()
    }

    /// Highest generation a synced write or the backstop has covered.
    pub fn durable_generation(&self) -> u64 {
        self.group.synced_generation()
    }

    /// Block until `generation` is covered by a synced write or the backstop.
    ///
    /// Do not call this while holding the index write lock. After the index
    /// stops, this returns an error if `generation` is still unsynced for 5 s.
    pub fn wait_until_durable(&self, generation: u64) -> eyre::Result<()> {
        self.group.wait_until_synced(generation)
    }

    /// Synced WAL writes since open, including backstop syncs.
    pub fn wal_sync_count(&self) -> u64 {
        self.group.wal_syncs()
    }

    /// Backstop, explicit group sync, and shutdown WAL syncs.
    pub fn wal_backstop_sync_count(&self) -> u64 {
        self.group.backstop_syncs()
    }

    #[cfg(test)]
    pub(super) fn wal_backstop_delay(&self) -> Duration {
        self.group.delay()
    }

    /// Commit one index registration. The caller holds no write lock.
    ///
    /// With group commit on, the WAL record is not synced here. The next
    /// synced write, the backstop, or shutdown covers it. A caller that
    /// publishes an external effect must [`Self::sync_group`] each touched
    /// index first.
    pub fn update_registration<R>(
        &self,
        f: impl FnOnce(&mut RocksWrite<'_>) -> eyre::Result<R>,
    ) -> eyre::Result<R> {
        self.update_covered(f)
    }

    /// WAL append without a sync when group commit is on.
    ///
    /// [`GroupCommit::note_visible`] arms the backstop. Group commit off is a
    /// normal synced [`Self::update`].
    pub fn update_covered<R>(
        &self,
        f: impl FnOnce(&mut RocksWrite<'_>) -> eyre::Result<R>,
    ) -> eyre::Result<R> {
        if !self.group.is_enabled() {
            return self.update(f);
        }
        self.ensure_writable()?;
        let _guard = self.lock_write();
        // The sync that sets the flag holds this lock.
        self.ensure_writable()?;
        let result = self.apply(false, f)?;
        self.group.note_visible();
        Ok(result)
    }

    /// Rejects writes after a latched WAL sync failure.
    pub fn ensure_writable(&self) -> eyre::Result<()> {
        if self.group.wal_failed() {
            eyre::bail!(
                "submodule index {} is read-only after a WAL sync failure",
                self.submodule
            );
        }
        Ok(())
    }

    fn spawn_delay(&self) -> eyre::Result<()> {
        let db = Arc::downgrade(&self.db);
        let write = Arc::clone(&self.write);
        let group = Arc::clone(&self.group);
        let submodule = self.submodule.clone();
        self.lifetime
            .spawn(Arc::clone(&self.group), move || match db.upgrade() {
                Some(db) => {
                    let _guard = write
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    sync_wal_locked(&db, &group, &submodule)
                }
                None => Ok(()),
            })
    }

    fn lock_write(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `sync` waits until the WAL is durable. The write lock is held.
    fn apply<R>(
        &self,
        sync: bool,
        f: impl FnOnce(&mut RocksWrite<'_>) -> eyre::Result<R>,
    ) -> eyre::Result<R> {
        let snap = self.db.snapshot();
        let mut batch = RocksWrite {
            db: &self.db,
            snap: &snap,
            overlay: Overlay::default(),
            bindings: HashMap::new(),
            unfilled: Vec::new(),
            origin: None,
            chunk_intervals_authority_known: self
                .chunk_intervals_authoritative
                .load(Ordering::Acquire),
            marked_chunk_intervals_authority: false,
        };
        let result = f(&mut batch)?;
        let synced = batch.commit(sync, false, &self.submodule, &self.group)?;
        if batch.marked_chunk_intervals_authority {
            self.chunk_intervals_authoritative
                .store(true, Ordering::Release);
        }
        if synced {
            self.group.note_wal_sync();
        }
        Ok(result)
    }

    /// Compactions, flushes, and table opens. Safe to call during reads.
    #[cfg(any(test, feature = "bench"))]
    pub fn background(&self) -> eyre::Result<RocksBackground> {
        Ok(RocksBackground {
            compactions: property_u64(&self.db, rocksdb::properties::NUM_RUNNING_COMPACTIONS)?,
            flushes: property_u64(&self.db, rocksdb::properties::NUM_RUNNING_FLUSHES)?,
            compaction_pending: property_u64(&self.db, rocksdb::properties::COMPACTION_PENDING)?,
            flush_pending: property_u64(&self.db, rocksdb::properties::MEM_TABLE_FLUSH_PENDING)?,
            no_file_opens: self
                .stats
                .as_ref()
                .map(|opts| opts.get_ticker_count(rocksdb::statistics::Ticker::NoFileOpens)),
        })
    }

    /// Gauges and ticker counters for one submodule database.
    ///
    /// Property reads do not take the write lock. Tickers are cumulative.
    /// The caller publishes them with `counter.absolute` so a 60 s scrape
    /// does not double-count. MDBX indexes do not call this.
    pub fn report_metrics(&self) {
        use rocksdb::statistics::Ticker::{
            BlockCacheDataHit, BlockCacheDataMiss, BlockCacheFilterAdd,
            BlockCacheFilterBytesInsert, BlockCacheFilterHit, BlockCacheFilterMiss,
            BlockCacheIndexHit, BlockCacheIndexMiss, BytesRead, CompactReadBytes,
            CompactWriteBytes, FlushWriteBytes, NoFileOpens, NumberKeysRead, StallMicros,
            WalFileBytes, WalFileSynced,
        };
        describe_rocks_metrics();
        let submodule = self.submodule.as_str();
        if let Some(resources) = &self.resources {
            report_shared_resource_metrics(resources);
        }
        for (property, metric) in [
            (
                rocksdb::properties::IS_WRITE_STOPPED,
                "irys.rocksdb.write_stopped",
            ),
            (
                rocksdb::properties::ACTUAL_DELAYED_WRITE_RATE,
                "irys.rocksdb.delayed_write_rate",
            ),
            (
                rocksdb::properties::NUM_RUNNING_COMPACTIONS,
                "irys.rocksdb.running_compactions",
            ),
            (
                rocksdb::properties::NUM_RUNNING_FLUSHES,
                "irys.rocksdb.running_flushes",
            ),
            (
                rocksdb::properties::COMPACTION_PENDING,
                "irys.rocksdb.compaction_pending",
            ),
            (
                rocksdb::properties::BLOCK_CACHE_USAGE,
                "irys.rocksdb.block_cache_usage_bytes",
            ),
            (
                rocksdb::properties::BLOCK_CACHE_CAPACITY,
                "irys.rocksdb.block_cache_capacity_bytes",
            ),
            (
                rocksdb::properties::BLOCK_CACHE_PINNED_USAGE,
                "irys.rocksdb.block_cache_pinned_bytes",
            ),
            (
                rocksdb::properties::CUR_SIZE_ALL_MEM_TABLES,
                "irys.rocksdb.memtable_bytes",
            ),
        ] {
            set_db_gauge(&self.db, property, metric, submodule);
        }
        for cf in families() {
            let Ok(handle) = cf_handle(&self.db, cf) else {
                continue;
            };
            let name = cf.name();
            for (property, metric) in [
                (
                    rocksdb::properties::ESTIMATE_NUM_KEYS,
                    "irys.rocksdb.estimate_num_keys",
                ),
                (
                    rocksdb::properties::LIVE_SST_FILES_SIZE,
                    "irys.rocksdb.live_sst_files_size_bytes",
                ),
                (
                    rocksdb::properties::SIZE_ALL_MEM_TABLES,
                    "irys.rocksdb.memtable_size_bytes",
                ),
                (
                    rocksdb::properties::ESTIMATE_PENDING_COMPACTION_BYTES,
                    "irys.rocksdb.pending_compaction_bytes",
                ),
            ] {
                set_cf_gauge(&self.db, handle, property, metric, submodule, name);
            }
            // Level property is owned. It does not share the `&PropName` table.
            set_cf_gauge(
                &self.db,
                handle,
                rocksdb::properties::num_files_at_level(0),
                "irys.rocksdb.files_at_level0",
                submodule,
                name,
            );
        }
        // Publish even when statistics are off. `absolute` so a 60 s scrape
        // does not double-count. The schema write at open is not included:
        // it runs before this store exists.
        let (compactions, files_before, files_after) = self.compact.state.snapshot();
        for (metric, value) in [
            ("irys.rocksdb.wal_syncs", self.group.wal_syncs()),
            (
                "irys.rocksdb.wal_backstop_syncs",
                self.group.backstop_syncs(),
            ),
            ("irys.rocksdb.small_file_compactions", compactions),
            ("irys.rocksdb.small_file_compact_files_before", files_before),
            ("irys.rocksdb.small_file_compact_files_after", files_after),
        ] {
            metrics::counter!(metric, "submodule" => submodule.to_owned()).absolute(value);
        }
        let Some(stats) = &self.stats else {
            return;
        };
        for (ticker, metric) in [
            (BlockCacheFilterMiss, "irys.rocksdb.block_cache_filter_miss"),
            (BlockCacheFilterHit, "irys.rocksdb.block_cache_filter_hit"),
            (BlockCacheFilterAdd, "irys.rocksdb.block_cache_filter_add"),
            (
                BlockCacheFilterBytesInsert,
                "irys.rocksdb.block_cache_filter_bytes_insert",
            ),
            (BlockCacheIndexMiss, "irys.rocksdb.block_cache_index_miss"),
            (BlockCacheIndexHit, "irys.rocksdb.block_cache_index_hit"),
            (BlockCacheDataMiss, "irys.rocksdb.block_cache_data_miss"),
            (BlockCacheDataHit, "irys.rocksdb.block_cache_data_hit"),
            (BytesRead, "irys.rocksdb.bytes_read"),
            (NumberKeysRead, "irys.rocksdb.keys_read"),
            (StallMicros, "irys.rocksdb.stall_micros"),
            (NoFileOpens, "irys.rocksdb.no_file_opens"),
            (CompactReadBytes, "irys.rocksdb.compact_read_bytes"),
            (CompactWriteBytes, "irys.rocksdb.compact_write_bytes"),
            (FlushWriteBytes, "irys.rocksdb.flush_write_bytes"),
            (WalFileSynced, "irys.rocksdb.wal_file_synced"),
            (WalFileBytes, "irys.rocksdb.wal_file_bytes"),
        ] {
            set_ticker(stats, ticker, metric, submodule);
        }
    }

    /// Flush memtables, compact every column family, and sync the WAL.
    ///
    /// Takes the write lock. Do not call it from inside `update`.
    #[cfg(any(test, feature = "bench"))]
    pub fn flush_and_compact(&self) -> eyre::Result<()> {
        let _guard = self
            .write
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for cf in families() {
            let handle = cf_handle(&self.db, cf)?;
            self.db.flush_cf(&handle).wrap_err("flush column family")?;
            self.db
                .compact_range_cf(&handle, None::<&[u8]>, None::<&[u8]>);
        }
        // The injected failure stands in for `flush_wal` returning an error.
        #[cfg(any(test, feature = "test-utils"))]
        if self.group.take_fail_next_synced_write() {
            return Err(note_wal_sync_failure(
                &self.group,
                &self.submodule,
                eyre::eyre!(
                    "injected submodule index synced write failure for {}",
                    self.submodule
                ),
            ));
        }
        if let Err(err) = self.db.flush_wal(true) {
            let report = eyre::eyre!("sync wal: {err}");
            return Err(note_wal_sync_failure(&self.group, &self.submodule, report));
        }
        // The synced WAL covers any open registration group. This flush is
        // the caller's durable point, not a backstop sync.
        self.group.note_wal_sync();
        self.group.cover_durable();
        Ok(())
    }

    /// Cumulative write-stall time, flush jobs, and the compaction gauges.
    ///
    /// Stall time comes from the cumulative line of `rocksdb.dbstats`. That
    /// string property also resets RocksDB's interval counters. Pending
    /// compaction bytes are summed across column families. Flush jobs are
    /// the high-priority compaction count in `cfstats`: RocksDB schedules a
    /// flush on that pool and records the job there. Compactions are low,
    /// bottom, or user priority, so they are not included.
    /// `num-immutable-mem-table-flushed` is only the memtable history, and
    /// that history stays empty with the default maintain size. Running
    /// flushes is the database-wide gauge.
    #[cfg(any(test, feature = "bench"))]
    pub fn ingest_stats(&self) -> eyre::Result<RocksIngestStats> {
        let stats = self
            .db
            .property_value("rocksdb.dbstats")
            .map_err(|error| eyre::eyre!("rocksdb.dbstats: {error}"))?
            .ok_or_else(|| eyre::eyre!("rocksdb.dbstats returned no value"))?;
        let write_stall_micros = parse_cumulative_stall_micros(&stats)
            .ok_or_else(|| eyre::eyre!("rocksdb.dbstats has no cumulative stall line"))?;
        let mut pending_compaction_bytes = 0_u64;
        let mut flushes = 0_u64;
        for cf in families() {
            let handle = cf_handle(&self.db, cf)?;
            pending_compaction_bytes = pending_compaction_bytes.saturating_add(int_property_cf(
                &self.db,
                handle,
                "rocksdb.estimate-pending-compaction-bytes",
            )?);
            flushes = flushes.saturating_add(flush_jobs_cf(&self.db, handle)?);
        }
        if let Some(handle) = self.db.cf_handle("default") {
            pending_compaction_bytes = pending_compaction_bytes.saturating_add(int_property_cf(
                &self.db,
                handle,
                "rocksdb.estimate-pending-compaction-bytes",
            )?);
            flushes = flushes.saturating_add(flush_jobs_cf(&self.db, handle)?);
        }
        let running_flushes = self
            .db
            .property_int_value("rocksdb.num-running-flushes")
            .map_err(|error| eyre::eyre!("rocksdb.num-running-flushes: {error}"))?
            .unwrap_or(0);
        let (
            small_file_compactions,
            small_file_compact_files_before,
            small_file_compact_files_after,
        ) = self.compact.state.snapshot();
        Ok(RocksIngestStats {
            write_stall_micros,
            pending_compaction_bytes,
            flushes,
            running_flushes,
            wal_syncs: self.group.wal_syncs(),
            wal_backstop_syncs: self.group.backstop_syncs(),
            small_file_compactions,
            small_file_compact_files_before,
            small_file_compact_files_after,
        })
    }

    #[cfg(test)]
    pub(super) fn interval_row_count(&self) -> eyre::Result<usize> {
        let handle = cf_handle(&self.db, Cf::Interval)?;
        let snap = self.db.snapshot();
        let mut count = 0;
        for item in snap.iterator_cf(&handle, IteratorMode::Start) {
            item.wrap_err("scan tx intervals")?;
            count += 1;
        }
        Ok(count)
    }

    /// Latest committed WAL sequence. A read leaves it unchanged.
    pub fn committed_sequence(&self) -> eyre::Result<u64> {
        Ok(self.db.latest_sequence_number())
    }

    /// Delete presence rows in each inclusive span.
    ///
    /// Consecutive pieces share one synced batch while their offset count stays
    /// within [`DELETE_SUBRANGE_OFFSETS`].
    pub(super) fn delete_presence_ranges(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        let mut total = PresenceReconcile::default();
        for group in group_presence_pieces(presence_subspans(self, ranges)?) {
            let part = self.delete_presence_ranges_one(&group)?;
            total.path_hash_rows = total.path_hash_rows.saturating_add(part.path_hash_rows);
            total.data_path_rows = total.data_path_rows.saturating_add(part.data_path_rows);
        }
        Ok(total)
    }

    /// Delete presence rows in each inclusive span.
    ///
    /// Counts keys only, then `DeleteRange` removes them. A span with no
    /// presence key does not enter the batch. An empty result does not write,
    /// so the sequence stays put.
    fn delete_presence_ranges_one(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        self.ensure_writable()?;
        if ranges.iter().all(|(start, end)| start > end) {
            return Ok(PresenceReconcile::default());
        }
        let spans = coalesced_u32_spans(ranges);
        if spans.is_empty() {
            return Ok(PresenceReconcile::default());
        }
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let snap = self.db.snapshot();
        let path_hash_rows = 0_u64;
        let mut counts = vec![0_u64; spans.len()];
        let mut sparse_keys = vec![Vec::<Vec<u8>>::new(); spans.len()];
        // One iterator for every span. A fresh iterator per span rebuilds the
        // range-tombstone map, which dominates when the family is fragmented.
        scan_offset_spans(&self.db, &snap, Cf::OffsetMeta, &spans, |key, _| {
            let offset = PartitionChunkOffset::decode(key)?;
            let Some(index) = span_of(&spans, offset.0) else {
                return Ok(false);
            };
            counts[index] = counts[index].saturating_add(1);
            if (counts[index] as usize) <= RANGE_TOMBSTONE_KEY_LIMIT {
                sparse_keys[index].push(key.to_vec());
            }
            Ok(false)
        })?;
        drop(snap);
        let data_path_rows = counts
            .iter()
            .fold(0_u64, |sum, count| sum.saturating_add(*count));
        if data_path_rows == 0 {
            return Ok(PresenceReconcile {
                path_hash_rows,
                data_path_rows,
            });
        }
        let mut batch = WriteBatch::new();
        let data = cf_handle(&self.db, Cf::OffsetMeta)?;
        for (index, count) in counts.iter().copied().enumerate() {
            if count == 0 {
                continue;
            }
            if sparse_keys[index].len() as u64 == count {
                for key in &sparse_keys[index] {
                    batch.delete_cf(&data, key);
                }
            } else {
                let (start, end) = spans[index];
                batch.delete_range_cf(
                    &data,
                    encode_key(PartitionChunkOffset(start)),
                    exclusive_end_key(PartitionChunkOffset(end)),
                );
            }
        }
        self.write_synced_batch(batch, "reconcile presence rows")?;
        Ok(PresenceReconcile {
            path_hash_rows,
            data_path_rows,
        })
    }

    /// Drop proof rows in each span. Keep a checksum-only row.
    ///
    /// Consecutive pieces share one synced batch under the same offset bound as
    /// [`Self::delete_presence_ranges`].
    pub fn retain_entropy_crc_rows(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        let mut total = PresenceReconcile::default();
        for group in group_presence_pieces(presence_subspans(self, ranges)?) {
            let part = self.retain_entropy_crc_rows_one(&group)?;
            total.path_hash_rows = total.path_hash_rows.saturating_add(part.path_hash_rows);
            total.data_path_rows = total.data_path_rows.saturating_add(part.data_path_rows);
        }
        Ok(total)
    }

    /// Drop proof rows in each span. Keep a checksum-only row.
    ///
    /// A proof row's checksum was computed over data bytes. After the span
    /// is entropy those bytes are gone, so the row is dropped and the offset
    /// is unknown until the next entropy write.
    fn retain_entropy_crc_rows_one(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        self.ensure_writable()?;
        if ranges.iter().all(|(start, end)| start > end) {
            return Ok(PresenceReconcile::default());
        }
        let spans = coalesced_u32_spans(ranges);
        if spans.is_empty() {
            return Ok(PresenceReconcile::default());
        }
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let snap = self.db.snapshot();
        let mut deletes = Vec::new();
        scan_offset_spans(&self.db, &snap, Cf::OffsetMeta, &spans, |key, value| {
            let meta = stored_offset_meta(value)?;
            if meta.proof.is_some() {
                deletes.push(key.to_vec());
            }
            Ok(false)
        })?;
        drop(snap);
        let data_path_rows = u64::try_from(deletes.len()).unwrap_or(u64::MAX);
        if deletes.is_empty() {
            return Ok(PresenceReconcile::default());
        }
        let mut batch = WriteBatch::new();
        let data = cf_handle(&self.db, Cf::OffsetMeta)?;
        for key in &deletes {
            batch.delete_cf(&data, key);
        }
        self.write_synced_batch(batch, "drop entropy proof rows")?;
        Ok(PresenceReconcile {
            path_hash_rows: 0,
            data_path_rows,
        })
    }

    #[cfg(test)]
    fn flush_memtables(&self) -> eyre::Result<()> {
        let _guard = self.lock_write();
        for cf in families() {
            let handle = cf_handle(&self.db, cf)?;
            self.db.flush_cf(&handle).wrap_err("flush column family")?;
        }
        Ok(())
    }

    /// Live blob files in one column family. `0` when the version has none.
    #[cfg(test)]
    fn blob_file_count(&self, cf: Cf) -> eyre::Result<u64> {
        let handle = cf_handle(&self.db, cf)?;
        self.db
            .property_int_value_cf(&handle, "rocksdb.num-blob-files")
            .wrap_err("read rocksdb.num-blob-files")?
            .ok_or_else(|| eyre::eyre!("rocksdb.num-blob-files missing for {}", cf.name()))
    }

    /// Live SST files in one column family, summed across levels.
    #[cfg(test)]
    fn sst_file_count(&self, cf: Cf) -> eyre::Result<u64> {
        let handle = cf_handle(&self.db, cf)?;
        Ok(live_sst_count(&self.db, handle))
    }

    /// Flush, then compact one family and rewrite the bottom level.
    ///
    /// A plain `compact_range` can trivial-move an SST and leave its blob
    /// indexes in place. Forcing the bottom level runs the compaction
    /// iterator, which inlines a legacy blob when blob files are off.
    #[cfg(test)]
    fn compact_column_force(&self, cf: Cf) -> eyre::Result<()> {
        let _guard = self.lock_write();
        let handle = cf_handle(&self.db, cf)?;
        self.db.flush_cf(&handle).wrap_err("flush column family")?;
        let mut opts = rocksdb::CompactOptions::default();
        opts.set_bottommost_level_compaction(rocksdb::BottommostLevelCompaction::Force);
        opts.set_exclusive_manual_compaction(true);
        self.db
            .compact_range_cf_opt(&handle, None::<&[u8]>, None::<&[u8]>, &opts);
        Ok(())
    }

    /// Keep flushed L0 files in place so a test can pile up tiny SSTs.
    #[cfg(test)]
    fn disable_auto_compaction(&self) -> eyre::Result<()> {
        for cf in families() {
            let handle = cf_handle(&self.db, cf)?;
            self.db
                .set_options_cf(handle, &[("disable_auto_compactions", "true")])
                .wrap_err("disable auto compaction")?;
        }
        Ok(())
    }

    /// Both directions of every RocksDB v1 family.
    ///
    /// An interval that is not awaiting info has a data-commitment row with the
    /// same end, tx start, and data size, and that row names the interval.
    /// A data-path key lies inside an interval. The retired pending-body and
    /// content-hash families are empty. An interval that still awaits its
    /// info is a finding: a finished write fills it.
    pub fn audit_index(&self) -> eyre::Result<Vec<String>> {
        let snap = self.db.snapshot();
        let mut intervals = std::collections::BTreeMap::<u32, records::PlacementRecord>::new();
        {
            let handle = cf_handle(&self.db, Cf::Interval)?;
            for item in snap.iterator_cf(&handle, IteratorMode::Start) {
                let (key, value) = item.wrap_err("scan placement intervals")?;
                let start = PartitionChunkOffset::decode(&key)?.0;
                intervals.insert(start, records::decode_placement(&value)?);
            }
        }
        let covers = |offset: u32| {
            intervals
                .range(..=offset)
                .next_back()
                .is_some_and(|(start, record)| *start <= offset && record.end >= offset)
        };
        let mut findings = Vec::new();
        let mut points =
            std::collections::BTreeMap::<(DataCommitment, u32), records::DataRootPlacement>::new();
        {
            let handle = cf_handle(&self.db, Cf::DataRoots)?;
            for item in snap.iterator_cf_opt(&handle, full_scan_options(), IteratorMode::Start) {
                let (key, value) = item.wrap_err("scan data-root placements")?;
                let (root, start) = records::decode_data_root_key(&key)?;
                points.insert((root, start), records::decode_data_root(&value)?);
            }
        }
        for (start, record) in &intervals {
            if records::awaits_info(record) {
                findings.push(format!("interval at {start} still awaits a data-root info"));
                continue;
            }
            let root = DataCommitment(H256(record.data_commitment));
            match points.get(&(root, *start)) {
                None => findings.push(format!(
                    "interval at {start} for {root} has no data-commitment row"
                )),
                Some(point) if *point != records::DataRootPlacement::from(*record) => {
                    findings.push(format!(
                        "data-commitment row {root} at {start} does not match its interval"
                    ));
                }
                Some(_) => {}
            }
        }
        for ((root, start), point) in &points {
            match intervals.get(start) {
                Some(record)
                    if DataCommitment(H256(record.data_commitment)) == *root
                        && records::DataRootPlacement::from(*record) == *point => {}
                Some(_) => findings.push(format!(
                    "data-commitment placement {root} at {start} does not match its interval"
                )),
                None => findings.push(format!(
                    "data-commitment placement {root} at {start} has no interval"
                )),
            }
        }
        {
            let handle = cf_handle(&self.db, Cf::OffsetMeta)?;
            for item in snap.iterator_cf(&handle, IteratorMode::Start) {
                let (key, value) = item.wrap_err("scan data paths")?;
                let offset = PartitionChunkOffset::decode(&key)?.0;
                let meta = stored_offset_meta(&value)?;
                // A checksum-only row is an entropy chunk. It is not a proof
                // and does not have to sit inside a placement.
                if meta.proof.is_some() && !covers(offset) {
                    findings.push(format!("data path {offset} is outside every interval"));
                }
            }
        }
        if cf_has_key(&self.db, &snap, Cf::Pending)? {
            findings.push("retired pending-body-migration family holds a row".to_string());
        }
        if cf_has_key(&self.db, &snap, Cf::Content)? {
            findings.push("retired content-hash family holds a row".to_string());
        }
        Ok(findings)
    }

    /// Visible keys in the retired `PendingBodyMigrations` family.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn retired_pending_body_migration_count(&self) -> eyre::Result<usize> {
        self.cf_key_count(Cf::Pending)
    }

    /// Visible keys. Does not read values. A range tombstone hides its span.
    #[cfg(any(test, feature = "test-utils"))]
    fn cf_key_count(&self, cf: Cf) -> eyre::Result<usize> {
        let handle = cf_handle(&self.db, cf)?;
        let snap = self.db.snapshot();
        let mut iter = snap.raw_iterator_cf_opt(&handle, full_scan_options());
        iter.seek_to_first();
        let mut count = 0_usize;
        while iter.key().is_some() {
            count = count.saturating_add(1);
            iter.next();
        }
        iter.status().wrap_err("count column family keys")?;
        Ok(count)
    }
}

impl RocksSubmoduleStore {
    /// Delete presence rows in each inclusive span.
    ///
    /// Splits each span into pieces of at most [`DELETE_SUBRANGE_OFFSETS`]
    /// offsets. Consecutive pieces share one synced batch while their offset
    /// count stays within that bound. A group with no offset row does not
    /// commit.
    pub fn drop_presence_in_ranges(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        self.delete_presence_ranges(ranges)
    }

    pub fn view<R>(&self, f: impl FnOnce(&RocksRead<'_>) -> eyre::Result<R>) -> eyre::Result<R> {
        let snap = self.db.snapshot();
        let rows = RocksRead {
            db: &self.db,
            snap: &snap,
            overlay: None,
        };
        f(&rows)
    }

    pub fn update<R>(
        &self,
        f: impl FnOnce(&mut RocksWrite<'_>) -> eyre::Result<R>,
    ) -> eyre::Result<R> {
        self.ensure_writable()?;
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let result = self.apply(true, f)?;
        // A synced write covers earlier unsynced registrations in this WAL.
        self.group.cover_durable();
        Ok(result)
    }

    /// Clear every data column family in a single synced transaction.
    pub fn clear(&self) -> eyre::Result<()> {
        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "RocksWrite<'_> lifetime parameter requires an HRTB closure"
        )]
        self.update(|tx| tx.clear())
    }

    /// Return all stored chunk-type intervals in offset order.
    pub fn chunk_intervals(&self) -> eyre::Result<Vec<records::ChunkIntervalRow>> {
        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "RocksRead<'_> lifetime parameter requires an HRTB closure"
        )]
        self.view(|tx| tx.chunk_intervals())
    }

    /// `true` once RocksDB has durably taken authority over chunk-type
    /// intervals (`ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` set in `FeatureFlags`).
    pub fn has_chunk_intervals_authority(&self) -> eyre::Result<bool> {
        Ok(self.chunk_intervals_authoritative.load(Ordering::Acquire))
    }

    /// Clear stored chunk intervals and unset the chunk-interval authority
    /// feature bit so tests can simulate a pre-upgrade RocksDB directory.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn clear_chunk_intervals_authority_for_test(&self) -> eyre::Result<()> {
        self.ensure_writable()?;
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let mut flags = read_feature_flags(&self.db)?.unwrap_or(FeatureBits {
            compat: 0,
            ro_compat: 0,
            incompat: 0,
        });
        flags.incompat &= !ROCKS_V1_INCOMPAT_CHUNK_INTERVALS;
        let encoded_flags = encode_feature_flags(&flags);
        let handle = cf_handle(&self.db, Cf::Metadata)?;
        let mut batch = WriteBatch::new();
        batch.delete_range_cf(
            handle,
            records::CHUNK_INTERVAL_START.as_slice(),
            records::CHUNK_INTERVAL_END.as_slice(),
        );
        batch.put_cf(handle, encode_key(MetadataKey::FeatureFlags), encoded_flags);
        self.write_synced_batch(batch, "clear chunk interval authority for test")?;
        self.chunk_intervals_authoritative
            .store(false, Ordering::Release);
        Ok(())
    }

    /// Drop tx intervals that overlap `spans`.
    ///
    /// On RocksDB v1, intervals own their data-root point rows, so clearing
    /// intervals removes the corresponding data-root rows in the same batch.
    /// Offset rows (presence, checksums) are not touched. An empty list, or
    /// spans with no matching rows, does not commit.
    pub fn drop_uninitialized_coverage(
        &self,
        spans: &[(PartitionChunkOffset, PartitionChunkOffset)],
        _chunk_size: u64,
    ) -> eyre::Result<()> {
        let spans = coalesce_inclusive_spans(spans);
        if spans.is_empty() {
            return Ok(());
        }
        let present = self.view(|tx| tx.tx_intervals_overlap_ranges(&spans))?;
        if !present {
            return Ok(());
        }
        self.update(|tx| tx.clear_tx_coverage_in_ranges(&spans))
    }

    /// `true` when a reset started and has not dropped its marker.
    pub fn reset_in_progress(&self) -> eyre::Result<bool> {
        let handle = cf_handle(&self.db, Cf::Metadata)?;
        let key = encode_key(MetadataKey::SubmoduleResetInProgress);
        Ok(self
            .db
            .get_cf(&handle, key)
            .wrap_err("read reset marker")?
            .is_some())
    }

    /// Durable marker. Same sync as `update`. `clear` does not remove it.
    pub fn set_reset_in_progress(&self) -> eyre::Result<()> {
        self.write_metadata(MetadataKey::SubmoduleResetInProgress, Some(vec![1_u8]))
    }

    /// Remove the reset marker. Same sync as `update`.
    pub fn clear_reset_in_progress(&self) -> eyre::Result<()> {
        self.write_metadata(MetadataKey::SubmoduleResetInProgress, None)
    }

    /// Metadata flag. Set only after every offset in a packed module has a checksum.
    pub fn chunk_crc_complete(&self) -> eyre::Result<bool> {
        Ok(self
            .read_raw_metadata(MetadataKey::ChunkCrcComplete)?
            .is_some())
    }

    /// Set or clear the checksum-complete flag. `clear` does not remove it.
    pub fn set_chunk_crc_complete(&self, complete: bool) -> eyre::Result<()> {
        // Presence is the flag. Skip the synced write when the stored bit
        // already matches, so a durable point does not fsync a no-op.
        if self
            .read_raw_metadata(MetadataKey::ChunkCrcComplete)?
            .is_some()
            == complete
        {
            return Ok(());
        }
        let value = complete.then(|| vec![1_u8]);
        self.write_metadata(MetadataKey::ChunkCrcComplete, value)
    }

    /// First write stores the value. A different stored value refuses.
    /// A reset in progress replaces a record that differs only in the
    /// iteration count: that reset is installing a new packing, and the old
    /// record is the entropy this wipe just discarded. A different address,
    /// chunk size, chain id, or bytes that do not decode, still refuse.
    ///
    /// `partition` of `None` leaves the partition key absent, so a later
    /// assignment can bind it. `clear` deletes that key and keeps the
    /// packing record. `clear` does not set the reset marker, so it does not
    /// allow a different packing.
    pub fn bind_packing_identity(
        &self,
        partition: Option<H256>,
        packing: &PackingRecord,
    ) -> eyre::Result<()> {
        // Only the iteration count changes on a same-hash packing reset.
        let iterations_only = |existing: &[u8]| {
            let Ok(recorded) = PackingRecord::decode(existing) else {
                return false;
            };
            recorded.packing_address == packing.packing_address
                && recorded.chunk_size == packing.chunk_size
                && recorded.chain_id == packing.chain_id
                && recorded.iterations != packing.iterations
        };
        let encoded = packing.encode();
        match self.read_raw_metadata(MetadataKey::PackingRecord)? {
            Some(existing) if existing.as_slice() == encoded.as_slice() => {}
            Some(existing) if self.reset_in_progress()? && iterations_only(&existing) => {
                self.write_raw_metadata(MetadataKey::PackingRecord, &encoded)?;
            }
            Some(existing) => {
                let recorded = match PackingRecord::decode(&existing) {
                    Ok(record) => packing_params_valid_for_module(&record, packing)
                        .unwrap_err()
                        .to_string(),
                    Err(_) => format!(
                        "packing identity does not match this storage module. recorded: {} expected: {packing}",
                        hex_bytes(&existing)
                    ),
                };
                eyre::bail!(
                    "{recorded} at {}. Refusing to open. Reset the storage module before rebinding.",
                    self.path.display()
                )
            }
            None => self.write_raw_metadata(MetadataKey::PackingRecord, &encoded)?,
        }
        if let Some(partition) = partition {
            self.bind_metadata(MetadataKey::PartitionHash, &partition.0, "partition")?;
        }
        Ok(())
    }

    fn bind_metadata(&self, key: MetadataKey, value: &[u8], label: &str) -> eyre::Result<()> {
        match self.read_raw_metadata(key)? {
            Some(existing) if existing.as_slice() == value => Ok(()),
            Some(_) => eyre::bail!(
                "submodule index {label} does not match this storage module at {}. Refusing to open. Reset the storage module before rebinding.",
                self.path.display()
            ),
            None => self.write_raw_metadata(key, value),
        }
    }

    /// Read-only check used before opening a module whose `packing_params.toml`
    /// is missing. Does not create or modify any file on disk.
    ///
    /// Returns [`ReadOnlyChunkLabels::LegacyNotMigrated`] when the RocksDB
    /// directory does not exist yet or does not have the
    /// [`ROCKS_V1_INCOMPAT_CHUNK_INTERVALS`] authority bit set (caller may fall
    /// back to legacy `intervals.json`). Once migrated, returns
    /// [`ReadOnlyChunkLabels::Migrated`] so callers never consult stale JSON.
    pub fn read_only_chunk_labels(path: &Path) -> eyre::Result<ReadOnlyChunkLabels> {
        if !path.join("CURRENT").is_file() {
            return Ok(ReadOnlyChunkLabels::LegacyNotMigrated);
        }
        let db = open_db_read_only(path)?;
        let Some(flags) = read_feature_flags(&db)? else {
            return Ok(ReadOnlyChunkLabels::LegacyNotMigrated);
        };
        if (flags.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) == 0 {
            return Ok(ReadOnlyChunkLabels::LegacyNotMigrated);
        }
        let Some(handle) = db.cf_handle(Cf::Metadata.name()) else {
            return Ok(ReadOnlyChunkLabels::Migrated { has_labels: false });
        };
        let mut opts = full_scan_options();
        opts.set_iterate_upper_bound(records::CHUNK_INTERVAL_END);
        let mut iter = db.raw_iterator_cf_opt(&handle, opts);
        iter.seek(records::CHUNK_INTERVAL_START);
        while let Some(key) = iter.key() {
            if !records::has_chunk_interval_prefix(key) {
                break;
            }
            let _ = records::decode_chunk_interval_key(key)?;
            let value = iter.value().unwrap_or(&[]);
            let (_, chunk_type) = records::decode_chunk_interval_value(value)?;
            if chunk_type != ChunkIntervalType::Uninitialized {
                iter.status().wrap_err("scan chunk intervals read-only")?;
                return Ok(ReadOnlyChunkLabels::Migrated { has_labels: true });
            }
            iter.next();
        }
        iter.status().wrap_err("scan chunk intervals read-only")?;
        Ok(ReadOnlyChunkLabels::Migrated { has_labels: false })
    }

    pub(super) fn read_raw_metadata(&self, key: MetadataKey) -> eyre::Result<Option<Vec<u8>>> {
        let handle = cf_handle(&self.db, Cf::Metadata)?;
        self.db
            .get_cf(&handle, encode_key(key))
            .wrap_err("read submodule metadata")
    }

    fn write_raw_metadata(&self, key: MetadataKey, value: &[u8]) -> eyre::Result<()> {
        self.write_metadata_batch("write submodule metadata", |handle, batch| {
            batch.put_cf(handle, encode_key(key), value);
        })
    }

    /// Synced metadata write. The value is raw. Same WAL barrier as `update`.
    /// Not part of `clear`.
    fn write_metadata(&self, key: MetadataKey, value: Option<Vec<u8>>) -> eyre::Result<()> {
        self.write_metadata_batch("write submodule metadata", |handle, batch| {
            let encoded = encode_key(key);
            match &value {
                Some(bytes) => batch.put_cf(handle, encoded, bytes),
                None => batch.delete_cf(handle, encoded),
            }
        })
    }

    /// Every caller holds the write lock, including [`Self::write_metadata_batch`].
    fn write_synced_batch(&self, batch: WriteBatch, action: &'static str) -> eyre::Result<()> {
        self.ensure_writable()?;
        #[cfg(any(test, feature = "test-utils"))]
        if self.group.take_fail_next_synced_write() {
            return Err(note_wal_sync_failure(
                &self.group,
                &self.submodule,
                eyre::eyre!(
                    "injected submodule index synced write failure for {}",
                    self.submodule
                ),
            ));
        }
        if let Err(err) = self.db.write_opt(batch, &write_opts(true, false)) {
            return Err(latch_wal_write_error(
                &self.group,
                false,
                &self.submodule,
                eyre::eyre!("{action}: {err}"),
            ));
        }
        self.group.note_wal_sync();
        self.group.cover_durable();
        Ok(())
    }

    fn write_metadata_batch(
        &self,
        action: &'static str,
        fill: impl FnOnce(&rocksdb::ColumnFamily, &mut WriteBatch),
    ) -> eyre::Result<()> {
        self.ensure_writable()?;
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let handle = cf_handle(&self.db, Cf::Metadata)?;
        let mut batch = WriteBatch::new();
        fill(handle, &mut batch);
        self.write_synced_batch(batch, action)
    }
}

fn sync_wal_locked(db: &DB, group: &GroupCommit, submodule: &str) -> eyre::Result<()> {
    let Some(generation) = group.dirty_generation() else {
        return Ok(());
    };
    // `FlushWAL(true)` is `SyncWAL`. On an IO error, `WALIOStatusCheck` sets a
    // background error when paranoid checks are on (this open keeps that
    // default). A file-scope WAL error is a hard error, so later writes fail
    // while it stands. RocksDB may clear it (`max_bgerror_resume_count`
    // defaults to `INT_MAX`). The flag below does not clear.
    #[cfg(any(test, feature = "test-utils"))]
    if group.take_fail_next_sync() {
        return Err(note_wal_sync_failure(
            group,
            submodule,
            eyre::eyre!("injected submodule index wal sync failure for {submodule}"),
        ));
    }
    if let Err(err) = db.flush_wal(true) {
        return Err(note_wal_sync_failure(
            group,
            submodule,
            eyre::eyre!("sync submodule index wal for {submodule}: {err}"),
        ));
    }
    group.note_backstop_sync();
    group.mark_synced(generation, true);
    Ok(())
}

fn note_wal_sync_failure(group: &GroupCommit, submodule: &str, err: eyre::Report) -> eyre::Report {
    group.note_wal_failure();
    tracing::error!(submodule, %err, "submodule index wal sync failed");
    err
}

/// A failed WAL write can replay after RocksDB clears its own background error.
/// Stick the process flag unless this batch never wrote a WAL.
fn latch_wal_write_error(
    group: &GroupCommit,
    disable_wal: bool,
    submodule: &str,
    err: eyre::Report,
) -> eyre::Report {
    if disable_wal {
        err
    } else {
        note_wal_sync_failure(group, submodule, err)
    }
}

fn submodule_label(rocks_path: &Path) -> String {
    rocks_path
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn describe_rocks_metrics() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        for (name, help) in [
            ("irys.rocksdb.estimate_num_keys", "Estimated live keys in one submodule column family"),
            ("irys.rocksdb.live_sst_files_size_bytes", "Live SST bytes in one submodule column family"),
            ("irys.rocksdb.memtable_size_bytes", "Memtable bytes in one submodule column family"),
            ("irys.rocksdb.pending_compaction_bytes", "Estimated bytes waiting for compaction in one submodule column family"),
            ("irys.rocksdb.files_at_level0", "Level-0 files in one submodule column family"),
            ("irys.rocksdb.write_stopped", "1 when RocksDB has stopped writes on this submodule database"),
            ("irys.rocksdb.delayed_write_rate", "Current delayed write rate for this submodule database, bytes per second"),
            ("irys.rocksdb.running_compactions", "Compactions running on this submodule database"),
            ("irys.rocksdb.running_flushes", "Flushes running on this submodule database"),
            ("irys.rocksdb.compaction_pending", "1 when a compaction is pending on this submodule database"),
            ("irys.rocksdb.block_cache_usage_bytes", "Bytes in the block cache this submodule database uses. A shared cache repeats this total on every submodule. Do not add those series."),
            ("irys.rocksdb.block_cache_capacity_bytes", "Block cache capacity for this submodule database. A shared cache repeats this capacity on every submodule."),
            ("irys.rocksdb.block_cache_pinned_bytes", "Pinned bytes in the block cache this submodule database uses. A shared cache repeats this total on every submodule."),
            ("irys.rocksdb.memtable_bytes", "Memtable bytes in this submodule database, summed across column families"),
            ("irys.rocksdb.shared_block_cache_usage_bytes", "Bytes in the process-wide RocksDB block cache, including the write-buffer charge"),
            ("irys.rocksdb.shared_block_cache_pinned_bytes", "Pinned bytes in the process-wide RocksDB block cache"),
            ("irys.rocksdb.shared_block_cache_capacity_bytes", "Capacity of the process-wide RocksDB block cache"),
            ("irys.rocksdb.shared_write_buffer_usage_bytes", "Memtable bytes charged to the process-wide write buffer manager"),
            ("irys.rocksdb.shared_write_buffer_capacity_bytes", "Budget of the process-wide write buffer manager"),
        ] {
            metrics::describe_gauge!(name, help);
        }
        for (name, help) in [
            ("irys.rocksdb.block_cache_filter_miss", "Block-cache filter misses since this submodule database opened"),
            ("irys.rocksdb.block_cache_filter_hit", "Block-cache filter hits since this submodule database opened"),
            ("irys.rocksdb.block_cache_filter_add", "Block-cache filter inserts since this submodule database opened"),
            ("irys.rocksdb.block_cache_filter_bytes_insert", "Block-cache filter bytes inserted since this submodule database opened"),
            ("irys.rocksdb.block_cache_index_miss", "Block-cache index misses since this submodule database opened"),
            ("irys.rocksdb.block_cache_index_hit", "Block-cache index hits since this submodule database opened"),
            ("irys.rocksdb.block_cache_data_miss", "Block-cache data misses since this submodule database opened"),
            ("irys.rocksdb.block_cache_data_hit", "Block-cache data hits since this submodule database opened"),
            ("irys.rocksdb.bytes_read", "Bytes read by Gets since this submodule database opened"),
            ("irys.rocksdb.keys_read", "Keys read since this submodule database opened"),
            ("irys.rocksdb.stall_micros", "Microseconds spent in write stalls since this submodule database opened"),
            ("irys.rocksdb.no_file_opens", "Table and blob file opens since this submodule database opened"),
            ("irys.rocksdb.compact_read_bytes", "Bytes read by compaction since this submodule database opened"),
            ("irys.rocksdb.compact_write_bytes", "Bytes written by compaction since this submodule database opened"),
            ("irys.rocksdb.flush_write_bytes", "Bytes written by flush since this submodule database opened"),
            ("irys.rocksdb.wal_file_synced", "WAL syncs since this submodule database opened"),
            ("irys.rocksdb.wal_syncs", "Synced WAL writes on this submodule database, including backstop syncs"),
            ("irys.rocksdb.wal_backstop_syncs", "WAL syncs from the backstop thread, an explicit group sync, or shutdown"),
            ("irys.rocksdb.wal_file_bytes", "WAL bytes written since this submodule database opened"),
            ("irys.rocksdb.small_file_compactions", "Count-triggered compact_range calls on this submodule database"),
            ("irys.rocksdb.small_file_compact_files_before", "Live SST files counted before each count-triggered compact_range"),
            ("irys.rocksdb.small_file_compact_files_after", "Live SST files counted after each count-triggered compact_range"),
        ] {
            metrics::describe_counter!(name, help);
        }
        metrics::describe_histogram!(
            "irys.rocksdb.write_batch_bytes",
            metrics::Unit::Bytes,
            "Serialized WriteBatch size for one submodule index commit"
        );
    });
}

fn report_shared_resource_metrics(resources: &RocksResources) {
    metrics::gauge!("irys.rocksdb.shared_block_cache_usage_bytes")
        .set(resources.block_cache_usage() as f64);
    metrics::gauge!("irys.rocksdb.shared_block_cache_pinned_bytes")
        .set(resources.block_cache_pinned_usage() as f64);
    metrics::gauge!("irys.rocksdb.shared_block_cache_capacity_bytes")
        .set(resources.block_cache_capacity() as f64);
    metrics::gauge!("irys.rocksdb.shared_write_buffer_usage_bytes")
        .set(resources.write_buffer_usage() as f64);
    metrics::gauge!("irys.rocksdb.shared_write_buffer_capacity_bytes")
        .set(resources.write_buffer_capacity() as f64);
}

fn read_db_u64(db: &DB, name: impl rocksdb::CStrLike) -> Option<u64> {
    match db.property_int_value(name) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "rocksdb property read failed");
            None
        }
    }
}

fn read_cf_u64(db: &DB, cf: &rocksdb::ColumnFamily, name: impl rocksdb::CStrLike) -> Option<u64> {
    match db.property_int_value_cf(cf, name) {
        Ok(value) => value,
        Err(error) => {
            tracing::warn!(%error, "rocksdb column property read failed");
            None
        }
    }
}

fn set_db_gauge(db: &DB, name: impl rocksdb::CStrLike, metric: &'static str, submodule: &str) {
    let Some(value) = read_db_u64(db, name) else {
        return;
    };
    metrics::gauge!(metric, "submodule" => submodule.to_owned()).set(value as f64);
}

fn set_cf_gauge(
    db: &DB,
    cf: &rocksdb::ColumnFamily,
    name: impl rocksdb::CStrLike,
    metric: &'static str,
    submodule: &str,
    family: &str,
) {
    let Some(value) = read_cf_u64(db, cf, name) else {
        return;
    };
    metrics::gauge!(metric, "submodule" => submodule.to_owned(), "cf" => family.to_owned())
        .set(value as f64);
}

fn set_ticker(
    opts: &Options,
    ticker: rocksdb::statistics::Ticker,
    metric: &'static str,
    submodule: &str,
) {
    metrics::counter!(metric, "submodule" => submodule.to_owned())
        .absolute(opts.get_ticker_count(ticker));
}

fn shared_resources_for(
    tuning: RocksTuning,
    passed: Option<Arc<RocksResources>>,
) -> eyre::Result<Option<Arc<RocksResources>>> {
    match passed {
        Some(resources) => Ok(Some(resources)),
        None if tuning.share_resources => Ok(Some(process_rocks_resources()?)),
        None => Ok(None),
    }
}

fn open_db_read_only(path: &Path) -> eyre::Result<DB> {
    let mut db_opts = Options::default();
    db_opts.create_if_missing(false);
    db_opts.create_missing_column_families(false);
    db_opts.set_max_open_files(-1);
    let names = DB::list_cf(&Options::default(), path).wrap_err("list column families")?;
    let families = names
        .into_iter()
        .map(|name| rocksdb::ColumnFamilyDescriptor::new(name, Options::default()));
    // `false`: a WAL from the last write must not fail the read.
    DB::open_cf_descriptors_read_only(&db_opts, path, families, false)
        .wrap_err("open rocksdb submodule index read-only")
}

fn open_db(
    path: &Path,
    tuning: &RocksTuning,
    collect_stats: bool,
    preload_tables: bool,
    resources: Option<&RocksResources>,
    create_missing: bool,
    extra_families: &[String],
) -> eyre::Result<(DB, Option<Arc<Options>>)> {
    let cache = open_cache(tuning, resources);
    let mut db_opts = Options::default();
    // Missing families are created only for a new directory. An existing
    // database lists every family and opens that list, so a family this
    // binary does not know is not a reason for RocksDB to refuse.
    db_opts.create_if_missing(create_missing);
    db_opts.create_missing_column_families(create_missing);
    // Per-database cap on the process pools. RocksDB only raises a pool.
    db_opts.set_max_background_jobs(tuning.background_jobs);
    db_opts.set_bytes_per_sync(1024 * 1024);
    db_opts.set_wal_bytes_per_sync(1024 * 1024);
    db_opts.set_recycle_log_file_num(tuning.recycle_log_file_num);
    db_opts.set_use_fsync(tuning.use_fsync);
    db_opts.set_max_total_wal_size(tuning.max_total_wal_size);
    // -1 keeps every SST reader. A finite cap drops them, and the next Get
    // reloads the footer, index, and filter.
    db_opts.set_max_open_files(-1);
    db_opts.set_max_file_opening_threads(16);
    if preload_tables {
        // Bench only. Skip table properties that only choose compaction inputs.
        db_opts.set_skip_stats_update_on_db_open(true);
    }
    if collect_stats {
        // Tickers only. Timers and histograms stay off.
        db_opts.enable_statistics();
        db_opts.set_statistics_level(rocksdb::statistics::StatsLevel::ExceptHistogramOrTimers);
        db_opts.set_stats_dump_period_sec(0);
        db_opts.set_stats_persist_period_sec(0);
    }
    if let Some(resources) = resources {
        apply_shared_limits(&mut db_opts, resources)?;
    }

    let families = user_column_families(&cache, tuning, extra_families);
    let db = DB::open_cf_descriptors(&db_opts, path, families)
        .wrap_err("open rocksdb submodule index")?;
    let stats = collect_stats.then(|| Arc::new(db_opts));
    Ok((db, stats))
}

fn apply_shared_limits(db_opts: &mut Options, resources: &RocksResources) -> eyre::Result<()> {
    db_opts.set_env(&resources.env);
    // DBImpl reads the manager from the database options. One manager
    // covers every column family and can be shared across databases.
    db_opts.set_write_buffer_manager(&resources.write_buffer);
    let rate = resources.limits.rate_limit_bytes_per_sec;
    if rate > 0 {
        let rate =
            i64::try_from(rate).wrap_err("rocksdb_rate_limit_bytes_per_sec does not fit in i64")?;
        // The binding builds a new limiter on each call and does not return
        // it. One limiter per database is what this open can do. Writes only
        // (flush and compaction). N databases on one disk get N times this rate.
        db_opts.set_ratelimiter(rate, RATE_LIMIT_REFILL_PERIOD_US, RATE_LIMIT_FAIRNESS);
    }
    Ok(())
}

fn open_cache(tuning: &RocksTuning, resources: Option<&RocksResources>) -> rocksdb::Cache {
    match resources {
        Some(resources) => resources.cache.clone(),
        None => block_cache(tuning),
    }
}

fn user_column_families(
    cache: &rocksdb::Cache,
    tuning: &RocksTuning,
    extra_families: &[String],
) -> Vec<rocksdb::ColumnFamilyDescriptor> {
    let mut families: Vec<_> = families()
        .map(|cf| {
            rocksdb::ColumnFamilyDescriptor::new(cf.name(), column_options(cache, cf, tuning))
        })
        .collect();
    // The binding opens "default" with a private 32 MiB cache when this list
    // omits it. That cache would scale with the database count. Give it this
    // open's cache and write buffer instead. The family stays empty.
    families.push(rocksdb::ColumnFamilyDescriptor::new(
        rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
        column_options(cache, Cf::Metadata, tuning),
    ));
    // A family written by a newer binary. No reader or writer in this
    // process uses the handle. Auto compaction stays off so this open does
    // not rewrite that family's SSTs with default table options.
    for name in extra_families {
        let mut opts = Options::default();
        opts.set_disable_auto_compactions(true);
        families.push(rocksdb::ColumnFamilyDescriptor::new(name, opts));
    }
    families
}

#[cfg(any(test, feature = "bench"))]
fn cf_property_u64(db: &DB, handle: &impl rocksdb::AsColumnFamilyRef, name: &str) -> u64 {
    db.property_int_value_cf(handle, name)
        .ok()
        .flatten()
        .unwrap_or(0)
}

#[cfg(any(test, feature = "bench"))]
fn property_u64(db: &DB, name: impl rocksdb::CStrLike) -> eyre::Result<u64> {
    db.property_int_value(name)
        .wrap_err("read rocksdb property")?
        .ok_or_else(|| eyre::eyre!("rocksdb property missing"))
}

fn block_cache(tuning: &RocksTuning) -> rocksdb::Cache {
    let mut opts = rocksdb::LruCacheOptions::default();
    opts.set_capacity(tuning.block_cache_bytes);
    // `-1` is the RocksDB default: at most 64 shards. `0` is one shard.
    opts.set_num_shard_bits(tuning.cache_shard_bits);
    rocksdb::Cache::new_lru_cache_opts(&opts)
}

fn column_options(cache: &rocksdb::Cache, cf: Cf, tuning: &RocksTuning) -> Options {
    let mut table = BlockBasedOptions::default();
    table.set_block_size(tuning.block_bytes);
    // Full filter, 10 bits. `false` is not a block-based filter.
    // Only miss families pay: a seek of a known key never consults a bloom.
    let bloom = cf.uses_bloom(tuning);
    if bloom {
        table.set_bloom_filter(10.0, false);
    }
    // The seek is the 32-byte prefix. A whole-key bloom stores hash‖offset
    // and cannot answer it, so `whole_key_filtering` is off. A full scan
    // sets `total_order_seek`. A prefix seek sets `prefix_same_as_start`,
    // which is what consults this bloom.
    if matches!(cf, Cf::DataRoots | Cf::Content) {
        table.set_whole_key_filtering(false);
    }
    if tuning.partition_filters {
        table.set_index_type(BlockBasedIndexType::TwoLevelIndexSearch);
        // Partitioned filters require a filter policy. The two-level index
        // stays either way: it is the index, not the bloom.
        if bloom {
            table.set_partition_filters(true);
        }
        table.set_pin_top_level_index_and_filter(true);
    }
    table.set_cache_index_and_filter_blocks(true);
    table.set_pin_l0_filter_and_index_blocks_in_cache(true);
    table.set_block_cache(cache);

    let compression = if tuning.compress {
        DBCompressionType::Lz4
    } else {
        DBCompressionType::None
    };
    let mut opts = Options::default();
    opts.set_block_based_table_factory(&table);
    if matches!(cf, Cf::DataRoots | Cf::Content) {
        opts.set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(32));
        opts.set_memtable_whole_key_filtering(false);
    }
    // Keep one prefix memtable bloom per database. Each one reserves memory
    // up front; the content family is retired, while data-commitment seeks are live.
    if matches!(cf, Cf::DataRoots) {
        opts.set_memtable_prefix_bloom_ratio(0.1);
    }
    opts.set_compression_type(compression);
    // Leveled sizing. Universal compaction ignores this flag.
    opts.set_level_compaction_dynamic_level_bytes(true);
    opts.set_compaction_style(if tuning.universal {
        DBCompactionStyle::Universal
    } else {
        DBCompactionStyle::Level
    });
    opts.set_target_file_size_base(tuning.target_file_bytes);
    opts.set_compaction_readahead_size(2 * 1024 * 1024);
    // Reads stay buffered. The bench drops those pages with fadvise.
    opts.set_use_direct_io_for_flush_and_compaction(tuning.direct_io);
    opts.set_write_buffer_size(64 * 1024 * 1024);
    opts.set_max_write_buffer_number(2);
    if cf.uses_blobs() {
        // One cache for SST blocks and for any blob file this family still
        // has. New inline values do not get a second cache.
        opts.set_blob_cache(cache);
        opts.set_blob_compaction_readahead_size(2 * 1024 * 1024);
        if tuning.blobs {
            opts.set_enable_blob_files(true);
            opts.set_min_blob_size(BLOB_MIN_BYTES);
            opts.set_blob_file_size(256 * 1024 * 1024);
            opts.set_blob_compression_type(compression);
            opts.set_enable_blob_gc(true);
        } else {
            // New values stay in the SST. GC still inlines an old blob file.
            opts.set_enable_blob_files(false);
            opts.set_enable_blob_gc(true);
            opts.set_blob_gc_age_cutoff(LEGACY_BLOB_GC_AGE_CUTOFF);
        }
    }
    #[cfg(test)]
    if OPEN_DISABLE_AUTO_COMPACTION.with(std::cell::Cell::get) {
        // A normal open compacts and inlines a blob SST. Tests that must
        // read the blob file set this first. Manual compaction still runs.
        opts.set_disable_auto_compactions(true);
    }
    opts
}

#[cfg(test)]
thread_local! {
    static OPEN_DISABLE_AUTO_COMPACTION: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

/// Parent directory for a sibling close-scratch marker.
fn close_scratch_parent(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    }
}

/// Refuse open while an interrupted close-scratch from an earlier release still
/// has a parked sibling directory.
///
/// The marker `.{name}.close-scratch-marker` names the parked scratch sibling.
/// Opening either the target directory or the parked scratch itself is refused.
fn refuse_unresolved_close_scratch(path: &Path) -> eyre::Result<()> {
    let parent = close_scratch_parent(path);
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let marker = parent.join(format!(".{name}.close-scratch-marker"));
    if marker.is_file() {
        let named = fs::read_to_string(&marker).unwrap_or_default();
        let named = named.trim();
        let scratch = if named.is_empty() {
            marker.display().to_string()
        } else {
            parent.join(named).display().to_string()
        };
        eyre::bail!(
            "rocksdb directory {} has an unresolved close scratch {scratch}. The index bytes are in that sibling, or still in this directory when the sibling is absent. Refusing to open this directory until the scratch is restored.",
            path.display()
        );
    }
    if !parent.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(parent).wrap_err("read parent for a close scratch marker")? {
        let entry = entry.wrap_err("read parent for a close scratch marker")?;
        let file_name = entry.file_name();
        let file_name = file_name.to_string_lossy();
        if !file_name.ends_with(".close-scratch-marker") {
            continue;
        }
        let text = fs::read_to_string(entry.path()).unwrap_or_default();
        if text.trim() == name {
            eyre::bail!(
                "rocksdb directory {} is the close scratch {} named by {}. Refusing to open it.",
                path.display(),
                path.display(),
                entry.path().display()
            );
        }
    }
    Ok(())
}

/// A non-empty directory without SCHEMA is not a new database.
///
/// `CONVERTING` is an unfinished conversion. `CURRENT` without that file is
/// a first open that crashed before the marker. A directory that already has
/// the RocksDB v1 marker is complete only when `CURRENT` is a file.
/// `CONVERTING` beside both is the crash after the marker and before the
/// sentinel is removed, and open continues. That marker without CURRENT is
/// an unrestored manifest pointer, not a new database. Any other marker is
/// an unrecognised layout.
fn refuse_incomplete_directory(path: &Path) -> eyre::Result<()> {
    if path.join(SCHEMA_FILE).exists() {
        refuse_schema_without_current(path)?;
        return Ok(());
    }
    if !directory_has_entries(path)? {
        return Ok(());
    }
    let converting = path.join("CONVERTING").is_file();
    let current = path.join("CURRENT").is_file();
    if current && !converting {
        eyre::bail!(
            "submodule index {} has CURRENT but no SCHEMA marker and no CONVERTING sentinel. A first open crashed after RocksDB created its files and before the marker was written. Delete this directory and start the node again.",
            path.display()
        );
    }
    eyre::bail!(
        "submodule index {} has no SCHEMA marker, so the directory is incomplete. Delete this directory and reset the storage module. Do not start the node on it.",
        path.display()
    );
}

/// SCHEMA is written after CURRENT. A directory that has the RocksDB v1
/// marker and no CURRENT file is not empty, and `create_if_missing` would
/// replace the manifest with an empty database. A different marker is left
/// for the layout check.
fn refuse_schema_without_current(path: &Path) -> eyre::Result<()> {
    let marker = path.join(SCHEMA_FILE);
    if !marker.is_file() || path.join("CURRENT").is_file() {
        return Ok(());
    }
    let text = fs::read_to_string(&marker).wrap_err("read schema marker")?;
    if text != SUBMODULE_SCHEMA_ROCKS_V1 {
        return Ok(());
    }
    eyre::bail!(
        "submodule index {} has a SCHEMA marker and no CURRENT file. The directory is not a new database. Restore CURRENT. This open does not create an empty index.",
        path.display()
    )
}

fn directory_has_entries(path: &Path) -> eyre::Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    if !path.is_dir() {
        return Ok(true);
    }
    Ok(fs::read_dir(path)
        .wrap_err("read rocksdb directory")?
        .next()
        .is_some())
}

/// Verify an existing SCHEMA marker is RocksDB v1. An empty directory has none.
///
/// Any other marker is refused. This open does not rewrite it.
fn check_schema_marker(path: &Path) -> eyre::Result<()> {
    let marker = path.join(SCHEMA_FILE);
    if !marker.exists() {
        return Ok(());
    }
    let text = fs::read_to_string(&marker).wrap_err("read schema marker")?;
    if text != SUBMODULE_SCHEMA_ROCKS_V1 {
        eyre::bail!("{}", unrecognised_rocks_layout(&text));
    }
    Ok(())
}

/// Writes SCHEMA via a temp file and a rename, after the bytes are synced.
fn write_schema_marker_file(dir: &Path, text: &str) -> eyre::Result<()> {
    let tmp = dir.join("SCHEMA.tmp");
    let final_path = dir.join(SCHEMA_FILE);
    {
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)
            .wrap_err("create schema marker")?;
        file.write_all(text.as_bytes())
            .wrap_err("write schema marker")?;
        file.sync_all().wrap_err("sync schema marker")?;
    }
    fs::rename(&tmp, &final_path).wrap_err("rename schema marker")?;
    // Without a durable SCHEMA dirent, reopen refuses CURRENT as incomplete.
    sync_dir(dir)
}

/// Families on an existing database, and the names this binary does not use.
///
/// `CURRENT` means the directory is not new. Every RocksDB v1 family must
/// already be there. Creating a missing one would hide lost rows. Families
/// that are not in this binary are returned so open can pass them to
/// RocksDB. They are not read or written.
fn existing_unknown_families(path: &Path) -> eyre::Result<Vec<String>> {
    if !path.join("CURRENT").is_file() {
        return Ok(Vec::new());
    }
    let names = DB::list_cf(&Options::default(), path).wrap_err("list column families")?;
    let mut missing = Vec::new();
    for cf in families() {
        let name = cf.name();
        if !names.iter().any(|found| found == name) {
            missing.push(name);
        }
    }
    if !missing.is_empty() {
        eyre::bail!(
            "submodule index {} is missing column family {}. This open does not create it empty. Restore the directory or reset the storage module.",
            path.display(),
            missing.join(", ")
        );
    }
    let mut unknown = Vec::new();
    for name in names {
        if name == rocksdb::DEFAULT_COLUMN_FAMILY_NAME {
            continue;
        }
        if families().any(|cf| cf.name() == name) {
            continue;
        }
        unknown.push(name);
    }
    Ok(unknown)
}

/// A prefix extractor on an unknown family is not recoverable here.
///
/// Writable recovery flushes any WAL tail into an L0 SST using the options
/// passed to this open. Default table options have no prefix extractor.
/// `nullptr` and a missing key are the families this process may open.
/// Read-only open does not flush, so it does not call this.
fn refuse_unknown_prefix_extractor(path: &Path, unknown: &[String]) -> eyre::Result<()> {
    if unknown.is_empty() {
        return Ok(());
    }
    let opts = latest_options_text(path)?;
    for name in unknown {
        match cf_options_value(&opts, name, "prefix_extractor").as_deref() {
            None | Some("nullptr") => {}
            Some(extractor) => {
                eyre::bail!(
                    "submodule index {} has column family {name} with prefix extractor {extractor}. A writable open would recover that family's WAL with default table options and drop the extractor. This open does not rewrite it.",
                    path.display()
                );
            }
        }
    }
    Ok(())
}

fn latest_options_text(path: &Path) -> eyre::Result<String> {
    let mut newest: Option<(u64, PathBuf)> = None;
    for entry in fs::read_dir(path).wrap_err("read rocksdb directory")? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name
            .to_string_lossy()
            .strip_prefix("OPTIONS-")
            .and_then(|rest| rest.parse::<u64>().ok())
        else {
            continue;
        };
        if newest.as_ref().is_none_or(|(seen, _)| number > *seen) {
            newest = Some((number, entry.path()));
        }
    }
    let (_, file) = newest.ok_or_else(|| {
        eyre::eyre!(
            "submodule index {} has an unknown column family and no OPTIONS file. This open does not recover it with default table options.",
            path.display()
        )
    })?;
    fs::read_to_string(file).wrap_err("read rocksdb OPTIONS")
}

fn cf_options_value(opts: &str, cf: &str, key: &str) -> Option<String> {
    let header = format!("[CFOptions \"{cf}\"]");
    let start = opts.find(&header)? + header.len();
    let rest = &opts[start..];
    let section = match rest.find("\n[") {
        Some(end) => &rest[..end],
        None => rest,
    };
    let prefix = format!("{key}=");
    section
        .lines()
        .find_map(|line| line.trim().strip_prefix(&prefix).map(ToString::to_string))
}

fn log_unknown_families(path: &Path, unknown: &[String]) {
    if unknown.is_empty() {
        return;
    }
    tracing::info!(
        path = %path.display(),
        families = %unknown.join(","),
        "opening column families this binary does not use; auto compaction is off, and they are not read or written"
    );
}

/// Result of inspecting a closed submodule's RocksDB chunk-interval labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadOnlyChunkLabels {
    /// Directory is absent or pre-migration (chunk-interval authority bit unset).
    LegacyNotMigrated,
    /// RocksDB is authoritative for chunk intervals; `has_labels` is `true` if
    /// any stored interval has a label other than `Uninitialized`.
    Migrated { has_labels: bool },
}

/// Incompatible feature bit 0: chunk-type intervals live in RocksDB
/// (`Cf::Metadata`, prefix `b'I'`) and RocksDB is the sole authority for chunk
/// labels. Older binaries that do not understand this bit refuse to open the
/// directory instead of consulting a stale or removed `intervals.json`.
pub const ROCKS_V1_INCOMPAT_CHUNK_INTERVALS: u64 = 1 << 0;

/// RocksDB v1 feature bits. A later change that old binaries can ignore sets a
/// `compat` or `ro_compat` bit and keeps this marker. A change to an existing
/// key or value layout, width, endianness, or meaning needs a new schema marker.
const FEATURE_FLAGS_LEN: usize = 24;
const ROCKS_V1_COMPAT_BITS: u64 = 0;
const ROCKS_V1_RO_COMPAT_BITS: u64 = 0;
const ROCKS_V1_INCOMPAT_BITS: u64 = ROCKS_V1_INCOMPAT_CHUNK_INTERVALS;

struct FeatureBits {
    compat: u64,
    ro_compat: u64,
    incompat: u64,
}

fn encode_feature_flags(flags: &FeatureBits) -> [u8; FEATURE_FLAGS_LEN] {
    let mut bytes = [0_u8; FEATURE_FLAGS_LEN];
    bytes[0..8].copy_from_slice(&flags.compat.to_le_bytes());
    bytes[8..16].copy_from_slice(&flags.ro_compat.to_le_bytes());
    bytes[16..24].copy_from_slice(&flags.incompat.to_le_bytes());
    bytes
}

fn u64_le_at(bytes: &[u8], at: usize) -> u64 {
    let mut buf = [0_u8; 8];
    buf.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(buf)
}

fn parse_feature_flags(bytes: &[u8]) -> eyre::Result<FeatureBits> {
    if bytes.len() != FEATURE_FLAGS_LEN {
        eyre::bail!(
            "feature flags are {FEATURE_FLAGS_LEN} bytes, found {}",
            bytes.len()
        );
    }
    Ok(FeatureBits {
        compat: u64_le_at(bytes, 0),
        ro_compat: u64_le_at(bytes, 8),
        incompat: u64_le_at(bytes, 16),
    })
}

fn feature_bit_list(bits: u64) -> String {
    let mut names = Vec::new();
    let mut rest = bits;
    let mut index = 0_u32;
    while rest != 0 {
        if rest & 1 == 1 {
            names.push(index.to_string());
        }
        rest >>= 1;
        index = index.saturating_add(1);
    }
    format!("{} ({bits:#x})", names.join(", "))
}

fn unknown_feature_bits(stored: u64, known: u64) -> u64 {
    stored & !known
}

fn refuse_unknown_feature_bits(
    path: &Path,
    flags: &FeatureBits,
    writable: bool,
) -> eyre::Result<()> {
    let incompat = unknown_feature_bits(flags.incompat, ROCKS_V1_INCOMPAT_BITS);
    if incompat != 0 {
        eyre::bail!(
            "submodule index {} has incompatible feature bits {}. This binary is too old.",
            path.display(),
            feature_bit_list(incompat)
        );
    }
    let ro_compat = unknown_feature_bits(flags.ro_compat, ROCKS_V1_RO_COMPAT_BITS);
    if writable && ro_compat != 0 {
        eyre::bail!(
            "submodule index {} has read-only compatible feature bits {}. This binary is too old for a writable open.",
            path.display(),
            feature_bit_list(ro_compat)
        );
    }
    // Unknown compat bits stay stored and do not change this open.
    let _compat = unknown_feature_bits(flags.compat, ROCKS_V1_COMPAT_BITS);
    Ok(())
}

/// Refuse flags or a schema row this binary must not rewrite, before `DB::open`.
///
/// No `CURRENT` means a new directory: there is no log to flush. A present
/// row is checked with writable rules (`ro_compat` refuses). An absent row
/// stays absent until the writable open stamps it.
fn refuse_unwritable_recovery(path: &Path) -> eyre::Result<()> {
    if !path.join("CURRENT").is_file() {
        return Ok(());
    }
    let db = open_db_read_only(path)?;
    if let Some(flags) = read_feature_flags(&db)? {
        refuse_unknown_feature_bits(path, &flags, true)?;
    }
    refuse_present_schema_row(&db)?;
    // Refuse data rows keyed by the data root before the writable open
    // flushes recovery, so the refused directory keeps its files.
    if read_schema_row(&db)?.as_deref() == Some(SUBMODULE_SCHEMA_ROCKS_V1.as_bytes())
        && rocks_has_data_rows(&db)?
    {
        eyre::bail!("{}", super::tables::data_root_keyed_index(path));
    }
    Ok(())
}

fn read_schema_row(db: &DB) -> eyre::Result<Option<Vec<u8>>> {
    let handle = cf_handle(db, Cf::Metadata)?;
    let key = encode_key(MetadataKey::DBSchemaVersion);
    db.get_cf(&handle, &key).wrap_err("read schema row")
}

fn read_feature_flags(db: &DB) -> eyre::Result<Option<FeatureBits>> {
    let handle = cf_handle(db, Cf::Metadata)?;
    let key = encode_key(MetadataKey::FeatureFlags);
    match db.get_cf(&handle, &key).wrap_err("read feature flags")? {
        Some(bytes) => Ok(Some(parse_feature_flags(&bytes)?)),
        None => Ok(None),
    }
}

/// The current row and the data-root keyed row are read. A writable open
/// upgrades or refuses the data-root keyed row after recovery.
fn refuse_present_schema_row(db: &DB) -> eyre::Result<()> {
    let handle = cf_handle(db, Cf::Metadata)?;
    let key = encode_key(MetadataKey::DBSchemaVersion);
    match db.get_cf(&handle, &key).wrap_err("read schema row")? {
        Some(found)
            if found.as_slice() == SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes()
                || found.as_slice() == SUBMODULE_SCHEMA_ROCKS_V1.as_bytes() =>
        {
            Ok(())
        }
        Some(found) => eyre::bail!(
            "{}",
            unrecognised_rocks_layout(&String::from_utf8_lossy(&found))
        ),
        None => Ok(()),
    }
}

/// Stamp 24 zero bytes when the row is absent on a writable open.
///
/// A present row is checked and left as stored.
fn ensure_feature_flags(db: &DB, path: &Path, writable: bool) -> eyre::Result<()> {
    match read_feature_flags(db)? {
        Some(flags) => refuse_unknown_feature_bits(path, &flags, writable),
        None if writable => {
            let handle = cf_handle(db, Cf::Metadata)?;
            let key = encode_key(MetadataKey::FeatureFlags);
            let mut batch = WriteBatch::new();
            batch.put_cf(&handle, key, [0_u8; FEATURE_FLAGS_LEN]);
            db.write_opt(batch, &write_opts(true, false))
                .wrap_err("write feature flags")
        }
        None => Ok(()),
    }
}

fn ensure_schema_row(db: &DB, path: &Path) -> eyre::Result<()> {
    upgrade_data_root_keyed_row(db, path)?;
    write_schema_row(db)
}

/// A [`SUBMODULE_SCHEMA_ROCKS_V1`] row keys placements by the data root.
///
/// With no data rows the index holds only entropy checksums and metadata,
/// which do not depend on the key, so the row becomes
/// [`SUBMODULE_SCHEMA_ROCKS_ROW`] and every row stays. With data rows the
/// open is refused: they cannot be re-keyed here, so the network must reset.
/// The SCHEMA file keeps its text.
fn upgrade_data_root_keyed_row(db: &DB, path: &Path) -> eyre::Result<()> {
    if read_schema_row(db)?.as_deref() != Some(SUBMODULE_SCHEMA_ROCKS_V1.as_bytes()) {
        return Ok(());
    }
    if rocks_has_data_rows(db)? {
        eyre::bail!("{}", super::tables::data_root_keyed_index(path));
    }
    let handle = cf_handle(db, Cf::Metadata)?;
    let key = encode_key(MetadataKey::DBSchemaVersion);
    let mut batch = WriteBatch::new();
    batch.put_cf(&handle, key, SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes());
    db.write_opt(batch, &write_opts(true, false))
        .wrap_err("write schema row")?;
    tracing::info!(
        path = %path.display(),
        "submodule index had no data rows; schema row upgraded to data commitment keys"
    );
    Ok(())
}

/// `true` when any family holds a placement, a data-commitment row, a pending
/// body job, a row of the retired content-hash family, or an offset row with
/// a data proof.
///
/// Checksum-only offset rows are packed entropy. They do not count.
fn rocks_has_data_rows(db: &DB) -> eyre::Result<bool> {
    for cf in [Cf::Interval, Cf::DataRoots, Cf::Pending, Cf::Content] {
        let handle = cf_handle(db, cf)?;
        let mut iter = db.raw_iterator_cf_opt(&handle, full_scan_options());
        iter.seek_to_first();
        if iter.valid() {
            return Ok(true);
        }
        iter.status().wrap_err("scan for data rows")?;
    }
    let handle = cf_handle(db, Cf::OffsetMeta)?;
    for item in db.iterator_cf_opt(&handle, full_scan_options(), IteratorMode::Start) {
        let (_key, value) = item.wrap_err("scan offset rows for data proofs")?;
        if stored_offset_meta(&value)?.proof.is_some() {
            return Ok(true);
        }
    }
    Ok(false)
}

fn write_schema_row(db: &DB) -> eyre::Result<()> {
    let handle = cf_handle(db, Cf::Metadata)?;
    let key = encode_key(MetadataKey::DBSchemaVersion);
    let expected = SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes();
    match db.get_cf(&handle, &key).wrap_err("read schema row")? {
        Some(found) if found == expected => Ok(()),
        Some(found) => eyre::bail!(
            "{}",
            unrecognised_rocks_layout(&String::from_utf8_lossy(&found))
        ),
        None => {
            let mut batch = WriteBatch::new();
            batch.put_cf(&handle, key, expected);
            db.write_opt(batch, &write_opts(true, false))
                .wrap_err("write schema row")
        }
    }
}

/// Clear any stale pre-upgrade rows left in the retired `PendingBodyMigrations`
/// column family on a writable open.
///
/// No-op when the family is already empty so steady-state opens do zero writes.
/// Read-only opens never call this.
fn clear_retired_pending_body_migrations(db: &DB, path: &Path) -> eyre::Result<()> {
    let handle = cf_handle(db, Cf::Pending)?;
    let end = {
        let mut iter = db.raw_iterator_cf_opt(&handle, full_scan_options());
        iter.seek_to_last();
        let last = iter.key().map(ToOwned::to_owned);
        iter.status()
            .wrap_err("scan retired PendingBodyMigrations column family")?;
        let Some(mut last_key) = last else {
            return Ok(());
        };
        // Bytewise comparator sorts `last_key || 0x00` strictly after `last_key`,
        // so `[b"", end)` covers every existing key regardless of key width.
        last_key.push(0);
        last_key
    };
    let mut batch = WriteBatch::new();
    batch.delete_range_cf(&handle, Vec::<u8>::new(), end);
    db.write_opt(batch, &write_opts(true, false))
        .wrap_err("clear retired PendingBodyMigrations column family")?;
    tracing::info!(
        path = %path.display(),
        "cleared stale pre-upgrade rows from retired PendingBodyMigrations column family"
    );
    Ok(())
}

/// `sync` is ignored when the WAL is off. A disabled WAL has nothing to sync.
fn write_opts(sync: bool, disable_wal: bool) -> WriteOptions {
    let mut opts = WriteOptions::default();
    opts.disable_wal(disable_wal);
    opts.set_sync(sync && !disable_wal);
    opts
}

fn sync_dir(dir: &Path) -> eyre::Result<()> {
    fs::File::open(dir)
        .wrap_err("open rocksdb directory")?
        .sync_all()
        .wrap_err("sync rocksdb directory")
}

fn families() -> impl Iterator<Item = Cf> {
    Cf::ALL.into_iter()
}

/// Counters a bench step can subtract. Stall time, flush count, WAL syncs,
/// and small-file compact counts are cumulative. Pending compaction bytes
/// and running flushes are gauges.
#[cfg(any(test, feature = "bench"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RocksIngestStats {
    pub write_stall_micros: u64,
    pub pending_compaction_bytes: u64,
    pub flushes: u64,
    pub running_flushes: u64,
    /// Synced WAL writes since open, including backstop syncs.
    pub wal_syncs: u64,
    /// Backstop, explicit group sync, and shutdown WAL syncs since open.
    pub wal_backstop_syncs: u64,
    /// Count-triggered `compact_range` calls since open.
    pub small_file_compactions: u64,
    /// Live SST files counted before each of those calls, summed.
    pub small_file_compact_files_before: u64,
    /// Live SST files counted after each of those calls, summed.
    pub small_file_compact_files_after: u64,
}

#[cfg(any(test, feature = "bench"))]
fn int_property_cf(db: &DB, handle: &rocksdb::ColumnFamily, name: &str) -> eyre::Result<u64> {
    db.property_int_value_cf(handle, name)
        .map_err(|error| eyre::eyre!("{name}: {error}"))
        .map(|value| value.unwrap_or(0))
}

/// Flush jobs since open for one column family.
///
/// RocksDB 10.4 prints them as the `High` priority `Comp(cnt)` in
/// `cfstats-no-file-histogram`. A missing `High` row means no flush job
/// has finished. A `High` row that is not the compaction table is an error:
/// treating it as zero would hide a format change the same way a missing
/// integer property did.
#[cfg(any(test, feature = "bench"))]
fn flush_jobs_cf(db: &DB, handle: &impl rocksdb::AsColumnFamilyRef) -> eyre::Result<u64> {
    const NAME: &str = "rocksdb.cfstats-no-file-histogram";
    let stats = db
        .property_value_cf(handle, NAME)
        .map_err(|error| eyre::eyre!("{NAME}: {error}"))?
        .ok_or_else(|| eyre::eyre!("{NAME} returned no value"))?;
    parse_high_priority_flush_count(&stats)
}

#[cfg(any(test, feature = "bench"))]
fn parse_high_priority_flush_count(stats: &str) -> eyre::Result<u64> {
    // `PrintLevelStats` order, split on whitespace. The size column is
    // `BytesToHumanString` (`"0.00 KB"`), so it is two tokens. `Comp(cnt)`
    // is the next token after the thirteen numeric columns that follow.
    const COMP_COUNT_AFTER_FILES: usize = 15;
    let mut total = 0_u64;
    for line in stats.lines() {
        let mut tokens = line.split_whitespace();
        let Some(name) = tokens.next() else {
            continue;
        };
        if name != "High" {
            continue;
        }
        let Some(files) = tokens.next() else {
            continue;
        };
        if !files.contains('/') {
            continue;
        }
        let Some(count) = tokens.nth(COMP_COUNT_AFTER_FILES) else {
            eyre::bail!("rocksdb cfstats high-priority line has no flush count: {line}");
        };
        let count = count.parse::<u64>().map_err(|_| {
            eyre::eyre!("rocksdb cfstats high-priority flush count is not an integer: {line}")
        })?;
        total = total.saturating_add(count);
    }
    Ok(total)
}

/// `rocksdb.dbstats` prints cumulative stall time as `HH:MM:SS.mmm H:M:S`.
#[cfg(any(test, feature = "bench"))]
fn parse_cumulative_stall_micros(stats: &str) -> Option<u64> {
    let line = stats
        .lines()
        .find(|line| line.starts_with("Cumulative stall:"))?;
    let stamp = line
        .trim_start_matches("Cumulative stall:")
        .split_whitespace()
        .next()?;
    parse_hms_micros(stamp)
}

#[cfg(any(test, feature = "bench"))]
fn parse_hms_micros(stamp: &str) -> Option<u64> {
    let (hours, rest) = stamp.split_once(':')?;
    let (mins, secs) = rest.split_once(':')?;
    let (whole, frac) = secs.split_once('.')?;
    if frac.len() != 3 {
        return None;
    }
    let hours: u64 = hours.parse().ok()?;
    let mins: u64 = mins.parse().ok()?;
    let whole: u64 = whole.parse().ok()?;
    let millis: u64 = frac.parse().ok()?;
    Some(
        hours.saturating_mul(3_600_000_000)
            + mins.saturating_mul(60_000_000)
            + whole.saturating_mul(1_000_000)
            + millis.saturating_mul(1_000),
    )
}

fn cf_handle(db: &DB, cf: Cf) -> eyre::Result<&rocksdb::ColumnFamily> {
    db.cf_handle(cf.name())
        .ok_or_else(|| eyre::eyre!("missing column family {}", cf.name()))
}

fn encode_key<K: Encode>(key: K) -> Vec<u8> {
    key.encode().as_ref().to_vec()
}

/// Exclusive end of an inclusive offset span. `DeleteRange` is half-open.
///
/// The offset past `u32::MAX` is the 4-byte max key plus a trailing zero.
/// The bytewise comparator sorts that longer key after every 4-byte offset.
fn exclusive_end_key(end: PartitionChunkOffset) -> Vec<u8> {
    match end.0.checked_add(1) {
        Some(next) => encode_key(PartitionChunkOffset(next)),
        None => {
            let mut key = encode_key(end);
            key.push(0);
            key
        }
    }
}

/// `true` when `key` is past the inclusive span `[_, end]`.
///
/// A key that is not 4 bytes still belongs to the span when it sorts before
/// the exclusive end. That is not the end of the scan: `DeleteRange` would
/// remove later offset rows, and a read would return a short vector.
fn offset_key_ends_span(key: &[u8], end: PartitionChunkOffset) -> eyre::Result<bool> {
    match PartitionChunkOffset::decode(key) {
        Ok(offset) => Ok(offset > end),
        Err(_) if key >= exclusive_end_key(end).as_slice() => Ok(true),
        Err(err) => Err(eyre::eyre!(
            "ChunkMetaByOffset key of {} bytes is inside the span and is not an offset: {err}",
            key.len()
        )),
    }
}

/// Exclusive end of every key in `cf`.
///
/// Offset families use a 4-byte big-endian key. Data-commitment and content keys
/// are 36 bytes. The extra `0` sorts after the all-`0xFF` key of that width,
/// so the half-open range covers the last key. `clear` does not range-delete
/// `Metadata`.
fn full_cf_end(cf: Cf) -> Vec<u8> {
    match cf {
        Cf::OffsetMeta | Cf::Pending | Cf::Interval => {
            exclusive_end_key(PartitionChunkOffset(u32::MAX))
        }
        Cf::DataRoots | Cf::Content | Cf::Metadata => {
            // Data-commitment keys and content-hash keys are 36 bytes. A 32-byte
            // end sorts before them.
            let mut key = vec![0xFF; 36];
            key.push(0);
            key
        }
    }
}

/// Scan every key. A prefix extractor would otherwise stop `Next` at the
/// first prefix, and a full clear would skip its `DeleteRange`.
fn full_scan_options() -> ReadOptions {
    let mut opts = ReadOptions::default();
    opts.fill_cache(false);
    opts.set_total_order_seek(true);
    opts
}

/// Offset value is the versioned record from `encode_offset_meta`.
fn stored_offset_meta(bytes: &[u8]) -> eyre::Result<OffsetMeta> {
    records::decode_offset_meta(bytes)
}

/// `true` when the family has a key. Does not read the value.
fn cf_has_key(db: &DB, snap: &rocksdb::Snapshot<'_>, cf: Cf) -> eyre::Result<bool> {
    let handle = cf_handle(db, cf)?;
    let mut iter = snap.raw_iterator_cf_opt(&handle, full_scan_options());
    iter.seek_to_first();
    let present = iter.key().is_some();
    iter.status().wrap_err("seek column family")?;
    Ok(present)
}

/// One synced delete covers at most this many offsets. Callers publish the
/// non-`Data` interval image before the delete. Open drops rows that remain
/// under a non-`Data` interval, so a crash between these commits leaves a
/// cleared prefix.
pub const DELETE_SUBRANGE_OFFSETS: u32 = 65_536;

/// Inclusive sub-spans of at most [`DELETE_SUBRANGE_OFFSETS`] offsets.
///
/// No forward span yields nothing. One coalesced span that was split and
/// holds no row also yields nothing: one iterator per piece would not write.
fn presence_subspans(
    store: &RocksSubmoduleStore,
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> eyre::Result<Vec<(PartitionChunkOffset, PartitionChunkOffset)>> {
    let pieces = offset_subspans(ranges);
    if pieces.len() <= 1 || !contiguous_pieces(&pieces) {
        return Ok(pieces);
    }
    let start = pieces[0].0;
    let end = pieces[pieces.len() - 1].1;
    if span_has_offset_row(&store.db, start, end)? {
        Ok(pieces)
    } else {
        Ok(Vec::new())
    }
}

/// Consecutive pieces share one batch while the summed offset count stays
/// within [`DELETE_SUBRANGE_OFFSETS`]. A group is never wider than that.
fn group_presence_pieces(
    pieces: Vec<(PartitionChunkOffset, PartitionChunkOffset)>,
) -> Vec<Vec<(PartitionChunkOffset, PartitionChunkOffset)>> {
    let mut groups = Vec::new();
    let mut group = Vec::new();
    let mut offsets = 0_u32;
    for piece in pieces {
        let width = piece.1.0.saturating_sub(piece.0.0).saturating_add(1);
        if !group.is_empty() && offsets.saturating_add(width) > DELETE_SUBRANGE_OFFSETS {
            groups.push(std::mem::take(&mut group));
            offsets = 0;
        }
        offsets = offsets.saturating_add(width);
        group.push(piece);
    }
    if !group.is_empty() {
        groups.push(group);
    }
    groups
}

fn contiguous_pieces(pieces: &[(PartitionChunkOffset, PartitionChunkOffset)]) -> bool {
    pieces
        .windows(2)
        .all(|pair| pair[0].1.0.checked_add(1) == Some(pair[1].0.0))
}

/// `true` when `[start, end]` holds any offset-meta key. Does not read the value.
fn span_has_offset_row(
    db: &DB,
    start: PartitionChunkOffset,
    end: PartitionChunkOffset,
) -> eyre::Result<bool> {
    if start > end {
        return Ok(false);
    }
    let handle = cf_handle(db, Cf::OffsetMeta)?;
    let snap = db.snapshot();
    let mut opts = full_scan_options();
    opts.set_iterate_upper_bound(exclusive_end_key(end));
    let mut iter = snap.raw_iterator_cf_opt(&handle, opts);
    iter.seek(encode_key(start));
    let present = iter.key().is_some();
    iter.status().wrap_err("seek offset span")?;
    Ok(present)
}

fn offset_subspans(
    ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
) -> Vec<(PartitionChunkOffset, PartitionChunkOffset)> {
    let mut pieces = Vec::new();
    for (start, end) in coalesced_u32_spans(ranges) {
        let mut cursor = start;
        loop {
            let span_end = if end - cursor >= DELETE_SUBRANGE_OFFSETS {
                cursor + (DELETE_SUBRANGE_OFFSETS - 1)
            } else {
                end
            };
            pieces.push((PartitionChunkOffset(cursor), PartitionChunkOffset(span_end)));
            if span_end == end {
                break;
            }
            cursor = span_end + 1;
        }
    }
    pieces
}

/// Point-delete a span that holds at most this many keys.
///
/// A `DeleteRange` is a range tombstone. The next iterator rebuilds the
/// fragment map for every tombstone in the family. Many single-key spans
/// therefore stay point deletes. A dense span is still one `DeleteRange`.
const RANGE_TOMBSTONE_KEY_LIMIT: usize = 64;

/// `true` when `key` is an offset inside one of `ranges`.
///
/// `ranges` is sorted and disjoint (see [`insert_deleted_range`]). A key that
/// is not a 4-byte offset is not hidden. Data-commitment keys are 36 bytes.
fn offset_key_in_ranges(ranges: &[(u32, u32)], key: &[u8]) -> bool {
    let Ok(offset) = PartitionChunkOffset::decode(key) else {
        return false;
    };
    span_of(ranges, offset.0).is_some()
}

/// Index of the coalesced span that contains `offset`.
fn span_of(spans: &[(u32, u32)], offset: u32) -> Option<usize> {
    let idx = spans.partition_point(|(start, _)| *start <= offset);
    idx.checked_sub(1).filter(|&index| spans[index].1 >= offset)
}

/// Insert `[start, end]` and merge anything it touches.
///
/// The vec stays sorted and disjoint, so [`offset_key_in_ranges`] can binary search.
fn insert_deleted_range(ranges: &mut Vec<(u32, u32)>, start: u32, end: u32) {
    if start > end {
        return;
    }
    let mut start = start;
    let mut end = end;
    let index = ranges.partition_point(|(_, span_end)| match span_end.checked_add(1) {
        Some(next) => next < start,
        None => false,
    });
    while index < ranges.len() {
        let (span_start, span_end) = ranges[index];
        let starts_after = match end.checked_add(1) {
            Some(next) => span_start > next,
            None => false,
        };
        if starts_after {
            break;
        }
        if span_start < start {
            start = span_start;
        }
        if span_end > end {
            end = span_end;
        }
        ranges.remove(index);
    }
    ranges.insert(index, (start, end));
}

fn coalesced_u32_spans(ranges: &[(PartitionChunkOffset, PartitionChunkOffset)]) -> Vec<(u32, u32)> {
    coalesce_inclusive_spans(ranges)
        .into_iter()
        .map(|(start, end)| (start.0, end.0))
        .collect()
}

/// Visit keys that fall in `spans`. `visit` returns `Ok(true)` to stop.
///
/// One iterator. A key in a gap seeks to the next span instead of walking
/// that gap. The upper bound is the exclusive end of the last span.
fn scan_offset_spans(
    db: &DB,
    snap: &rocksdb::Snapshot<'_>,
    cf: Cf,
    spans: &[(u32, u32)],
    mut visit: impl FnMut(&[u8], &[u8]) -> eyre::Result<bool>,
) -> eyre::Result<()> {
    if spans.is_empty() {
        return Ok(());
    }
    let handle = cf_handle(db, cf)?;
    let mut opts = full_scan_options();
    opts.set_iterate_upper_bound(exclusive_end_key(PartitionChunkOffset(
        spans[spans.len() - 1].1,
    )));
    let mut iter = snap.raw_iterator_cf_opt(&handle, opts);
    let mut span_index = 0_usize;
    iter.seek(encode_key(PartitionChunkOffset(spans[0].0)));
    while let Some(key) = iter.key() {
        let key_owned = key.to_vec();
        let value_owned = iter.value().unwrap_or(&[]).to_vec();
        let Ok(offset) = PartitionChunkOffset::decode(&key_owned) else {
            iter.next();
            continue;
        };
        while span_index < spans.len() && offset.0 > spans[span_index].1 {
            span_index += 1;
        }
        if span_index >= spans.len() {
            break;
        }
        if offset.0 < spans[span_index].0 {
            iter.seek(encode_key(PartitionChunkOffset(spans[span_index].0)));
            continue;
        }
        if visit(&key_owned, &value_owned)? {
            break;
        }
        iter.next();
    }
    iter.status().wrap_err("scan offset spans")?;
    Ok(())
}

fn row_overlaps_spans(spans: &[(u32, u32)], row_start: u32, row_end: u32) -> bool {
    let idx = spans.partition_point(|(start, _)| *start <= row_end);
    let Some(index) = idx.checked_sub(1) else {
        return false;
    };
    let (span_start, span_end) = spans[index];
    row_start <= span_end && row_end >= span_start
}

fn row_touches_spans(spans: &[(u32, u32)], row_start: u32, row_end: u32) -> bool {
    let idx = spans.partition_point(|(start, _)| *start <= row_start);
    for index in [idx.checked_sub(1), Some(idx)].into_iter().flatten() {
        if index >= spans.len() {
            continue;
        }
        let (span_start, span_end) = spans[index];
        let right = span_end.saturating_add(1);
        if row_start <= right && row_end.saturating_add(1) >= span_start {
            return true;
        }
    }
    false
}

/// Punch every span out of `existing`. `existing` is sorted by start.
///
/// A hole that ends at `u32::MAX` leaves no right remnant. Adjacent rows with
/// the same placement identity merge, including a remnant that touches a
/// neighbor outside the hole.
fn punch_placement_spans(
    existing: &[records::PlacementSpan],
    spans: &[(u32, u32)],
) -> (Vec<u32>, Vec<records::PlacementSpan>) {
    if spans.is_empty() || existing.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut kept = Vec::new();
    let mut span_index = 0_usize;
    for row in existing {
        while span_index < spans.len() && spans[span_index].1 < row.start {
            span_index += 1;
        }
        let mut cursor = row.start;
        let mut local = span_index;
        let mut alive = true;
        while local < spans.len() && spans[local].0 <= row.value.end {
            let (hole_start, hole_end) = spans[local];
            if hole_end < cursor {
                local += 1;
                continue;
            }
            if cursor < hole_start {
                let mut left = *row;
                left.start = cursor;
                left.value.end = hole_start - 1;
                kept.push(left);
            }
            match hole_end.checked_add(1) {
                Some(next) if next <= row.value.end => {
                    cursor = next;
                    local += 1;
                }
                _ => {
                    alive = false;
                    break;
                }
            }
        }
        if alive && cursor <= row.value.end {
            let mut remnant = *row;
            remnant.start = cursor;
            kept.push(remnant);
        }
    }
    records::finish_placement_plan(existing, kept)
}

fn hex_bytes(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[derive(Default)]
struct Overlay {
    maps: [BTreeMap<Vec<u8>, Option<Vec<u8>>>; CF_COUNT],
    cleared: [bool; CF_COUNT],
    /// Chunk-type interval rows (`b'I'..b'J'` in `Cf::Metadata`) cleared via
    /// `DeleteRange` at commit before any subsequent puts in `maps[Metadata]`.
    chunk_intervals_cleared: bool,
    /// Inclusive offset spans removed with `DeleteRange` at commit.
    ///
    /// Only offset-keyed families use this. A put stored after the span is
    /// recorded stays in `maps` and is applied after the tombstone.
    deleted_ranges: [Vec<(u32, u32)>; CF_COUNT],
}

impl Overlay {
    fn hides_db_key(&self, cf: Cf, key: &[u8]) -> bool {
        self.cleared[cf.index()]
            || (matches!(cf, Cf::Metadata)
                && self.chunk_intervals_cleared
                && records::has_chunk_interval_prefix(key))
            || offset_key_in_ranges(&self.deleted_ranges[cf.index()], key)
    }

    fn hides_snapshot_key(&self, cf: Cf, key: &[u8]) -> bool {
        self.maps[cf.index()].contains_key(key) || self.hides_db_key(cf, key)
    }
}

/// Consistent read snapshot of a RocksDB v1 submodule index.
pub struct RocksRead<'a> {
    db: &'a DB,
    snap: &'a rocksdb::Snapshot<'a>,
    overlay: Option<&'a Overlay>,
}

/// Exclusive write batch for a RocksDB v1 submodule index. Reads inside the
/// batch see its own uncommitted writes.
pub struct RocksWrite<'a> {
    db: &'a DB,
    snap: &'a rocksdb::Snapshot<'a>,
    overlay: Overlay,
    /// Leaf bindings seen in this batch. RocksDB v1 does not store them.
    bindings: HashMap<H256, (TxLeafBinding, DataCommitment)>,
    /// Interval starts in this batch that still need a data-commitment info.
    unfilled: Vec<(u32, DataCommitment)>,
    origin: Option<records::PlacementOrigin>,
    /// `true` when `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` is already durable in
    /// `FeatureFlags` (or queued in this batch's overlay).
    chunk_intervals_authority_known: bool,
    /// `true` when this batch queued `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` into
    /// `FeatureFlags` and the store cache must be updated after commit.
    marked_chunk_intervals_authority: bool,
}

impl<'a> RocksWrite<'a> {
    fn rows(&self) -> RocksRead<'_> {
        RocksRead {
            db: self.db,
            snap: self.snap,
            overlay: Some(&self.overlay),
        }
    }

    fn put_bytes(&mut self, cf: Cf, key: &[u8], value: Vec<u8>) {
        self.overlay.maps[cf.index()].insert(key.to_vec(), Some(value));
    }

    /// Replace the offset record. Both fields empty deletes the row.
    fn put_offset_record(
        &mut self,
        offset: PartitionChunkOffset,
        meta: OffsetMeta,
    ) -> eyre::Result<()> {
        let key = encode_key(offset);
        if meta.crc.is_none() && meta.proof.is_none() {
            self.delete(Cf::OffsetMeta, &key);
            return Ok(());
        }
        let bytes = records::encode_offset_meta(&meta)?;
        self.put_bytes(Cf::OffsetMeta, &key, bytes);
        Ok(())
    }

    fn delete(&mut self, cf: Cf, key: &[u8]) {
        self.overlay.maps[cf.index()].insert(key.to_vec(), None);
    }

    fn assign_placement(
        &mut self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
        tx_path_hash: Option<H256>,
    ) -> eyre::Result<()> {
        if start > end {
            return Ok(());
        }
        let existing = self.rows().placement_intervals_touching(start, end)?;
        let next = match tx_path_hash {
            Some(hash) => {
                let (binding, data_commitment) = self.bindings.get(&hash).ok_or_else(|| {
                    eyre::eyre!(
                        "RocksDB v1 interval requires a tx leaf binding in this batch before the interval is written"
                    )
                })?;
                // Two sizes of one root are two commitments. Only the commitment
                // that owns the span may replay it.
                for row in &existing {
                    if row.start <= end.0
                        && row.value.end >= start.0
                        && row.value.data_commitment != data_commitment.0.0
                    {
                        let existing = DataCommitment(H256(row.value.data_commitment));
                        tracing::error!(%start, %end, %existing, incoming = %data_commitment,
                            "refusing placement over a different data commitment");
                        eyre::bail!(
                            "placement [{start}, {end}] for {} overlaps live commitment {existing}",
                            data_commitment
                        );
                    }
                }
                Some(records::fresh_placement(
                    end.0,
                    binding.data_root,
                    *data_commitment,
                    self.origin,
                ))
            }
            None => None,
        };
        let (delete, put) = records::plan_placement(&existing, start.0, end.0, next);
        self.apply_placement_edit(&existing, &delete, &put)
    }

    fn apply_placement_edit(
        &mut self,
        existing: &[records::PlacementSpan],
        delete: &[u32],
        put: &[records::PlacementSpan],
    ) -> eyre::Result<()> {
        let by_start: HashMap<u32, &records::PlacementSpan> =
            existing.iter().map(|row| (row.start, row)).collect();
        let touched: HashSet<u32> = delete
            .iter()
            .copied()
            .chain(put.iter().map(|row| row.start))
            .collect();
        self.unfilled.retain(|(start, _)| !touched.contains(start));
        for start_at in delete {
            if let Some(old) = by_start.get(start_at) {
                self.delete_data_root_point(
                    &DataCommitment(H256(old.value.data_commitment)),
                    *start_at,
                );
            }
            self.delete(Cf::Interval, &encode_key(PartitionChunkOffset(*start_at)));
        }
        for row in put {
            if let Some(old) = by_start.get(&row.start)
                && old.value.data_commitment != row.value.data_commitment
            {
                self.delete_data_root_point(
                    &DataCommitment(H256(old.value.data_commitment)),
                    row.start,
                );
            }
            self.put_bytes(
                Cf::Interval,
                &encode_key(PartitionChunkOffset(row.start)),
                records::encode_placement(&row.value).to_vec(),
            );
            if records::awaits_info(&row.value) {
                self.unfilled
                    .push((row.start, DataCommitment(H256(row.value.data_commitment))));
            } else {
                self.put_data_root_point(row);
            }
        }
        Ok(())
    }

    /// Clear every span in one read of the intervals that touch them.
    fn clear_placement_spans(
        &mut self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<()> {
        let spans = coalesced_u32_spans(ranges);
        if spans.is_empty() {
            return Ok(());
        }
        let existing = self.rows().placements_touching_spans(&spans, false)?;
        let (delete, put) = punch_placement_spans(&existing, &spans);
        self.apply_placement_edit(&existing, &delete, &put)
    }

    fn delete_data_root_point(&mut self, data_commitment: &DataCommitment, start: u32) {
        self.delete(
            Cf::DataRoots,
            &records::data_root_key(data_commitment, start),
        );
    }

    fn put_data_root_point(&mut self, row: &records::PlacementSpan) {
        let value = records::DataRootPlacement::from(row.value);
        self.put_bytes(
            Cf::DataRoots,
            &records::data_root_key(&DataCommitment(H256(row.value.data_commitment)), row.start),
            records::encode_data_root(&value).to_vec(),
        );
    }

    fn reject_empty_info(info: &DataRootInfo) -> eyre::Result<()> {
        if info.data_size == 0 {
            eyre::bail!(
                "RocksDB v1 rejects a data_size of 0; that value marks an unfilled placement"
            );
        }
        Ok(())
    }

    /// Write `info` onto the interval at `start` and its one data-commitment row.
    fn fill_info_at(&mut self, start: u32, info: &DataRootInfo) -> eyre::Result<()> {
        Self::reject_empty_info(info)?;
        let key = encode_key(PartitionChunkOffset(start));
        let Some(bytes) = self.rows().get_raw(Cf::Interval, &key)? else {
            eyre::bail!("RocksDB v1 data-root info at {start} has no interval");
        };
        let mut value = records::decode_placement(&bytes)?;
        if value.data_root != info.data_root.0.0 {
            eyre::bail!(
                "RocksDB v1 data-root info at {start} names data tree root {}, but the interval holds {}",
                info.data_root,
                H256(value.data_root)
            );
        }
        value.tx_start = info.start_offset.0;
        value.data_size = info.data_size;
        self.put_bytes(
            Cf::Interval,
            &key,
            records::encode_placement(&value).to_vec(),
        );
        self.put_data_root_point(&records::PlacementSpan { start, value });
        self.unfilled.retain(|(unfilled, _)| *unfilled != start);
        Ok(())
    }

    fn fill_info(
        &mut self,
        data_commitment: DataCommitment,
        info: &DataRootInfo,
    ) -> eyre::Result<()> {
        Self::reject_empty_info(info)?;
        let starts: Vec<u32> = self
            .unfilled
            .iter()
            .filter(|(_, commitment)| *commitment == data_commitment)
            .map(|(start, _)| *start)
            .collect();
        let start = match starts.as_slice() {
            [start] => *start,
            [] => eyre::bail!(
                "RocksDB v1 has no unfilled placement for data commitment {data_commitment} in this batch"
            ),
            _ => eyre::bail!(
                "RocksDB v1 has more than one unfilled placement for data commitment {data_commitment}; name the interval start"
            ),
        };
        self.fill_info_at(start, info)
    }

    /// Remove inclusive offset keys with one `DeleteRange`.
    ///
    /// The key is a 4-byte big-endian offset, so the byte order matches the
    /// offset order. An empty span writes nothing. This does not read values.
    /// Hash-keyed families are not offset spans: a caller that needs a hash
    /// row reads that value.
    fn delete_offset_range(
        &mut self,
        cf: Cf,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        if start > end {
            return Ok(());
        }
        if !self.rows().offset_range_has_key(cf, start, end)? {
            return Ok(());
        }
        self.remember_deleted_offset_range(cf, start, end);
        Ok(())
    }

    /// Record a `DeleteRange` the commit will emit. Does not seek.
    ///
    /// The caller already knows the span holds a key. An empty span must not
    /// call this: a tombstone over no key still costs the next iterator.
    fn remember_deleted_offset_range(
        &mut self,
        cf: Cf,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) {
        let index = cf.index();
        self.overlay.maps[index].retain(|key, _| !offset_key_in_ranges(&[(start.0, end.0)], key));
        insert_deleted_range(&mut self.overlay.deleted_ranges[index], start.0, end.0);
    }

    /// Commit the overlay as one RocksDB `WriteBatch`.
    ///
    /// Returns `true` when a WAL sync actually ran (`sync && !disable_wal` with
    /// either a non-empty batch or unsynced group-commit writes in the WAL).
    /// An empty batch with no dirty group-commit writes skips `write_opt` so
    /// no-op updates do not pay an unnecessary `fsync`.
    fn commit(
        &self,
        sync: bool,
        disable_wal: bool,
        submodule: &str,
        group: &GroupCommit,
    ) -> eyre::Result<bool> {
        let mut batch = WriteBatch::new();
        for cf in families() {
            let handle = cf_handle(self.db, cf)?;
            // One range tombstone covers the family. A point delete per key
            // would read every value, including blobs, into this batch.
            // Dropping the family is not one batch: a crash can leave it missing.
            if self.overlay.cleared[cf.index()] {
                if cf_has_key(self.db, self.snap, cf)? {
                    // Empty begin sorts before every key. `from` and `to` share one type.
                    batch.delete_range_cf(&handle, Vec::<u8>::new(), full_cf_end(cf));
                }
            } else {
                if matches!(cf, Cf::Metadata) && self.overlay.chunk_intervals_cleared {
                    batch.delete_range_cf(
                        &handle,
                        records::CHUNK_INTERVAL_START.as_slice(),
                        records::CHUNK_INTERVAL_END.as_slice(),
                    );
                }
                for &(start, end) in &self.overlay.deleted_ranges[cf.index()] {
                    batch.delete_range_cf(
                        &handle,
                        encode_key(PartitionChunkOffset(start)),
                        exclusive_end_key(PartitionChunkOffset(end)),
                    );
                }
            }
            for (key, value) in &self.overlay.maps[cf.index()] {
                match value {
                    Some(value) => batch.put_cf(&handle, key, value),
                    None => batch.delete_cf(&handle, key),
                }
            }
        }
        if batch.is_empty() {
            if sync && !disable_wal && group.dirty_generation().is_some() {
                #[cfg(any(test, feature = "test-utils"))]
                if group.take_fail_next_synced_write() {
                    return Err(note_wal_sync_failure(
                        group,
                        submodule,
                        eyre::eyre!(
                            "injected submodule index synced write failure for {submodule}"
                        ),
                    ));
                }
                if let Err(err) = self.db.flush_wal(true) {
                    return Err(latch_wal_write_error(
                        group,
                        disable_wal,
                        submodule,
                        eyre::eyre!("sync submodule index wal: {err}"),
                    ));
                }
                return Ok(true);
            }
            return Ok(false);
        }
        describe_rocks_metrics();
        // Serialized batch size, including the batch header. This is the
        // application batch, which ticker stats do not record.
        metrics::histogram!(
            "irys.rocksdb.write_batch_bytes",
            "submodule" => submodule.to_owned()
        )
        .record(batch.size_in_bytes() as f64);
        // `disable_wal` is the conversion copy. Those rows become durable when
        // the memtables are flushed. `sync` false still appends the WAL. A
        // later synced write or `flush_wal` makes that group durable.
        // The injected failure stands in for `write_opt` returning an error
        // on a synced batch. An unsynced append does not take it.
        #[cfg(any(test, feature = "test-utils"))]
        if sync && !disable_wal && group.take_fail_next_synced_write() {
            return Err(note_wal_sync_failure(
                group,
                submodule,
                eyre::eyre!("injected submodule index synced write failure for {submodule}"),
            ));
        }
        if let Err(err) = self.db.write_opt(batch, &write_opts(sync, disable_wal)) {
            return Err(latch_wal_write_error(
                group,
                disable_wal,
                submodule,
                eyre::eyre!("commit submodule index batch: {err}"),
            ));
        }
        Ok(sync && !disable_wal)
    }
}

impl RocksRead<'_> {
    fn get_raw(&self, cf: Cf, key: &[u8]) -> eyre::Result<Option<Vec<u8>>> {
        if let Some(overlay) = self.overlay {
            if let Some(value) = overlay.maps[cf.index()].get(key) {
                return Ok(value.clone());
            }
            if overlay.hides_db_key(cf, key) {
                return Ok(None);
            }
        }
        let handle = cf_handle(self.db, cf)?;
        self.snap
            .get_cf(&handle, key)
            .wrap_err("read submodule index")
    }

    fn cursor(&self, cf: Cf, start: Option<&[u8]>) -> eyre::Result<MergeCursor<'_>> {
        self.cursor_bounded(cf, start, None)
    }

    /// `upper` is an exclusive key bound. The iterator does not surface it.
    fn cursor_bounded(
        &self,
        cf: Cf,
        start: Option<&[u8]>,
        upper: Option<&[u8]>,
    ) -> eyre::Result<MergeCursor<'_>> {
        // A scan that can cross prefixes must use total order. A lookup for
        // one extracted prefix uses `prefix_cursor` instead.
        // The block cache stays on: data-root reads are hot.
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        self.cursor_with_read_options(cf, start, upper, opts)
    }

    fn prefix_cursor(&self, cf: Cf, prefix: &[u8]) -> eyre::Result<MergeCursor<'_>> {
        let mut opts = ReadOptions::default();
        opts.set_prefix_same_as_start(true);
        self.cursor_with_read_options(cf, Some(prefix), None, opts)
    }

    fn cursor_with_read_options(
        &self,
        cf: Cf,
        start: Option<&[u8]>,
        upper: Option<&[u8]>,
        mut opts: ReadOptions,
    ) -> eyre::Result<MergeCursor<'_>> {
        let handle = cf_handle(self.db, cf)?;
        if let Some(upper) = upper {
            opts.set_iterate_upper_bound(upper);
        }
        let mode = match start {
            Some(key) => IteratorMode::From(key, Direction::Forward),
            None => IteratorMode::Start,
        };
        let hidden = self
            .overlay
            .map(|overlay| overlay.deleted_ranges[cf.index()].clone())
            .unwrap_or_default();
        let hide_chunk_intervals =
            matches!(cf, Cf::Metadata) && self.overlay.is_some_and(|o| o.chunk_intervals_cleared);
        let db =
            self.snap
                .iterator_cf_opt(&handle, opts, mode)
                .filter_map(move |item| match item {
                    Ok((key, _))
                        if offset_key_in_ranges(&hidden, &key)
                            || (hide_chunk_intervals
                                && records::has_chunk_interval_prefix(&key)) =>
                    {
                        None
                    }
                    Ok((key, value)) => Some(Ok((key.into_vec(), value.into_vec()))),
                    Err(err) => Some(Err(eyre::eyre!("{err}"))),
                });
        let cleared = self
            .overlay
            .is_some_and(|overlay| overlay.cleared[cf.index()]);
        let overlay = self
            .overlay
            .map(|overlay| overlay_pairs(overlay, cf, start, upper))
            .unwrap_or_default();
        Ok(MergeCursor::new(Box::new(db), overlay, cleared))
    }

    fn floor_raw(&self, cf: Cf, key: &[u8]) -> eyre::Result<Option<(Vec<u8>, Vec<u8>)>> {
        let cleared = self
            .overlay
            .is_some_and(|overlay| overlay.cleared[cf.index()]);
        let handle = cf_handle(self.db, cf)?;
        let mut db_iter = (!cleared).then(|| {
            self.snap
                .iterator_cf(&handle, IteratorMode::From(key, Direction::Reverse))
        });
        let next_db = |iter: &mut Option<rocksdb::DBIteratorWithThreadMode<'_, DB>>| -> eyre::Result<Option<(Vec<u8>, Vec<u8>)>> {
            match iter.as_mut().and_then(Iterator::next) {
                Some(Ok((k, v))) => Ok(Some((k.into_vec(), v.into_vec()))),
                Some(Err(err)) => Err(eyre::eyre!("{err}")),
                None => Ok(None),
            }
        };
        let mut db_next = next_db(&mut db_iter)?;
        let bound = key.to_vec();
        let mut overlay_iter = self
            .overlay
            .map(|overlay| overlay.maps[cf.index()].range(..=bound).rev());
        let mut next_overlay = || {
            overlay_iter
                .as_mut()
                .and_then(Iterator::next)
                .map(|(k, v)| (k.clone(), v.clone()))
        };
        let mut overlay_next = next_overlay();

        loop {
            let take_overlay = match (
                db_next.as_ref().map(|(k, _)| k.as_slice()),
                overlay_next.as_ref().map(|(k, _)| k.as_slice()),
            ) {
                (None, None) => return Ok(None),
                (Some(_), None) => false,
                (None, Some(_)) => true,
                (Some(db_key), Some(ov_key)) => ov_key >= db_key,
            };
            if take_overlay {
                let (found_key, value) = overlay_next.take().expect("overlay key is pending");
                overlay_next = next_overlay();
                if db_next.as_ref().map(|(k, _)| k.as_slice()) == Some(found_key.as_slice()) {
                    db_next = next_db(&mut db_iter)?;
                }
                if let Some(value) = value {
                    return Ok(Some((found_key, value)));
                }
            } else if db_next
                .as_ref()
                .is_some_and(|(k, _)| self.overlay.is_some_and(|o| o.hides_db_key(cf, k)))
            {
                db_next = next_db(&mut db_iter)?;
            } else {
                return Ok(db_next);
            }
        }
    }

    /// `true` when a visible offset key lies in `[start, end]`.
    ///
    /// Key-only scan via `raw_iterator_cf_opt`: avoids copying `Cf::OffsetMeta`
    /// proof values.
    fn offset_range_has_key(
        &self,
        cf: Cf,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<bool> {
        if start > end {
            return Ok(false);
        }
        let start_key = encode_key(start);
        let end_key = exclusive_end_key(end);
        let index = cf.index();
        if let Some(overlay) = self.overlay {
            let start_bound = std::ops::Bound::Included(start_key.as_slice());
            let end_bound = std::ops::Bound::Excluded(end_key.as_slice());
            if overlay.maps[index]
                .range::<[u8], _>((start_bound, end_bound))
                .any(|(_, value)| value.is_some())
            {
                return Ok(true);
            }
            if overlay.cleared[index] {
                return Ok(false);
            }
        }
        let handle = cf_handle(self.db, cf)?;
        let mut opts = full_scan_options();
        opts.set_iterate_upper_bound(end_key);
        let mut iter = self.snap.raw_iterator_cf_opt(&handle, opts);
        iter.seek(start_key);
        while let Some(key) = iter.key() {
            if !self.overlay.is_some_and(|o| o.hides_snapshot_key(cf, key)) {
                iter.status().wrap_err("check offset range")?;
                return Ok(true);
            }
            iter.next();
        }
        iter.status().wrap_err("check offset range")?;
        Ok(false)
    }

    fn floor_placement(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<records::PlacementSpan>> {
        let Some((key, value)) = self.floor_raw(Cf::Interval, &encode_key(offset))? else {
            return Ok(None);
        };
        let start = PartitionChunkOffset::decode(&key)?.0;
        let record = records::decode_placement(&value)?;
        Ok(
            (start <= offset.0 && record.end >= offset.0).then_some(records::PlacementSpan {
                start,
                value: record,
            }),
        )
    }

    fn interval_covering(&self, offset: PartitionChunkOffset) -> eyre::Result<Option<IntervalRow>> {
        Ok(self.floor_placement(offset)?.map(placement_to_interval_row))
    }

    fn intervals_overlapping(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<IntervalRow>> {
        if start > end {
            return Ok(Vec::new());
        }
        Ok(self
            .placement_intervals_touching(start, end)?
            .into_iter()
            .filter(|row| row.start <= end.0 && row.value.end >= start.0)
            .map(placement_to_interval_row)
            .collect())
    }

    fn intervals_touching(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<IntervalRow>> {
        Ok(self
            .placement_intervals_touching(start, end)?
            .into_iter()
            .map(placement_to_interval_row)
            .collect())
    }

    fn placement_intervals_touching(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<records::PlacementSpan>> {
        if start > end {
            return Ok(Vec::new());
        }
        self.placements_touching_spans(&[(start.0, end.0)], true)
    }

    /// Placement rows that overlap a span or touch a neighbor, one iterator.
    fn placements_touching_spans(
        &self,
        spans: &[(u32, u32)],
        fill_cache: bool,
    ) -> eyre::Result<Vec<records::PlacementSpan>> {
        let mut rows = BTreeMap::new();
        self.scan_placement_spans(spans, true, fill_cache, |span| {
            rows.insert(span.start, span.value);
            false
        })?;
        Ok(rows
            .into_iter()
            .map(|(start, value)| records::PlacementSpan { start, value })
            .collect())
    }

    fn intervals_overlap_u32_spans(
        &self,
        spans: &[(u32, u32)],
        fill_cache: bool,
    ) -> eyre::Result<bool> {
        let mut hit = false;
        self.scan_placement_spans(spans, false, fill_cache, |_| {
            hit = true;
            true
        })?;
        Ok(hit)
    }

    /// Visit visible placement rows overlapping (or, when `include_touching`,
    /// touching) any span in `spans`. `visit` returns `true` to stop early.
    fn scan_placement_spans(
        &self,
        spans: &[(u32, u32)],
        include_touching: bool,
        fill_cache: bool,
        mut visit: impl FnMut(records::PlacementSpan) -> bool,
    ) -> eyre::Result<()> {
        if spans.is_empty() {
            return Ok(());
        }
        let index = Cf::Interval.index();
        let cleared = self.overlay.is_some_and(|overlay| overlay.cleared[index]);
        let matches = |start: u32, end: u32| {
            if include_touching {
                row_touches_spans(spans, start, end)
            } else {
                row_overlaps_spans(spans, start, end)
            }
        };
        if let Some(overlay) = self.overlay {
            for (key, value) in &overlay.maps[index] {
                let Some(bytes) = value else {
                    continue;
                };
                let offset = PartitionChunkOffset::decode(key).map_err(|err| {
                    eyre::eyre!(
                        "invalid placement key of {} bytes in overlay: {err}",
                        key.len()
                    )
                })?;
                let record = records::decode_placement(bytes)?;
                if matches(offset.0, record.end)
                    && visit(records::PlacementSpan {
                        start: offset.0,
                        value: record,
                    })
                {
                    return Ok(());
                }
            }
            if cleared {
                return Ok(());
            }
        }
        let handle = cf_handle(self.db, Cf::Interval)?;
        let last = spans[spans.len() - 1].1;
        let bound_end = if include_touching {
            last.saturating_add(1)
        } else {
            last
        };
        let mut opts = if fill_cache {
            let mut opts = ReadOptions::default();
            opts.set_total_order_seek(true);
            opts
        } else {
            full_scan_options()
        };
        opts.set_iterate_upper_bound(exclusive_end_key(PartitionChunkOffset(bound_end)));
        let mut iter = self.snap.raw_iterator_cf_opt(&handle, opts);
        for &(start, end) in spans {
            let seek_start = if include_touching {
                start.saturating_sub(1)
            } else {
                start
            };
            let right = if include_touching {
                end.saturating_add(1)
            } else {
                end
            };
            iter.seek_for_prev(encode_key(PartitionChunkOffset(seek_start)));
            if iter.key().is_none() {
                iter.status().wrap_err("scan placement spans")?;
                iter.seek(encode_key(PartitionChunkOffset(seek_start)));
            }
            while let Some(key) = iter.key() {
                let offset = PartitionChunkOffset::decode(key).map_err(|err| {
                    eyre::eyre!(
                        "invalid placement key of {} bytes in Interval CF: {err}",
                        key.len()
                    )
                })?;
                if offset.0 > right {
                    break;
                }
                if !self
                    .overlay
                    .is_some_and(|o| o.hides_snapshot_key(Cf::Interval, key))
                {
                    let value = records::decode_placement(iter.value().unwrap_or(&[]))?;
                    let left_limit = if include_touching {
                        value.end.saturating_add(1)
                    } else {
                        value.end
                    };
                    if left_limit < start && offset.0 < start {
                        iter.status().wrap_err("scan placement spans")?;
                        iter.seek(encode_key(PartitionChunkOffset(start)));
                        continue;
                    }
                    if offset.0 <= right
                        && left_limit >= start
                        && visit(records::PlacementSpan {
                            start: offset.0,
                            value,
                        })
                    {
                        iter.status().wrap_err("scan placement spans")?;
                        return Ok(());
                    }
                }
                if offset.0 >= right {
                    break;
                }
                iter.next();
            }
            iter.status().wrap_err("scan placement spans")?;
        }
        Ok(())
    }

    /// Chunk-type interval rows that overlap or touch any span in `spans`,
    /// reusing a single `raw_iterator_cf_opt` across all spans.
    fn chunk_intervals_touching(
        &self,
        spans: &[(u32, u32)],
    ) -> eyre::Result<Vec<ChunkIntervalRow>> {
        if spans.is_empty() {
            return Ok(Vec::new());
        }
        let mut rows: BTreeMap<u32, ChunkIntervalRow> = BTreeMap::new();
        let index = Cf::Metadata.index();
        let cleared = self
            .overlay
            .is_some_and(|o| o.cleared[index] || o.chunk_intervals_cleared);
        if let Some(overlay) = self.overlay {
            let start_bound = std::ops::Bound::Included(records::CHUNK_INTERVAL_START.as_slice());
            let end_bound = std::ops::Bound::Excluded(records::CHUNK_INTERVAL_END.as_slice());
            for (key, value) in overlay.maps[index].range::<[u8], _>((start_bound, end_bound)) {
                if !records::is_chunk_interval_key(key) {
                    continue;
                }
                let Some(bytes) = value else {
                    continue;
                };
                let row_start = records::decode_chunk_interval_key(key)?;
                let (row_end, chunk_type) = records::decode_chunk_interval_value(bytes)?;
                if row_touches_spans(spans, row_start, row_end) {
                    rows.insert(
                        row_start,
                        ChunkIntervalRow {
                            start: PartitionChunkOffset(row_start),
                            end: PartitionChunkOffset(row_end),
                            chunk_type,
                        },
                    );
                }
            }
            if cleared {
                return Ok(rows.into_values().collect());
            }
        }
        let handle = cf_handle(self.db, Cf::Metadata)?;
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        opts.set_iterate_upper_bound(records::CHUNK_INTERVAL_END);
        let mut iter = self.snap.raw_iterator_cf_opt(&handle, opts);
        for &(start, end) in spans {
            let seek_key = records::chunk_interval_key(start.saturating_sub(1));
            let right = end.saturating_add(1);
            iter.seek_for_prev(seek_key);
            if !iter.key().is_some_and(records::has_chunk_interval_prefix) {
                iter.status().wrap_err("scan chunk intervals")?;
                iter.seek(records::CHUNK_INTERVAL_START);
            }
            while let Some(key) = iter.key() {
                if !records::has_chunk_interval_prefix(key) {
                    break;
                }
                let row_start = records::decode_chunk_interval_key(key)?;
                if row_start > right {
                    break;
                }
                if !self
                    .overlay
                    .is_some_and(|o| o.hides_snapshot_key(Cf::Metadata, key))
                {
                    let (row_end, chunk_type) =
                        records::decode_chunk_interval_value(iter.value().unwrap_or(&[]))?;
                    if row_end.saturating_add(1) >= start {
                        rows.insert(
                            row_start,
                            ChunkIntervalRow {
                                start: PartitionChunkOffset(row_start),
                                end: PartitionChunkOffset(row_end),
                                chunk_type,
                            },
                        );
                    }
                }
                if row_start >= right {
                    break;
                }
                iter.next();
            }
            iter.status().wrap_err("scan chunk intervals")?;
        }
        Ok(rows.into_values().collect())
    }

    fn seek_chunk_interval_in_snap(
        &self,
        seek_key: &[u8; records::CHUNK_INTERVAL_KEY_LEN],
        overlay: Option<&Overlay>,
    ) -> eyre::Result<Option<ChunkIntervalRow>> {
        let handle = cf_handle(self.db, Cf::Metadata)?;
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        let mut iter = self.snap.raw_iterator_cf_opt(&handle, opts);
        iter.seek_for_prev(seek_key);
        while let Some(key) = iter.key() {
            if !records::has_chunk_interval_prefix(key) {
                break;
            }
            if overlay.is_some_and(|o| o.hides_snapshot_key(Cf::Metadata, key)) {
                iter.prev();
                continue;
            }
            let row_start = records::decode_chunk_interval_key(key)?;
            let (row_end, chunk_type) =
                records::decode_chunk_interval_value(iter.value().unwrap_or(&[]))?;
            iter.status().wrap_err("seek chunk interval")?;
            return Ok(Some(ChunkIntervalRow {
                start: PartitionChunkOffset(row_start),
                end: PartitionChunkOffset(row_end),
                chunk_type,
            }));
        }
        iter.status().wrap_err("seek chunk interval")?;
        Ok(None)
    }

    fn data_root_rows(
        &self,
        data_commitment: &DataCommitment,
    ) -> eyre::Result<Vec<(u32, records::DataRootPlacement)>> {
        let prefix = data_commitment.0.0;
        let mut cursor = self.prefix_cursor(Cf::DataRoots, &prefix)?;
        let mut raw = Vec::new();
        while let Some((key, value)) = cursor.next_kv()? {
            if key.len() < 32 || key[..32] != prefix {
                break;
            }
            raw.push((key, value));
        }
        let mut rows = Vec::new();
        for (key, value) in raw {
            let (commitment, start) = records::decode_data_root_key(&key)?;
            if commitment != *data_commitment {
                break;
            }
            rows.push((start, records::decode_data_root(&value)?));
        }
        Ok(rows)
    }

    fn collect_raw(
        &self,
        cf: Cf,
        start: Option<&[u8]>,
        mut stop: impl FnMut(&[u8]) -> eyre::Result<bool>,
    ) -> eyre::Result<Vec<(Vec<u8>, Vec<u8>)>> {
        let mut cursor = self.cursor(cf, start)?;
        let mut rows = Vec::new();
        while let Some((key, value)) = cursor.next_kv()? {
            if stop(&key)? {
                break;
            }
            rows.push((key, value));
        }
        Ok(rows)
    }

    fn placement_row(&self, start: u32, value: &records::PlacementRecord) -> Placement {
        Placement {
            data_root: DataRoot(H256(value.data_root)),
            data_commitment: DataCommitment(H256(value.data_commitment)),
            tx_start_offset: irys_types::RelativeChunkOffset(value.tx_start),
            data_size: value.data_size,
            ledger: records::optional_u32(value.ledger),
            start: PartitionChunkOffset(start),
            end: PartitionChunkOffset(value.end),
            block_height: records::optional_u64(value.block_height),
            tx_index: records::optional_u32(value.tx_index),
        }
    }

    /// `true` when `[start, end]` has a hole or a stored row fails `present`.
    ///
    /// Streams: a partition holds tens of millions of rows. The exclusive
    /// end keeps a key past the span out of the iterator. A key that is
    /// not 4 bytes and still sorts inside the span fails the scan.
    fn offset_span_has_hole(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
        present: impl Fn(&OffsetMeta) -> bool,
    ) -> eyre::Result<bool> {
        if start > end {
            return Ok(false);
        }
        let start_key = encode_key(start);
        let end_key = exclusive_end_key(end);
        let mut cursor = self.cursor_bounded(Cf::OffsetMeta, Some(&start_key), Some(&end_key))?;
        let mut expect = u64::from(start.0);
        let last = u64::from(end.0);
        while let Some((key, bytes)) = cursor.next_kv()? {
            if offset_key_ends_span(&key, end)? {
                break;
            }
            let offset = u64::from(PartitionChunkOffset::decode(&key)?.0);
            if offset != expect || !present(&stored_offset_meta(&bytes)?) {
                return Ok(true);
            }
            expect = expect.saturating_add(1);
        }
        Ok(expect != last.saturating_add(1))
    }

    /// Stored chunk-type intervals in ascending start order.
    pub fn chunk_intervals(&self) -> eyre::Result<Vec<ChunkIntervalRow>> {
        let mut cursor = self.cursor_bounded(
            Cf::Metadata,
            Some(&records::CHUNK_INTERVAL_START),
            Some(&records::CHUNK_INTERVAL_END),
        )?;
        let mut rows = Vec::new();
        while let Some((key, value)) = cursor.next_kv()? {
            if !records::has_chunk_interval_prefix(&key) {
                break;
            }
            let start = records::decode_chunk_interval_key(&key)?;
            let (end, chunk_type) = records::decode_chunk_interval_value(&value)?;
            rows.push(ChunkIntervalRow {
                start: PartitionChunkOffset(start),
                end: PartitionChunkOffset(end),
                chunk_type,
            });
        }
        Ok(rows)
    }

    pub fn first_placement_identity(
        &self,
    ) -> eyre::Result<Option<(DataRoot, u64, DataCommitment)>> {
        // These rows exist only for a placement that has its size.
        let mut cursor = self.cursor(Cf::DataRoots, None)?;
        let Some((key, bytes)) = cursor.next_kv()? else {
            return Ok(None);
        };
        let (commitment, _start) = records::decode_data_root_key(&key)?;
        let row = records::decode_data_root(&bytes)?;
        Ok(Some((
            DataRoot(H256(row.data_root)),
            row.data_size,
            commitment,
        )))
    }

    pub fn get_data_path_by_offset(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<ChunkDataPath>> {
        Ok(self.get_offset_meta(offset)?.and_then(|meta| meta.proof))
    }

    pub fn get_offset_meta(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<OffsetMeta>> {
        let key = encode_key(offset);
        let Some(bytes) = self.get_raw(Cf::OffsetMeta, &key)? else {
            return Ok(None);
        };
        stored_offset_meta(&bytes).map(Some)
    }

    /// `true` when `offset` has a visible, structurally valid `Cf::OffsetMeta`
    /// row. Uses a pinned read and validates the borrowed slice in place so
    /// proof bytes are neither copied nor allocated.
    pub fn has_offset_meta(&self, offset: PartitionChunkOffset) -> eyre::Result<bool> {
        let key = encode_key(offset);
        if let Some(overlay) = self.overlay {
            if let Some(value) = overlay.maps[Cf::OffsetMeta.index()].get(key.as_slice()) {
                return match value {
                    Some(bytes) => {
                        records::validate_offset_meta(bytes)?;
                        Ok(true)
                    }
                    None => Ok(false),
                };
            }
            if overlay.hides_db_key(Cf::OffsetMeta, &key) {
                return Ok(false);
            }
        }
        let handle = cf_handle(self.db, Cf::OffsetMeta)?;
        let Some(pinned) = self
            .snap
            .get_pinned_cf(&handle, key)
            .wrap_err("read submodule index")?
        else {
            return Ok(false);
        };
        records::validate_offset_meta(&pinned)?;
        Ok(true)
    }

    /// Check `Cf::OffsetMeta` presence for each ascending offset in
    /// `sorted_offsets` using one iterator, validating borrowed value slices
    /// zero-copy without allocating proof bytes.
    pub fn offset_meta_presence(
        &self,
        sorted_offsets: &[PartitionChunkOffset],
    ) -> eyre::Result<Vec<bool>> {
        if sorted_offsets.is_empty() {
            return Ok(Vec::new());
        }
        if sorted_offsets.len() == 1 {
            return Ok(vec![self.has_offset_meta(sorted_offsets[0])?]);
        }
        let mut present = vec![false; sorted_offsets.len()];
        let cleared = self
            .overlay
            .is_some_and(|overlay| overlay.cleared[Cf::OffsetMeta.index()]);
        if cleared {
            if let Some(overlay) = self.overlay {
                let map = &overlay.maps[Cf::OffsetMeta.index()];
                for (slot, &offset) in present.iter_mut().zip(sorted_offsets) {
                    let key = encode_key(offset);
                    if let Some(Some(bytes)) = map.get(key.as_slice()) {
                        records::validate_offset_meta(bytes)?;
                        *slot = true;
                    }
                }
            }
            return Ok(present);
        }

        let handle = cf_handle(self.db, Cf::OffsetMeta)?;
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        let max_offset = *sorted_offsets.last().expect("non-empty");
        opts.set_iterate_upper_bound(exclusive_end_key(max_offset));
        let mut iter = self.snap.raw_iterator_cf_opt(&handle, opts);
        let mut positioned = false;
        let mut cur_offset: Option<u32> = None;

        for (slot, &target) in present.iter_mut().zip(sorted_offsets) {
            let key = encode_key(target);
            if let Some(overlay) = self.overlay {
                if let Some(value) = overlay.maps[Cf::OffsetMeta.index()].get(key.as_slice()) {
                    if let Some(bytes) = value {
                        records::validate_offset_meta(bytes)?;
                        *slot = true;
                    }
                    continue;
                }
                if overlay.hides_db_key(Cf::OffsetMeta, &key) {
                    continue;
                }
            }
            let target_u32 = target.0;
            let need_seek = match cur_offset {
                None => !positioned,
                Some(cur) if cur >= target_u32 => false,
                Some(cur) => target_u32.saturating_sub(cur) > 8,
            };
            if need_seek {
                iter.seek(key);
                positioned = true;
                cur_offset = match iter.key() {
                    Some(k) => Some(PartitionChunkOffset::decode(k)?.0),
                    None => None,
                };
            } else {
                while let Some(cur) = cur_offset
                    && cur < target_u32
                {
                    iter.next();
                    cur_offset = match iter.key() {
                        Some(k) => Some(PartitionChunkOffset::decode(k)?.0),
                        None => None,
                    };
                }
            }
            if cur_offset == Some(target_u32) {
                records::validate_offset_meta(iter.value().unwrap_or(&[]))?;
                *slot = true;
            }
        }
        iter.status().wrap_err("scan offset meta presence")?;
        Ok(present)
    }

    pub fn offset_metas_in_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<(PartitionChunkOffset, OffsetMeta)>> {
        if start > end {
            return Ok(Vec::new());
        }
        let start_key = encode_key(start);
        let stored = self.collect_raw(Cf::OffsetMeta, Some(&start_key), |key| {
            offset_key_ends_span(key, end)
        })?;
        let mut rows = Vec::with_capacity(stored.len());
        for (key, bytes) in stored {
            let offset = PartitionChunkOffset::decode(&key)?;
            rows.push((offset, stored_offset_meta(&bytes)?));
        }
        Ok(rows)
    }

    pub fn offset_crc_missing(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<bool> {
        self.offset_span_has_hole(start, end, |meta| meta.crc.is_some())
    }

    pub fn offset_row_missing(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<bool> {
        self.offset_span_has_hole(start, end, |_| true)
    }

    pub fn get_path_hashes_by_offset(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<ChunkPathHashes>> {
        // Hash the proof only. A checksum-only row is not a data chunk, and
        // the trailer bytes are not part of the proof.
        let data_path_hash = self
            .get_offset_meta(offset)?
            .and_then(|meta| meta.proof)
            .map(|proof| H256(irys_types::hash_sha256(&proof)));
        // A covered interval owns a root even when the signed root is zero.
        let tx_path_hash = self.interval_covering(offset)?.map(|row| row.tx_path_hash);
        Ok(combine_hashes(
            data_path_hash.map(|hash| ChunkPathHashes {
                data_path_hash: Some(hash),
                tx_path_hash: None,
            }),
            tx_path_hash,
        ))
    }

    /// Inclusive rows in `[start, end]`, in offset order. Missing offsets are absent.
    pub fn path_hashes_in_inclusive_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<(PartitionChunkOffset, ChunkPathHashes)>> {
        if start > end {
            return Ok(Vec::new());
        }
        let intervals = self.intervals_touching(start, end)?;
        let start_key = encode_key(start);
        let stored = self.collect_raw(Cf::OffsetMeta, Some(&start_key), |key| {
            offset_key_ends_span(key, end)
        })?;
        let mut index = 0;
        let mut rows = Vec::new();
        for (key, bytes) in stored {
            let offset = PartitionChunkOffset::decode(&key)?;
            let Some(proof) = stored_offset_meta(&bytes)?.proof else {
                continue;
            };
            while index < intervals.len() && intervals[index].end < offset {
                index += 1;
            }
            let tx_path_hash = intervals.get(index).and_then(|interval| {
                (interval.start <= offset && interval.end >= offset)
                    .then_some(interval.tx_path_hash)
            });
            rows.push((
                offset,
                ChunkPathHashes {
                    data_path_hash: Some(H256(irys_types::hash_sha256(&proof))),
                    tx_path_hash,
                },
            ));
        }
        Ok(rows)
    }

    /// First offset in half-open `[start, end)` with no tx-path interval.
    pub fn first_missing_path_hash_offset(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Option<PartitionChunkOffset>> {
        Ok(self
            .missing_path_hash_ranges(start, end)?
            .into_iter()
            .next()
            .map(|(gap_start, _)| gap_start))
    }

    /// Half-open spans inside `[start, end)` that no tx-path interval covers.
    pub fn missing_path_hash_ranges(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<(PartitionChunkOffset, PartitionChunkOffset)>> {
        if start >= end {
            return Ok(Vec::new());
        }
        let intervals = self.intervals_touching(start, PartitionChunkOffset(end.0 - 1))?;
        Ok(coverage_gaps(start, end, &intervals))
    }

    pub fn get_data_root_infos_for_commitment(
        &self,
        data_commitment: DataCommitment,
    ) -> eyre::Result<Option<DataRootInfos>> {
        let rows = self.data_root_rows(&data_commitment)?;
        if rows.is_empty() {
            return Ok(None);
        }
        let mut infos: Vec<DataRootInfo> = rows
            .into_iter()
            .map(|(_, point)| DataRootInfo {
                start_offset: irys_types::RelativeChunkOffset(point.tx_start),
                data_size: point.data_size,
                data_root: DataRoot(H256(point.data_root)),
            })
            .collect();
        infos.sort_unstable();
        infos.dedup();
        Ok(Some(DataRootInfos(infos)))
    }

    /// `true` when a tx-path interval overlaps `[start, end]`.
    pub fn tx_interval_overlaps(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<bool> {
        if start > end {
            return Ok(false);
        }
        self.intervals_overlap_u32_spans(&[(start.0, end.0)], true)
    }

    /// `true` when any interval overlaps any span.
    pub fn tx_intervals_overlap_ranges(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<bool> {
        self.intervals_overlap_u32_spans(&coalesced_u32_spans(ranges), false)
    }

    /// Inclusive interval that covers `offset`.
    pub fn tx_interval_at(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<IntervalRow>> {
        self.interval_covering(offset)
    }

    /// Root owning a live interval, even when its placement info is incomplete.
    pub fn interval_data_root(&self, interval: &IntervalRow) -> eyre::Result<H256> {
        Ok(interval.tx_path_hash)
    }

    /// Commitment owning a live interval.
    pub fn interval_data_commitment(&self, interval: &IntervalRow) -> eyre::Result<DataCommitment> {
        // The interval row keeps the tree root in `tx_path_hash`. The
        // commitment is on the placement record at the interval start.
        let key = encode_key(interval.start);
        let Some(bytes) = self.get_raw(Cf::Interval, &key)? else {
            eyre::bail!("live interval has no placement record");
        };
        let record = records::decode_placement(&bytes)?;
        Ok(DataCommitment(H256(record.data_commitment)))
    }

    /// Intervals that overlap the inclusive span `[start, end]`.
    pub fn tx_intervals_in_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<IntervalRow>> {
        self.intervals_overlapping(start, end)
    }

    /// Placement that covers `offset`.
    pub fn placement_at(&self, offset: PartitionChunkOffset) -> eyre::Result<Option<Placement>> {
        Ok(self
            .floor_placement(offset)?
            .map(|span| self.placement_row(span.start, &span.value)))
    }

    /// Placements that overlap the inclusive span.
    pub fn placements_in_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<Placement>> {
        if start > end {
            return Ok(Vec::new());
        }
        Ok(self
            .placement_intervals_touching(start, end)?
            .into_iter()
            .filter(|row| row.start <= end.0 && row.value.end >= start.0)
            .map(|row| self.placement_row(row.start, &row.value))
            .collect())
    }

    /// Live placements of `data_commitment` in this submodule, in start order.
    pub fn placements_for_data_commitment(
        &self,
        data_commitment: DataCommitment,
    ) -> eyre::Result<Vec<Placement>> {
        let mut out = Vec::new();
        for (start, point) in self.data_root_rows(&data_commitment)? {
            let bytes = self
                .get_raw(Cf::Interval, &encode_key(PartitionChunkOffset(start)))?
                .ok_or_else(|| {
                    eyre::eyre!(
                        "data-commitment placement {data_commitment} at {start} has no interval"
                    )
                })?;
            let value = records::decode_placement(&bytes)?;
            eyre::ensure!(
                value.data_commitment == data_commitment.0.0
                    && records::DataRootPlacement::from(value) == point,
                "data-commitment placement {data_commitment} at {start} does not match its interval"
            );
            out.push(self.placement_row(start, &value));
        }
        out.sort_by_key(|placement| placement.start);
        Ok(out)
    }

    /// `true` when `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` is set in `FeatureFlags`.
    pub fn has_chunk_intervals_authority(&self) -> eyre::Result<bool> {
        let Some(bytes) = self.get_raw(Cf::Metadata, &encode_key(MetadataKey::FeatureFlags))?
        else {
            return Ok(false);
        };
        let flags = parse_feature_flags(&bytes)?;
        Ok((flags.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) != 0)
    }

    /// Stored chunk-type interval covering `offset`, if any.
    ///
    /// Single-point fast path: one `raw_iterator_cf_opt` `seek_for_prev` with
    /// zero `BTreeMap`, zero forward cursor, and zero `Vec` key/value copies.
    pub fn chunk_interval_at(
        &self,
        offset: PartitionChunkOffset,
    ) -> eyre::Result<Option<ChunkIntervalRow>> {
        let seek_key = records::chunk_interval_key(offset.0);
        if let Some(overlay) = self.overlay {
            let index = Cf::Metadata.index();
            let cleared = overlay.cleared[index] || overlay.chunk_intervals_cleared;
            let mut db_row = if cleared {
                None
            } else {
                self.seek_chunk_interval_in_snap(&seek_key, Some(overlay))?
            };
            let start_bound = std::ops::Bound::Included(records::CHUNK_INTERVAL_START.as_slice());
            let end_bound = std::ops::Bound::Included(seek_key.as_slice());
            for (key, value) in overlay.maps[index]
                .range::<[u8], _>((start_bound, end_bound))
                .rev()
            {
                if !records::is_chunk_interval_key(key) {
                    continue;
                }
                let Some(bytes) = value else {
                    continue;
                };
                let row_start = records::decode_chunk_interval_key(key)?;
                let (row_end, chunk_type) = records::decode_chunk_interval_value(bytes)?;
                if db_row.is_none_or(|db| row_start >= db.start.0) {
                    db_row = Some(ChunkIntervalRow {
                        start: PartitionChunkOffset(row_start),
                        end: PartitionChunkOffset(row_end),
                        chunk_type,
                    });
                }
                break;
            }
            return Ok(db_row.filter(|row| row.start <= offset && row.end >= offset));
        }

        Ok(self
            .seek_chunk_interval_in_snap(&seek_key, None)?
            .filter(|row| row.start <= offset && row.end >= offset))
    }

    /// Stored chunk-type intervals overlapping inclusive `[start, end]`, in
    /// ascending start order.
    pub fn chunk_intervals_in_range(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<Vec<ChunkIntervalRow>> {
        if start > end {
            return Ok(Vec::new());
        }
        if start == end {
            return Ok(self.chunk_interval_at(start)?.into_iter().collect());
        }
        let mut rows = self.chunk_intervals_touching(&[(start.0, end.0)])?;
        rows.retain(|row| row.start <= end && row.end >= start);
        Ok(rows)
    }

    /// `true` when every offset in inclusive `[start, end]` is covered by
    /// stored chunk-type intervals equal to `expected` in this snapshot.
    pub fn chunk_intervals_cover(
        &self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
        expected: ChunkIntervalType,
    ) -> eyre::Result<bool> {
        if start > end {
            return Ok(true);
        }
        if start == end {
            return Ok(self
                .chunk_interval_at(start)?
                .is_some_and(|row| row.chunk_type == expected));
        }
        let rows = self.chunk_intervals_touching(&[(start.0, end.0)])?;
        let mut covered_until = u64::from(start.0);
        let target = u64::from(end.0) + 1;
        for row in rows {
            if u64::from(row.end.0) < covered_until {
                continue;
            }
            if u64::from(row.start.0) > covered_until {
                return Ok(false);
            }
            if row.chunk_type != expected {
                return Ok(false);
            }
            covered_until = covered_until.max(u64::from(row.end.0) + 1);
            if covered_until >= target {
                return Ok(true);
            }
        }
        Ok(covered_until >= target)
    }

    /// Every data-root row.
    pub fn data_root_entries(&self) -> eyre::Result<Vec<(DataCommitment, DataRootInfos)>> {
        let raw = self.collect_raw(Cf::DataRoots, None, |_| Ok(false))?;
        let mut grouped: BTreeMap<DataCommitment, Vec<DataRootInfo>> = BTreeMap::new();
        for (key, value) in raw {
            let (commitment, _) = records::decode_data_root_key(&key)?;
            let point = records::decode_data_root(&value)?;
            grouped.entry(commitment).or_default().push(DataRootInfo {
                start_offset: irys_types::RelativeChunkOffset(point.tx_start),
                data_size: point.data_size,
                data_root: DataRoot(H256(point.data_root)),
            });
        }
        Ok(grouped
            .into_iter()
            .map(|(root, mut infos)| {
                infos.sort_unstable();
                infos.dedup();
                (root, DataRootInfos(infos))
            })
            .collect())
    }
}

fn placement_to_interval_row(span: records::PlacementSpan) -> IntervalRow {
    IntervalRow {
        start: PartitionChunkOffset(span.start),
        end: PartitionChunkOffset(span.value.end),
        tx_path_hash: H256(span.value.data_root),
    }
}

fn overlay_pairs(
    overlay: &Overlay,
    cf: Cf,
    start: Option<&[u8]>,
    upper: Option<&[u8]>,
) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
    let map = &overlay.maps[cf.index()];
    let start_bound = match start {
        Some(key) => std::ops::Bound::Included(key.to_vec()),
        None => std::ops::Bound::Unbounded,
    };
    let end_bound = match upper {
        Some(key) => std::ops::Bound::Excluded(key.to_vec()),
        None => std::ops::Bound::Unbounded,
    };
    map.range((start_bound, end_bound))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

struct MergeCursor<'a> {
    db: Box<dyn Iterator<Item = eyre::Result<(Vec<u8>, Vec<u8>)>> + 'a>,
    db_next: Option<(Vec<u8>, Vec<u8>)>,
    overlay: std::vec::IntoIter<(Vec<u8>, Option<Vec<u8>>)>,
    ov_next: Option<(Vec<u8>, Option<Vec<u8>>)>,
    cleared: bool,
    failed: Option<eyre::Report>,
}

impl<'a> MergeCursor<'a> {
    fn new(
        db: Box<dyn Iterator<Item = eyre::Result<(Vec<u8>, Vec<u8>)>> + 'a>,
        overlay: Vec<(Vec<u8>, Option<Vec<u8>>)>,
        cleared: bool,
    ) -> Self {
        let mut cursor = Self {
            db,
            db_next: None,
            overlay: overlay.into_iter(),
            ov_next: None,
            cleared,
            failed: None,
        };
        cursor.pump_db();
        cursor.ov_next = cursor.overlay.next();
        cursor
    }

    fn pump_db(&mut self) {
        if self.cleared || self.failed.is_some() {
            self.db_next = None;
            return;
        }
        match self.db.next() {
            Some(Ok(kv)) => self.db_next = Some(kv),
            Some(Err(err)) => {
                self.failed = Some(err);
                self.db_next = None;
            }
            None => self.db_next = None,
        }
    }

    fn next_kv(&mut self) -> eyre::Result<Option<(Vec<u8>, Vec<u8>)>> {
        use std::cmp::Ordering;
        loop {
            if let Some(err) = self.failed.take() {
                return Err(err);
            }
            let ord = match (
                self.db_next.as_ref().map(|(k, _)| k.as_slice()),
                self.ov_next.as_ref().map(|(k, _)| k.as_slice()),
            ) {
                (None, None) => return Ok(None),
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (Some(db_key), Some(ov_key)) => ov_key.cmp(db_key),
            };
            if ord == Ordering::Greater {
                let kv = self.db_next.take().expect("db key is pending");
                self.pump_db();
                return Ok(Some(kv));
            }
            if ord == Ordering::Equal {
                self.db_next.take();
                self.pump_db();
            }
            let (key, value) = self.ov_next.take().expect("overlay key is pending");
            self.ov_next = self.overlay.next();
            if let Some(value) = value {
                return Ok(Some((key, value)));
            }
        }
    }
}

/// `RocksWrite` reads through its overlay.
macro_rules! impl_batch_read {
    ($($name:ident($($arg:ident: $ty:ty),*) -> $ret:ty;)*) => {
        impl RocksWrite<'_> {
            $(
                pub fn $name(&self, $($arg: $ty),*) -> $ret {
                    self.rows().$name($($arg),*)
                }
            )*
        }
    };
}

impl_batch_read! {
    chunk_intervals() -> eyre::Result<Vec<ChunkIntervalRow>>;
    chunk_interval_at(offset: PartitionChunkOffset) -> eyre::Result<Option<ChunkIntervalRow>>;
    chunk_intervals_in_range(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<ChunkIntervalRow>>;
    chunk_intervals_cover(start: PartitionChunkOffset, end: PartitionChunkOffset, expected: ChunkIntervalType) -> eyre::Result<bool>;
    tx_interval_at(offset: PartitionChunkOffset) -> eyre::Result<Option<IntervalRow>>;
    tx_intervals_in_range(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<IntervalRow>>;
    interval_data_root(interval: &IntervalRow) -> eyre::Result<H256>;
    interval_data_commitment(interval: &IntervalRow) -> eyre::Result<DataCommitment>;
    get_data_path_by_offset(offset: PartitionChunkOffset) -> eyre::Result<Option<ChunkDataPath>>;
    first_placement_identity() -> eyre::Result<Option<(DataRoot, u64, DataCommitment)>>;
    get_offset_meta(offset: PartitionChunkOffset) -> eyre::Result<Option<OffsetMeta>>;
    has_offset_meta(offset: PartitionChunkOffset) -> eyre::Result<bool>;
    offset_meta_presence(sorted_offsets: &[PartitionChunkOffset]) -> eyre::Result<Vec<bool>>;
    offset_metas_in_range(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<(PartitionChunkOffset, OffsetMeta)>>;
    offset_crc_missing(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<bool>;
    offset_row_missing(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<bool>;
    get_path_hashes_by_offset(offset: PartitionChunkOffset) -> eyre::Result<Option<ChunkPathHashes>>;
    path_hashes_in_inclusive_range(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<(PartitionChunkOffset, ChunkPathHashes)>>;
    first_missing_path_hash_offset(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Option<PartitionChunkOffset>>;
    missing_path_hash_ranges(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<(PartitionChunkOffset, PartitionChunkOffset)>>;
    get_data_root_infos_for_commitment(data_commitment: DataCommitment) -> eyre::Result<Option<DataRootInfos>>;
    tx_interval_overlaps(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<bool>;
    tx_intervals_overlap_ranges(ranges: &[(PartitionChunkOffset, PartitionChunkOffset)]) -> eyre::Result<bool>;
    data_root_entries() -> eyre::Result<Vec<(DataCommitment, DataRootInfos)>>;
    placement_at(offset: PartitionChunkOffset) -> eyre::Result<Option<Placement>>;
    placements_in_range(start: PartitionChunkOffset, end: PartitionChunkOffset) -> eyre::Result<Vec<Placement>>;
    placements_for_data_commitment(data_commitment: DataCommitment) -> eyre::Result<Vec<Placement>>;
}

fn warn_uncovered_proof(offset: PartitionChunkOffset) {
    tracing::warn!(
        offset = offset.0,
        "data path has no covering interval; the proof was not stored"
    );
}

impl RocksWrite<'_> {
    pub fn add_full_data_path(
        &mut self,
        offset: PartitionChunkOffset,
        data_path: ChunkDataPath,
    ) -> eyre::Result<()> {
        let key = encode_key(offset);

        // A proof committed after its interval was cleared would outlive
        // the placement. Drop it. The batch overlay is visible here.
        if self.rows().interval_covering(offset)?.is_none() {
            warn_uncovered_proof(offset);
            return Ok(());
        }
        // A proof rewrite keeps the checksum already stored for these
        // bytes. The durable-point write replaces both together.
        let old_crc = self
            .rows()
            .get_raw(Cf::OffsetMeta, &key)?
            .as_deref()
            .map(stored_offset_meta)
            .transpose()?
            .and_then(|meta| meta.crc);
        self.put_offset_record(
            offset,
            OffsetMeta {
                crc: old_crc,
                proof: Some(data_path),
            },
        )?;

        Ok(())
    }

    pub fn add_tx_leaf_binding(
        &mut self,
        path_hash: TxPathHash,
        binding: &TxLeafBinding,
        geometry: &Geometry,
    ) -> eyre::Result<()> {
        // The interval row is written later in this batch and reads the root
        // from this map. No interval exists yet, so nothing is rewritten.
        self.bindings.insert(
            path_hash,
            (binding.clone(), binding.data_commitment(geometry)),
        );
        Ok(())
    }

    pub fn add_tx_path_hash_to_offset_range(
        &mut self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
        path_hash: Option<TxPathHash>,
    ) -> eyre::Result<()> {
        self.assign_placement(start, end, path_hash)
    }

    pub fn write_data_path_updates(
        &mut self,
        mut updates: Vec<(PartitionChunkOffset, ChunkPathHash, ChunkDataPath)>,
    ) -> eyre::Result<Vec<PartitionChunkOffset>> {
        updates.sort_by_key(|(offset, _, _)| *offset);
        let mut uncovered = Vec::new();
        for (offset, _path_hash, data_path) in updates {
            // The hash is not stored. A proof with no interval is dropped.
            // `add_full_data_path` would warn again for the same offset.
            if self.rows().interval_covering(offset)?.is_none() {
                warn_uncovered_proof(offset);
                uncovered.push(offset);
                continue;
            }
            self.add_full_data_path(offset, data_path)?;
        }
        Ok(uncovered)
    }

    pub fn write_packed_offset_rows(
        &mut self,
        rows: Vec<PackedOffsetRow>,
    ) -> eyre::Result<Vec<PartitionChunkOffset>> {
        let mut uncovered = Vec::new();
        for row in rows {
            if row.proof.is_some() && self.rows().interval_covering(row.offset)?.is_none() {
                warn_uncovered_proof(row.offset);
                uncovered.push(row.offset);
                continue;
            }
            self.put_offset_record(
                row.offset,
                OffsetMeta {
                    crc: row.crc,
                    proof: row.proof,
                },
            )?;
        }
        Ok(uncovered)
    }

    pub fn set_path_hashes_by_offset(
        &mut self,
        offset: PartitionChunkOffset,
        path_hashes: ChunkPathHashes,
    ) -> eyre::Result<()> {
        // The data-path hash has no family. The tx hash is the placement.
        self.assign_placement(offset, offset, path_hashes.tx_path_hash)
    }

    pub fn del_path_hashes_by_offset(&mut self, offset: PartitionChunkOffset) -> eyre::Result<()> {
        self.clear_paths_in_inclusive_range(offset, offset)
    }

    pub fn clear_paths_in_inclusive_range(
        &mut self,
        start: PartitionChunkOffset,
        end: PartitionChunkOffset,
    ) -> eyre::Result<()> {
        if start > end {
            return Ok(());
        }
        self.assign_placement(start, end, None)?;

        // `delete_offset_range` hides these keys from a later read.
        self.delete_offset_range(Cf::OffsetMeta, start, end)?;
        Ok(())
    }

    pub fn add_data_root_info_at(
        &mut self,
        start: PartitionChunkOffset,
        data_commitment: DataCommitment,
        info: &DataRootInfo,
    ) -> eyre::Result<()> {
        let key = encode_key(start);
        let Some(bytes) = self.rows().get_raw(Cf::Interval, &key)? else {
            eyre::bail!("RocksDB v1 data-root info at {} has no interval", start.0);
        };
        let value = records::decode_placement(&bytes)?;
        if value.data_commitment != data_commitment.0.0 {
            eyre::bail!(
                "RocksDB v1 interval at {} belongs to a different data commitment",
                start.0
            );
        }
        self.fill_info_at(start.0, info)
    }

    pub fn add_data_root_info(
        &mut self,
        data_commitment: DataCommitment,
        info: &DataRootInfo,
    ) -> eyre::Result<()> {
        self.fill_info(data_commitment, info)
    }

    pub fn clear_tx_coverage_in_ranges(
        &mut self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<()> {
        self.clear_placement_spans(ranges)
    }

    /// Ensure `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` is set in `FeatureFlags`
    /// atomically within the current write batch.
    fn mark_chunk_intervals_authority(&mut self) -> eyre::Result<()> {
        if self.chunk_intervals_authority_known && !self.overlay.cleared[Cf::Metadata.index()] {
            return Ok(());
        }
        let key = encode_key(MetadataKey::FeatureFlags);
        let mut flags = match self.rows().get_raw(Cf::Metadata, &key)? {
            Some(bytes) => parse_feature_flags(&bytes)?,
            None => FeatureBits {
                compat: 0,
                ro_compat: 0,
                incompat: 0,
            },
        };
        if (flags.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) == 0 {
            flags.incompat |= ROCKS_V1_INCOMPAT_CHUNK_INTERVALS;
            self.put_bytes(Cf::Metadata, &key, encode_feature_flags(&flags).to_vec());
        }
        self.chunk_intervals_authority_known = true;
        self.marked_chunk_intervals_authority = true;
        Ok(())
    }

    /// Update chunk-type intervals over the inclusive `(start, end, chunk_type)`
    /// spans in `updates`. Only overlapping and adjacent interval rows in
    /// `Cf::Metadata` are read and rewritten.
    pub fn set_chunk_interval_spans(
        &mut self,
        updates: &[(
            PartitionChunkOffset,
            PartitionChunkOffset,
            ChunkIntervalType,
        )],
    ) -> eyre::Result<()> {
        let u32_updates: Vec<(u32, u32, ChunkIntervalType)> = updates
            .iter()
            .filter(|(start, end, _)| start <= end)
            .map(|(start, end, chunk_type)| (start.0, end.0, *chunk_type))
            .collect();
        if u32_updates.is_empty() {
            return Ok(());
        }
        let spans = coalesced_u32_spans(
            &u32_updates
                .iter()
                .map(|&(s, e, _)| (PartitionChunkOffset(s), PartitionChunkOffset(e)))
                .collect::<Vec<_>>(),
        );
        let existing = self.rows().chunk_intervals_touching(&spans)?;
        let (delete, put) = records::plan_chunk_intervals(&existing, &u32_updates);
        for start in delete {
            self.delete(Cf::Metadata, &records::chunk_interval_key(start));
        }
        for row in put {
            self.put_bytes(
                Cf::Metadata,
                &records::chunk_interval_key(row.start.0),
                records::encode_chunk_interval_value(row.end.0, row.chunk_type).to_vec(),
            );
        }
        self.mark_chunk_intervals_authority()?;
        Ok(())
    }

    /// Replace every stored chunk-type interval row with `rows`.
    ///
    /// Validates `rows` before mutating the overlay so inverted, duplicate-start,
    /// or overlapping intervals fail cleanly without partial overlay edits.
    /// Always stamps `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` (including for an
    /// empty replacement image after full partition truncation).
    pub fn replace_chunk_intervals(&mut self, rows: &[ChunkIntervalRow]) -> eyre::Result<()> {
        let coalesced = records::validate_and_coalesce_chunk_intervals(rows.to_vec())?;
        self.overlay.chunk_intervals_cleared = true;
        self.overlay.maps[Cf::Metadata.index()]
            .retain(|key, _| !records::has_chunk_interval_prefix(key));
        for row in coalesced {
            self.put_bytes(
                Cf::Metadata,
                &records::chunk_interval_key(row.start.0),
                records::encode_chunk_interval_value(row.end.0, row.chunk_type).to_vec(),
            );
        }
        self.mark_chunk_intervals_authority()?;
        Ok(())
    }

    pub fn clear(&mut self) -> eyre::Result<()> {
        for cf in families() {
            if matches!(cf, Cf::Metadata) {
                continue;
            }
            self.overlay.cleared[cf.index()] = true;
            self.overlay.maps[cf.index()].clear();
            self.overlay.deleted_ranges[cf.index()].clear();
        }
        self.overlay.chunk_intervals_cleared = true;
        self.overlay.maps[Cf::Metadata.index()]
            .retain(|key, _| !records::has_chunk_interval_prefix(key));

        // The next assignment may name a different partition. The packing
        // record stays: reset does not change the miner or the chain.
        self.delete(Cf::Metadata, &encode_key(MetadataKey::PartitionHash));

        Ok(())
    }

    pub fn note_placement_origin(
        &mut self,
        ledger: u32,
        block_height: u64,
        tx_index: u32,
    ) -> eyre::Result<()> {
        self.origin = Some(records::PlacementOrigin {
            ledger,
            block_height,
            tx_index,
        });

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{DataCommitment, DataRoot};
    use irys_types::{H256, RelativeChunkOffset};

    fn temp_dir(prefix: &str) -> irys_testing_utils::utils::tempfile::TempDir {
        TempDirBuilder::new().prefix(prefix).build()
    }

    fn test_binding(data_root: H256, tx_id: H256, data_size: u64) -> TxLeafBinding {
        TxLeafBinding {
            ledger_id: 1,
            tx_id,
            data_root,
            data_size,
            prefix_size: 7,
            metadata_format: 1,
        }
    }

    fn test_commitment(data_root: H256, data_size: u64) -> DataCommitment {
        irys_types::data_tree::data_commitment(&Geometry::TESTING, DataRoot(data_root), data_size)
    }

    #[test]
    fn offset_range_membership_is_logarithmic() {
        fn linear(ranges: &[(u32, u32)], offset: u32) -> bool {
            ranges
                .iter()
                .any(|(start, end)| offset >= *start && offset <= *end)
        }
        let small_n = 4_000_u32;
        let small: Vec<(u32, u32)> = (0..small_n).map(|i| (i, i)).collect();
        let started = Instant::now();
        let mut linear_hits = 0_usize;
        for _ in 0..small_n {
            if linear(&small, small_n - 1) {
                linear_hits += 1;
            }
        }
        let linear_elapsed = started.elapsed();
        eprintln!(
            "linear membership worst-case n={small_n} probes={small_n} took {linear_elapsed:?} hits={linear_hits}"
        );

        let n = 100_000_u32;
        let ranges: Vec<(u32, u32)> = (0..n).map(|i| (i, i)).collect();
        let started = Instant::now();
        let mut hits = 0_usize;
        let last = encode_key(PartitionChunkOffset(n - 1));
        for probe in 0..n {
            if offset_key_in_ranges(&ranges, &last) {
                hits += 1;
            }
            if probe == 499 && started.elapsed() > Duration::from_millis(250) {
                panic!(
                    "membership still linear after {} probes: {:?}",
                    probe + 1,
                    started.elapsed()
                );
            }
        }
        let elapsed = started.elapsed();
        eprintln!("offset_key_in_ranges worst-case n={n} probes={n} took {elapsed:?} hits={hits}");
        assert_eq!(hits, n as usize);
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
    }

    #[test]
    fn deleted_ranges_merge_touching_spans() {
        let mut ranges = Vec::new();
        insert_deleted_range(&mut ranges, 0, 1);
        insert_deleted_range(&mut ranges, 3, 4);
        insert_deleted_range(&mut ranges, 2, 2);
        assert_eq!(ranges, vec![(0, 4)]);
        insert_deleted_range(&mut ranges, 8, 8);
        insert_deleted_range(&mut ranges, 6, 6);
        assert_eq!(ranges, vec![(0, 4), (6, 6), (8, 8)]);
        assert!(offset_key_in_ranges(
            &ranges,
            &encode_key(PartitionChunkOffset(6))
        ));
        assert!(!offset_key_in_ranges(
            &ranges,
            &encode_key(PartitionChunkOffset(5))
        ));
        assert!(!offset_key_in_ranges(
            &ranges,
            &encode_key(PartitionChunkOffset(7))
        ));
        assert!(!offset_key_in_ranges(&ranges, b"not-an-offset"));
    }

    #[test]
    fn reopen_reads_the_row_and_keeps_the_schema_across_clear() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_reopen");
        let path = dir.path().join("index");
        let offset = PartitionChunkOffset::from(3);
        let root = H256::repeat_byte(2);
        {
            let store = RocksSubmoduleStore::open(&path)?;
            place_span(&store, 0, 7, root, 0, 1, 0, &[3])?;
            assert_eq!(
                store
                    .view(|tx| tx.get_path_hashes_by_offset(offset))?
                    .and_then(|hashes| hashes.tx_path_hash),
                Some(root)
            );
        }
        {
            let store = RocksSubmoduleStore::open(&path)?;
            store.clear()?;
            let payload = store
                .read_raw_metadata(MetadataKey::DBSchemaVersion)?
                .expect("schema row");
            assert_eq!(payload, SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes());
            assert!(
                store
                    .view(|tx| tx.get_path_hashes_by_offset(offset))?
                    .is_none()
            );
        }
        let store = RocksSubmoduleStore::open(&path)?;
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(offset))?
                .is_none()
        );
        let marker = fs::read_to_string(path.join(SCHEMA_FILE))?;
        assert_eq!(marker, SUBMODULE_SCHEMA_ROCKS_V1);
        Ok(())
    }

    /// One process must not open the same directory twice. `fcntl` on `LOCK`
    /// does not stop a second open in this process, and the live handle's
    /// compaction deletes SST files the second open has already read from
    /// the manifest.
    #[test]
    fn second_open_of_a_live_directory_is_refused() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_one_open");
        let path = dir.path().join("index");
        let writer = RocksSubmoduleStore::open(&path)?;
        let writable = RocksSubmoduleStore::open(&path).unwrap_err();
        assert_live_open_refused(&writable);
        // A clone is the same handle. Dropping one side must not allow a
        // second open while the other side is still live.
        let cloned = writer.clone();
        drop(writer);
        let still_live = RocksSubmoduleStore::open(&path).unwrap_err();
        assert_live_open_refused(&still_live);
        drop(cloned);
        let other = dir.path().join("other");
        let second = RocksSubmoduleStore::open(&other)?;
        drop(second);
        let reopened = RocksSubmoduleStore::open(&path)?;
        let payload = reopened
            .read_raw_metadata(MetadataKey::DBSchemaVersion)?
            .expect("schema row");
        assert_eq!(payload, SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes());
        drop(reopened);
        Ok(())
    }

    fn assert_live_open_refused(err: &eyre::Report) {
        let text = format!("{err:#}");
        assert!(text.contains("already open in this process"), "{text}");
        assert!(!text.contains("Corruption"), "{text}");
        assert!(!text.contains("No such file"), "{text}");
    }

    fn assert_one_claim_stat(before: u64) {
        let stats = claim_directory_stats().saturating_sub(before);
        assert_eq!(
            stats, 1,
            "claim stats the candidate once, not every open directory"
        );
    }

    /// The claim key is the canonical path at open. Moving the directory
    /// must not let a second open reach RocksDB while the handle is live.
    /// After every handle drops, the new name opens and the rows are readable.
    #[test]
    fn probe_claim_rename_and_symlink_to_the_new_name() -> eyre::Result<()> {
        let dir = temp_dir("probe_claim_rename");
        let rocks = dir.path().join("rocks");
        fs::create_dir(&rocks)?;
        let store = RocksSubmoduleStore::open(&rocks)?;
        store.disable_auto_compaction()?;
        for offset in 0..6 {
            put_offset(&store, offset, offset as u8)?;
            flush_every_family(&store)?;
        }
        // Same path through a symlink, before the rename. The canonical
        // path already refuses this. The rename below is a different path.
        let same = dir.path().join("same-link");
        std::os::unix::fs::symlink(&rocks, &same)?;
        assert_live_open_refused(&RocksSubmoduleStore::open(&same).unwrap_err());

        let moved = dir.path().join("rocks-moved");
        fs::rename(&rocks, &moved)?;
        let link = dir.path().join("moved-link");
        std::os::unix::fs::symlink(&moved, &link)?;
        let nested = dir.path().join("nested");
        fs::create_dir(&nested)?;
        let via_dotdot = nested.join("..").join("rocks-moved");
        let before = dir_names(&moved)?;

        // The old spelling stays claimed even though that path is gone.
        let old_spell = RocksSubmoduleStore::open(&rocks).unwrap_err();
        assert_live_open_refused(&old_spell);
        assert!(
            !rocks.join("CURRENT").exists(),
            "refused open of the old spelling must not create a database"
        );

        // Other directories stay openable. The measured claim must not
        // stat each of them.
        let mut extras = Vec::new();
        for index in 0..4 {
            extras.push(RocksSubmoduleStore::open(
                dir.path().join(format!("extra-{index}")),
            )?);
        }

        let stats_before = claim_directory_stats();
        match RocksSubmoduleStore::open(&moved) {
            Ok(reader) => {
                drop(reader);
                eyre::bail!(
                    "renamed live directory opened. stats={} before={before:?} after={:?}",
                    claim_directory_stats().saturating_sub(stats_before),
                    dir_names(&moved)?
                );
            }
            Err(err) => {
                assert_one_claim_stat(stats_before);
                assert_live_open_refused(&err);
            }
        }
        assert_eq!(dir_names(&moved)?, before);

        let stats_before = claim_directory_stats();
        match RocksSubmoduleStore::open(&link) {
            Ok(reader) => {
                drop(reader);
                eyre::bail!(
                    "symlink to the renamed live directory opened. stats={} before={before:?} after={:?}",
                    claim_directory_stats().saturating_sub(stats_before),
                    dir_names(&moved)?
                );
            }
            Err(err) => {
                assert_one_claim_stat(stats_before);
                assert_live_open_refused(&err);
            }
        }
        assert_eq!(dir_names(&moved)?, before);

        let stats_before = claim_directory_stats();
        assert_live_open_refused(
            &RocksSubmoduleStore::open(moved.join(".")).expect_err("dot path"),
        );
        assert_one_claim_stat(stats_before);
        assert_live_open_refused(&RocksSubmoduleStore::open(&via_dotdot).expect_err("dotdot path"));
        assert_eq!(dir_names(&moved)?, before);

        let sibling = dir.path().join("sibling");
        let other = RocksSubmoduleStore::open(&sibling)?;
        put_offset(&other, 2, 2)?;
        assert!(path_hashes_at(&other, 2)?.is_some());
        drop(other);

        // Clone holds the path and the inode. Dropping one side must not
        // release the renamed directory.
        let stats_before = claim_directory_stats();
        let cloned = store.clone();
        assert_eq!(claim_directory_stats(), stats_before);
        drop(store);
        assert_live_open_refused(&RocksSubmoduleStore::open(&link).unwrap_err());
        drop(cloned);
        drop(extras);

        let reader = RocksSubmoduleStore::open(&link)?;
        for offset in 0..6 {
            assert!(
                path_hashes_at(&reader, offset)?.is_some(),
                "offset {offset} missing after the live handle dropped"
            );
        }
        drop(reader);

        // The old spelling is free. A new directory there is a different inode.
        let fresh = RocksSubmoduleStore::open(&rocks)?;
        put_offset(&fresh, 0, 1)?;
        assert!(path_hashes_at(&fresh, 0)?.is_some());
        drop(fresh);
        let again = RocksSubmoduleStore::open(&moved)?;
        for offset in 0..6 {
            assert!(
                path_hashes_at(&again, offset)?.is_some(),
                "offset {offset} missing from the renamed directory"
            );
        }
        drop(again);
        Ok(())
    }

    /// A path whose last component does not exist yet has no inode. The
    /// claim is that canonical path only. The parent directory stays openable,
    /// and a sibling database opens beside it.
    #[test]
    fn probe_claim_missing_final_component_does_not_claim_the_parent() -> eyre::Result<()> {
        let dir = temp_dir("probe_claim_fresh");
        let parent = dir.path().join("parent");
        fs::create_dir(&parent)?;
        {
            let parent_db = RocksSubmoduleStore::open(&parent)?;
            put_offset(&parent_db, 3, 3)?;
        }
        let parent_link = dir.path().join("parent-link");
        std::os::unix::fs::symlink(&parent, &parent_link)?;
        let via_link = parent_link.join("fresh");
        let via_real = parent.join("fresh");
        let opened = RocksSubmoduleStore::open(&via_link)?;
        put_offset(&opened, 0, 4)?;
        assert_live_open_refused(&RocksSubmoduleStore::open(&via_real).unwrap_err());

        let parent_reader = RocksSubmoduleStore::open(&parent)?;
        assert!(path_hashes_at(&parent_reader, 3)?.is_some());
        drop(parent_reader);

        let sibling = parent.join("sibling");
        let other = RocksSubmoduleStore::open(&sibling)?;
        put_offset(&other, 1, 5)?;
        assert!(path_hashes_at(&other, 1)?.is_some());
        drop(other);

        drop(opened);
        let reader = RocksSubmoduleStore::open(&via_real)?;
        assert!(path_hashes_at(&reader, 0)?.is_some());
        drop(reader);
        drop(RocksSubmoduleStore::open(&via_link)?);
        let parent_again = RocksSubmoduleStore::open(&parent_link)?;
        assert!(path_hashes_at(&parent_again, 3)?.is_some());
        drop(parent_again);
        Ok(())
    }

    /// A marker that is not RocksDB v1 is refused. Open writes nothing.
    #[test]
    fn foreign_marker_is_refused_and_writes_nothing() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_foreign");
        let path = dir.path().join("index");
        fs::create_dir_all(&path)?;
        let marker = "foreign-layout\n";
        fs::write(path.join(SCHEMA_FILE), marker)?;
        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = err.to_string();
        assert!(text.contains("unrecognised RocksDB index layout"), "{text}");
        assert!(text.contains("RocksDB v1 only"), "{text}");
        assert!(!path.join("CURRENT").is_file());
        assert_eq!(fs::read_to_string(path.join(SCHEMA_FILE))?, marker);
        Ok(())
    }

    /// An existing database that lacks a RocksDB v1 family is refused.
    /// Open does not create the family. The offset family is created with
    /// default options. Prefix families keep their extractors so open fails
    /// on the missing family, not on an extractor mismatch.
    #[test]
    fn missing_known_family_is_refused_and_not_created() -> eyre::Result<()> {
        let cases: &[(&str, &str, &[&str], bool)] = &[
            (
                "submodule_rocks_missing_cf",
                CHUNK_META_BY_OFFSET_CF,
                &[
                    "default",
                    "PlacementIntervals",
                    "DataRootPlacements",
                    "PendingBodyMigrations",
                    "Metadata",
                    "ChunkOffsetsByContentHash",
                ],
                false,
            ),
            (
                "submodule_rocks_missing_placement",
                "PlacementIntervals",
                &[
                    "default",
                    "DataRootPlacements",
                    "PendingBodyMigrations",
                    "Metadata",
                    "ChunkOffsetsByContentHash",
                    CHUNK_META_BY_OFFSET_CF,
                ],
                true,
            ),
        ];
        for &(prefix, missing, names, with_prefix) in cases {
            let dir = temp_dir(prefix);
            let path = dir.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let families = names.iter().map(|name| {
                let opts = if with_prefix {
                    reopen_options(name)
                } else {
                    Options::default()
                };
                rocksdb::ColumnFamilyDescriptor::new(*name, opts)
            });
            {
                let _db = DB::open_cf_descriptors(&db_opts, &path, families)?;
            }
            fs::write(path.join(SCHEMA_FILE), SUBMODULE_SCHEMA_ROCKS_V1)?;
            let before = DB::list_cf(&Options::default(), &path)?;
            let err = RocksSubmoduleStore::open(&path).unwrap_err();
            let text = err.to_string();
            assert!(text.contains(missing), "{text}");
            assert!(text.contains("does not create it empty"), "{text}");
            let after = DB::list_cf(&Options::default(), &path)?;
            assert_eq!(before, after);
            assert!(!after.iter().any(|name| name == missing));
        }
        Ok(())
    }

    /// Metadata key 6. Three little-endian u64 bitsets: compat, ro_compat, incompat.
    const FEATURE_FLAGS_KEY: [u8; 4] = 6_u32.to_le_bytes();

    fn feature_flag_bytes(compat: u64, ro_compat: u64, incompat: u64) -> [u8; 24] {
        let mut bytes = [0_u8; 24];
        bytes[0..8].copy_from_slice(&compat.to_le_bytes());
        bytes[8..16].copy_from_slice(&ro_compat.to_le_bytes());
        bytes[16..24].copy_from_slice(&incompat.to_le_bytes());
        bytes
    }

    /// Writable reopen has to keep each known prefix extractor. Read-only
    /// open accepts default options. A writable open does not.
    fn reopen_options(name: &str) -> Options {
        let mut opts = Options::default();
        if matches!(name, "DataRootPlacements" | "ChunkOffsetsByContentHash") {
            opts.set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(32));
        }
        opts
    }

    fn reopen_for_edit(path: &Path) -> eyre::Result<DB> {
        let names = DB::list_cf(&Options::default(), path)?;
        let mut db_opts = Options::default();
        db_opts.create_if_missing(false);
        db_opts.create_missing_column_families(false);
        let families = names.into_iter().map(|name| {
            let opts = reopen_options(&name);
            rocksdb::ColumnFamilyDescriptor::new(name, opts)
        });
        DB::open_cf_descriptors(&db_opts, path, families).wrap_err("reopen rocksdb for edit")
    }

    fn read_only_value(path: &Path, family: &str, key: &[u8]) -> eyre::Result<Option<Vec<u8>>> {
        let names = DB::list_cf(&Options::default(), path)?;
        let mut db_opts = Options::default();
        db_opts.create_if_missing(false);
        db_opts.create_missing_column_families(false);
        let families = names
            .into_iter()
            .map(|name| rocksdb::ColumnFamilyDescriptor::new(name, Options::default()));
        let db = DB::open_cf_descriptors_read_only(&db_opts, path, families, false)
            .wrap_err("read rocksdb")?;
        let handle = db
            .cf_handle(family)
            .ok_or_else(|| eyre::eyre!("missing column family {family}"))?;
        Ok(db.get_cf(&handle, key)?)
    }

    fn put_metadata_bytes(path: &Path, key: &[u8], value: &[u8]) -> eyre::Result<()> {
        let db = reopen_for_edit(path)?;
        let handle = db
            .cf_handle("Metadata")
            .ok_or_else(|| eyre::eyre!("missing Metadata"))?;
        db.put_cf(&handle, key, value)?;
        Ok(())
    }

    fn delete_metadata_bytes(path: &Path, key: &[u8]) -> eyre::Result<()> {
        let db = reopen_for_edit(path)?;
        let handle = db
            .cf_handle("Metadata")
            .ok_or_else(|| eyre::eyre!("missing Metadata"))?;
        db.delete_cf(&handle, key)?;
        Ok(())
    }

    /// A create, and a later writable open of a database that lost the row,
    /// both store 24 zero bytes. A read-only open does not write the row.
    #[test]
    fn writable_open_stamps_absent_feature_flags_as_zeros() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_feature_stamp");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let zeros = vec![0_u8; 24];
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(zeros.clone())
        );

        delete_metadata_bytes(&path, &FEATURE_FLAGS_KEY)?;
        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(zeros)
        );
        Ok(())
    }

    /// An unknown family and an unknown compat bit both open. Neither is rewritten.
    #[test]
    fn unknown_compat_family_and_bit_open_and_stay_untouched() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_compat");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);

        let flags = feature_flag_bytes(0b101, 0, 0);
        let family = "FutureIndex";
        let payload = b"leave-me";
        {
            let mut db = reopen_for_edit(&path)?;
            db.create_cf(family, &Options::default())?;
            let meta = db
                .cf_handle("Metadata")
                .ok_or_else(|| eyre::eyre!("missing Metadata"))?;
            db.put_cf(&meta, FEATURE_FLAGS_KEY, flags)?;
            let extra = db
                .cf_handle(family)
                .ok_or_else(|| eyre::eyre!("missing {family}"))?;
            db.put_cf(&extra, b"k", payload)?;
        }

        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(flags.to_vec())
        );
        assert_eq!(
            read_only_value(&path, family, b"k")?,
            Some(payload.to_vec())
        );
        let names = DB::list_cf(&Options::default(), &path)?;
        assert!(names.iter().any(|name| name == family), "{names:?}");
        Ok(())
    }

    /// A writable open lists every family. An unknown family must not compact:
    /// default options would rewrite its SSTs. Known families keep compaction.
    #[test]
    fn unknown_family_opens_with_auto_compaction_disabled() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_unknown_cf_compact");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);

        let family = "FutureIndex";
        {
            let mut db = reopen_for_edit(&path)?;
            db.create_cf(family, &Options::default())?;
            let extra = db
                .cf_handle(family)
                .ok_or_else(|| eyre::eyre!("missing {family}"))?;
            db.put_cf(&extra, b"k", b"leave-me")?;
        }

        drop(RocksSubmoduleStore::open(&path)?);
        let opts = persisted_options(&path)?;
        assert_eq!(
            cf_option(&opts, family, "prefix_extractor").as_deref(),
            Some("nullptr"),
            "a family with no prefix extractor still opens"
        );
        assert_eq!(
            cf_option(&opts, family, "disable_auto_compactions").as_deref(),
            Some("true"),
            "{opts}"
        );
        assert_ne!(
            cf_option(&opts, "Metadata", "disable_auto_compactions").as_deref(),
            Some("true"),
            "known families stay on their own compaction setting"
        );
        assert_eq!(
            read_only_value(&path, family, b"k")?,
            Some(b"leave-me".to_vec())
        );
        Ok(())
    }

    /// A newer family with a prefix extractor is not opened for write.
    /// Recovery would flush its WAL with default table options and drop the
    /// extractor. Read-only open does not flush, so the key stays readable.
    #[test]
    fn unknown_prefix_family_refuses_writable_open_and_keeps_the_key() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_unknown_prefix");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);

        let family = "FuturePrefixed";
        let payload = b"leave-me";
        {
            let mut db = reopen_for_edit(&path)?;
            let mut opts = Options::default();
            opts.set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(8));
            db.create_cf(family, &opts)?;
            let extra = db
                .cf_handle(family)
                .ok_or_else(|| eyre::eyre!("missing {family}"))?;
            db.put_cf(&extra, b"k", payload)?;
        }

        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(family), "{text}");
        assert!(text.contains("prefix extractor"), "{text}");
        assert_eq!(
            read_only_value(&path, family, b"k")?,
            Some(payload.to_vec()),
            "the refused open must not rewrite the family"
        );
        Ok(())
    }

    /// Any incompat bit this binary does not define refuses open.
    /// The stored bytes stay.
    #[test]
    fn unknown_incompat_bit_refuses_and_keeps_the_row() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_incompat");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let flags = feature_flag_bytes(0, 0, 1 << 3);
        put_metadata_bytes(&path, &FEATURE_FLAGS_KEY, &flags)?;

        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("too old"), "{text}");
        assert!(text.contains("incompatible feature bits 3 (0x8)"), "{text}");
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(flags.to_vec())
        );
        Ok(())
    }

    /// An unknown ro_compat bit refuses a writable open.
    #[test]
    fn unknown_ro_compat_bit_refuses_writable_open_only() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_ro_compat");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let flags = feature_flag_bytes(0, 1, 0);
        put_metadata_bytes(&path, &FEATURE_FLAGS_KEY, &flags)?;

        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("too old"), "{text}");
        assert!(
            text.contains("read-only compatible feature bits 0 (0x1)"),
            "{text}"
        );
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(flags.to_vec())
        );
        Ok(())
    }

    /// SST, WAL, MANIFEST, and CURRENT bytes. A recovery flush replaces these.
    fn recovery_snapshot(path: &Path) -> eyre::Result<Vec<(String, Vec<u8>)>> {
        let mut rows = Vec::new();
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let keep = name == "CURRENT"
                || name.starts_with("MANIFEST-")
                || name.ends_with(".sst")
                || name.ends_with(".log");
            if !keep {
                continue;
            }
            rows.push((name.into_owned(), fs::read(entry.path())?));
        }
        rows.sort();
        Ok(rows)
    }

    fn assert_same_recovery_files(before: &[(String, Vec<u8>)], after: &[(String, Vec<u8>)]) {
        let names = |rows: &[(String, Vec<u8>)]| -> Vec<(String, usize)> {
            rows.iter()
                .map(|(name, bytes)| (name.clone(), bytes.len()))
                .collect()
        };
        assert_eq!(names(before), names(after), "recovery files changed");
        for (left, right) in before.iter().zip(after.iter()) {
            assert_eq!(left.1, right.1, "bytes changed in {}", left.0);
        }
    }

    /// The refusal must leave the WAL tail in place. A flush would publish an
    /// L0 SST under this binary's table options and retire that log.
    fn assert_refused_open_keeps_recovery_files(
        path: &Path,
        open_err_contains: &str,
    ) -> eyre::Result<()> {
        let before = recovery_snapshot(path)?;
        let wal_bytes: usize = before
            .iter()
            .filter(|(name, _)| name.ends_with(".log"))
            .map(|(_, bytes)| bytes.len())
            .sum();
        assert!(
            wal_bytes > 0,
            "the refusal fixture must leave a non-empty WAL"
        );
        let err = RocksSubmoduleStore::open(path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains(open_err_contains), "{text}");
        assert_same_recovery_files(&before, &recovery_snapshot(path)?);
        Ok(())
    }

    /// An unknown incompat bit sits in the WAL. The refused writable open must
    /// not flush that tail or replace the manifest.
    #[test]
    fn refused_incompat_open_keeps_the_wal() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_incompat_wal");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let flags = feature_flag_bytes(0, 0, 1 << 3);
        put_metadata_bytes(&path, &FEATURE_FLAGS_KEY, &flags)?;
        assert_refused_open_keeps_recovery_files(&path, "incompatible feature bits")?;
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(flags.to_vec())
        );
        Ok(())
    }

    /// An unknown ro_compat bit refuses a writable open the same way.
    #[test]
    fn refused_ro_compat_open_keeps_the_wal() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_ro_compat_wal");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let flags = feature_flag_bytes(0, 1, 0);
        put_metadata_bytes(&path, &FEATURE_FLAGS_KEY, &flags)?;
        assert_refused_open_keeps_recovery_files(&path, "read-only compatible feature bits")?;
        assert_eq!(
            read_only_value(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(flags.to_vec())
        );
        Ok(())
    }

    /// A schema row this binary does not read is refused before recovery flush.
    #[test]
    fn refused_schema_row_open_keeps_the_wal() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_schema_row_wal");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let key = 1_u32.to_le_bytes();
        let foreign = b"irys-submodule-index rocksdb 99\n";
        put_metadata_bytes(&path, &key, foreign)?;
        assert_refused_open_keeps_recovery_files(&path, "unrecognised RocksDB index layout")?;
        assert_eq!(
            read_only_value(&path, "Metadata", &key)?,
            Some(foreign.to_vec())
        );
        Ok(())
    }

    /// The check before a writable open must still let a normal reopen apply
    /// a WAL-only row.
    #[test]
    fn successful_reopen_recovers_a_wal_only_metadata_row() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_wal_only_row");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let key = 9_u32.to_le_bytes();
        let value = b"wal-only-row";
        put_metadata_bytes(&path, &key, value)?;
        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(
            read_only_value(&path, "Metadata", &key)?,
            Some(value.to_vec())
        );
        Ok(())
    }

    fn assert_incomplete_open_refused(path: &Path) -> eyre::Result<()> {
        let err = RocksSubmoduleStore::open(path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("incomplete"), "{text}");
        assert!(text.contains("SCHEMA"), "{text}");
        Ok(())
    }

    /// A non-empty directory with no SCHEMA is not a new database.
    /// `CONVERTING` is an unfinished conversion. A stray file is the same refusal.
    /// Open writes nothing in either case.
    #[test]
    fn incomplete_directory_refuses_and_writes_nothing() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_converting");
        let path = dir.path().join("index");
        fs::create_dir_all(&path)?;
        let sentinel = b"irys-submodule-index convert-incomplete\n";
        fs::write(path.join("CONVERTING"), sentinel)?;
        assert_incomplete_open_refused(&path)?;
        assert_eq!(fs::read(path.join("CONVERTING"))?, sentinel);
        let mut names = Vec::new();
        for entry in fs::read_dir(&path)? {
            names.push(entry?.file_name());
        }
        names.sort();
        assert_eq!(names, vec![std::ffi::OsString::from("CONVERTING")]);

        let dir = temp_dir("submodule_rocks_stray");
        let path = dir.path().join("index");
        fs::create_dir_all(&path)?;
        fs::write(path.join("notes"), b"stray")?;
        assert_incomplete_open_refused(&path)?;
        assert_eq!(fs::read(path.join("notes"))?, b"stray");
        assert!(!path.join("CURRENT").is_file());
        assert!(!path.join(SCHEMA_FILE).exists());
        Ok(())
    }

    /// `CURRENT` without `SCHEMA` and without `CONVERTING` is a crashed first open.
    /// `--replace-incomplete` does not delete that directory.
    #[test]
    fn crashed_first_open_names_delete_not_replace_incomplete() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_fresh_crash");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        fs::remove_file(path.join(SCHEMA_FILE))?;
        assert!(path.join("CURRENT").is_file());
        assert!(!path.join("CONVERTING").exists());
        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("SCHEMA"), "{text}");
        assert!(text.contains("Delete this directory"), "{text}");
        assert!(text.contains("no CONVERTING"), "{text}");
        assert!(!text.contains("with --replace-incomplete"), "{text}");
        assert!(!path.join(SCHEMA_FILE).exists());
        Ok(())
    }

    /// `SCHEMA` already written, with `CONVERTING` still present, is a finished index.
    /// The sentinel is removed after the marker. Open must not refuse it.
    #[test]
    fn schema_beside_converting_still_opens() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_schema_converting");
        let path = dir.path().join("index");
        drop(RocksSubmoduleStore::open(&path)?);
        let sentinel = b"irys-submodule-index convert-incomplete\n";
        fs::write(path.join("CONVERTING"), sentinel)?;
        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(fs::read(path.join("CONVERTING"))?, sentinel);
        assert_eq!(
            fs::read_to_string(path.join(SCHEMA_FILE))?,
            SUBMODULE_SCHEMA_ROCKS_V1
        );
        Ok(())
    }

    /// `SCHEMA` with no `CURRENT` is a finished directory that lost its manifest
    /// pointer. Open must not create an empty index over the SST files.
    /// Restoring `CURRENT` returns the flushed row. An empty directory, which
    /// has neither file, still creates.
    #[test]
    fn schema_without_current_refuses_and_keeps_the_flushed_row() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_schema_no_current");
        let path = dir.path().join("index");
        let offset = PartitionChunkOffset::from(4);
        {
            let store = RocksSubmoduleStore::open(&path)?;
            place_span(&store, 0, 7, H256::repeat_byte(4), 0, 1, 0, &[4])?;
            store.flush_memtables()?;
            assert!(
                store
                    .view(|tx| tx.get_data_path_by_offset(offset))?
                    .is_some()
            );
        }
        let current = fs::read(path.join("CURRENT"))?;
        let manifest_name = String::from_utf8(current.clone())
            .unwrap()
            .trim()
            .to_owned();
        let manifest = fs::read(path.join(&manifest_name))?;
        for entry in fs::read_dir(&path)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".log") {
                fs::remove_file(entry.path())?;
            }
        }
        fs::remove_file(path.join("CURRENT"))?;
        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("not a new database"), "{text}");
        assert!(text.contains("CURRENT"), "{text}");
        assert!(text.contains("Restore"), "{text}");
        assert!(!path.join("CURRENT").is_file());
        assert_eq!(fs::read(path.join(&manifest_name))?, manifest);

        fs::write(path.join("CURRENT"), &current)?;
        let store = RocksSubmoduleStore::open(&path)?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(offset))?
                .is_some(),
            "restoring CURRENT must return the flushed row"
        );
        Ok(())
    }

    /// A RocksDB v1 proof outside every interval is not stored. A covered
    /// offset in the same batch still is. The skipped offset is the result.
    #[test]
    fn uncovered_data_path_is_reported_and_not_stored() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_uncovered_path");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let covered = PartitionChunkOffset::from(1);
        let missing = PartitionChunkOffset::from(4);
        let root = H256::repeat_byte(9);
        let commitment = test_commitment(root, 32);
        store.update(|tx| {
            tx.add_tx_leaf_binding(root, &test_binding(root, root, 32), &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(covered, covered, Some(root))?;
            tx.add_data_root_info(
                commitment,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(1),
                    data_size: 32,
                    data_root: DataRoot(root),
                },
            )
        })?;
        let missed = store.update(|tx| {
            tx.write_data_path_updates(vec![
                (missing, H256::repeat_byte(4), vec![4, 4]),
                (covered, H256::repeat_byte(1), vec![1, 1]),
            ])
        })?;
        assert_eq!(missed, vec![missing]);
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(missing))?
                .is_none()
        );
        assert_eq!(
            store.view(|tx| tx.get_data_path_by_offset(covered))?,
            Some(vec![1, 1])
        );
        store.update(|tx| tx.add_full_data_path(missing, vec![9, 9]))?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(missing))?
                .is_none()
        );
        Ok(())
    }

    /// `clear` is one range tombstone per non-empty index family. It does not
    /// read values. 100k rows plus one large value must finish well under a scan.
    #[test]
    fn clear_of_a_large_index_leaves_only_metadata() -> eyre::Result<()> {
        const ROWS: u32 = 100_000;
        let dir = temp_dir("submodule_rocks_clear_large");
        let path = dir.path().join("index");
        let store = RocksSubmoduleStore::open(&path)?;
        let tx_hash = H256::repeat_byte(9);
        let data_root = H256::repeat_byte(4);
        let data_commitment = test_commitment(data_root, 64);
        store.update(|tx| {
            tx.add_tx_leaf_binding(
                tx_hash,
                &test_binding(data_root, H256::repeat_byte(1), 64),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(ROWS - 1),
                Some(tx_hash),
            )?;
            tx.add_data_root_info(
                data_commitment,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(0),
                    data_size: 64,
                    data_root: DataRoot(data_root),
                },
            )?;
            Ok(())
        })?;
        for start in (0..ROWS).step_by(20_000) {
            let end = start.saturating_add(20_000).min(ROWS);
            store.update(|tx| {
                let updates = (start..end)
                    .map(|offset| {
                        (
                            PartitionChunkOffset::from(offset),
                            H256::repeat_byte((offset % 200) as u8),
                            vec![offset as u8],
                        )
                    })
                    .collect();
                tx.write_data_path_updates(updates)
            })?;
        }
        store.update(|tx| {
            tx.add_full_data_path(PartitionChunkOffset::from(0), vec![7_u8; 256 * 1024])?;
            Ok(())
        })?;
        assert!(store.cf_key_count(Cf::OffsetMeta)? >= usize::try_from(ROWS)?);

        let started = std::time::Instant::now();
        store.clear()?;
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "clear took {elapsed:?}"
        );

        for cf in families() {
            if matches!(cf, Cf::Metadata) {
                continue;
            }
            assert_eq!(store.cf_key_count(cf)?, 0, "{}", cf.name());
        }
        assert_eq!(store.cf_key_count(Cf::Metadata)?, 2);
        let payload = store
            .read_raw_metadata(MetadataKey::DBSchemaVersion)?
            .expect("schema row");
        assert_eq!(payload, SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes());
        assert!(
            store
                .view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(50_000)))?
                .is_none()
        );
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(0)))?
                .is_none()
        );
        assert!(
            store
                .view(|tx| tx.get_data_root_infos_for_commitment(data_commitment))?
                .is_none()
        );
        assert_eq!(store.interval_row_count()?, 0);
        drop(store);

        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(store.cf_key_count(Cf::OffsetMeta)?, 0);
        assert_eq!(store.cf_key_count(Cf::Metadata)?, 2);
        assert_eq!(
            store
                .read_raw_metadata(MetadataKey::DBSchemaVersion)?
                .expect("schema row"),
            SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes()
        );
        Ok(())
    }

    /// Proof writes, rewrites, clears, presence drops, and a full clear
    /// never write the retired content-hash family.
    #[test]
    fn data_proofs_leave_the_retired_content_family_empty() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_retired_content");
        let path = dir.path().join("index");
        let store = RocksSubmoduleStore::open(&path)?;
        // A data path needs a covering interval. Offsets 4 and 9 sit inside it.
        place_span(&store, 0, 20, H256::repeat_byte(9), 0, 1, 0, &[])?;
        let at4 = PartitionChunkOffset::from(4);
        let at9 = PartitionChunkOffset::from(9);
        store.update(|tx| {
            tx.add_full_data_path(at4, stored_proof(1))?;
            tx.add_full_data_path(at4, stored_proof(2))?;
            tx.add_full_data_path(at9, stored_proof(1))?;
            Ok(())
        })?;
        assert_retired_content_family_is_empty(&store)?;
        drop(store);
        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(
            store.view(|tx| tx.get_data_path_by_offset(at4))?,
            Some(stored_proof(2))
        );
        store.update(|tx| tx.clear_paths_in_inclusive_range(at9, at9))?;
        store.drop_presence_in_ranges(&[(at4, at4)])?;
        assert_retired_content_family_is_empty(&store)?;
        store.update(|tx| {
            tx.add_full_data_path(at4, stored_proof(1))?;
            tx.add_full_data_path(at9, vec![7_u8; 32])?;
            Ok(())
        })?;
        store.clear()?;
        assert_retired_content_family_is_empty(&store)?;
        Ok(())
    }

    /// `audit_index` reports a row left in the retired content-hash family.
    #[test]
    fn audit_reports_a_row_in_the_retired_content_family() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_retired_content_row");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        place_span(&store, 0, 7, H256::repeat_byte(4), 0, 1, 0, &[1])?;
        assert!(store.audit_index()?.is_empty());
        let handle = cf_handle(&store.db, Cf::Content)?;
        store.db.put_cf(&handle, [1_u8; 36], [])?;
        let findings = store.audit_index()?;
        assert!(
            findings
                .iter()
                .any(|line| line.contains("retired content-hash family")),
            "{findings:?}"
        );
        Ok(())
    }

    /// `audit_index` reports a row left in the retired pending-body-migration family.
    #[test]
    fn audit_reports_a_row_in_the_retired_pending_family() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_retired_pending_row");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        place_span(&store, 0, 7, H256::repeat_byte(4), 0, 1, 0, &[1])?;
        assert!(store.audit_index()?.is_empty());
        let handle = cf_handle(&store.db, Cf::Pending)?;
        store.db.put_cf(
            &handle,
            encode_key(PartitionChunkOffset::from(1)),
            [0_u8; 88],
        )?;
        let findings = store.audit_index()?;
        assert!(
            findings
                .iter()
                .any(|line| line.contains("retired pending-body-migration family")),
            "{findings:?}"
        );
        Ok(())
    }

    /// Pre-upgrade RocksDB v1 databases with stale rows in `PendingBodyMigrations`
    /// open cleanly in read-only mode without mutating disk, and writable open
    /// durably clears all stale rows while keeping live data intact.
    #[test]
    fn retired_pending_family_read_only_preserves_and_writable_open_clears() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_retired_pending_upgrade");
        let path = dir.path().join("index");
        let root = H256::repeat_byte(7);
        let stale_keys = [
            encode_key(PartitionChunkOffset::from(0)),
            encode_key(PartitionChunkOffset::from(42)),
            encode_key(PartitionChunkOffset::from(u32::MAX)),
        ];
        {
            let store = RocksSubmoduleStore::open(&path)?;
            place_span(&store, 0, 7, root, 0, 1, 0, &[1])?;
            store.update(|tx| {
                tx.replace_chunk_intervals(&[ChunkIntervalRow {
                    start: PartitionChunkOffset::from(0),
                    end: PartitionChunkOffset::from(7),
                    chunk_type: ChunkIntervalType::Data,
                }])
            })?;
            // Simulate a pre-upgrade DB containing stale PendingBodyMigrations rows.
            let handle = cf_handle(&store.db, Cf::Pending)?;
            for (idx, key) in stale_keys.iter().enumerate() {
                store.db.put_cf(&handle, key, [idx as u8; 88])?;
            }
            store.flush_memtables()?;
            assert_eq!(store.cf_key_count(Cf::Pending)?, stale_keys.len());
        }

        // 1. Read-only open succeeds and does NOT mutate disk.
        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&path)?,
            ReadOnlyChunkLabels::Migrated { has_labels: true }
        );
        {
            let ro_db = open_db_read_only(&path)?;
            let handle = cf_handle(&ro_db, Cf::Pending)?;
            let mut iter = ro_db.raw_iterator_cf_opt(&handle, full_scan_options());
            iter.seek_to_first();
            let mut found = Vec::new();
            while let Some(key) = iter.key() {
                found.push(key.to_vec());
                iter.next();
            }
            iter.status()?;
            assert_eq!(
                found, stale_keys,
                "read-only open must not clear or mutate stale PendingBodyMigrations rows"
            );
        }

        // 2. Writable open succeeds, clears all stale rows, and preserves live rows.
        {
            let store = RocksSubmoduleStore::open(&path)?;
            assert_eq!(store.cf_key_count(Cf::Pending)?, 0);
            assert!(store.audit_index()?.is_empty());
            assert!(
                store
                    .view(|tx| tx.placement_at(PartitionChunkOffset::from(1)))?
                    .is_some(),
                "live placements survive pending-family cleanup"
            );
            assert_eq!(
                store.view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(1)))?,
                Some(stored_proof(1))
            );
        }

        // 3. Cleanup is durable on a subsequent read-only open.
        {
            let ro_db = open_db_read_only(&path)?;
            let handle = cf_handle(&ro_db, Cf::Pending)?;
            let mut iter = ro_db.raw_iterator_cf_opt(&handle, full_scan_options());
            iter.seek_to_first();
            assert!(
                iter.key().is_none(),
                "PendingBodyMigrations must remain empty after writable open"
            );
            iter.status()?;
        }
        Ok(())
    }

    /// A clear drops the proof and checksum rows in its span. A neighbor
    /// outside the span stays. A failed synced write leaves every row.
    #[test]
    fn clear_drops_the_span_and_keeps_the_commit_atomic() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_clear_stream");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let kept = 50_u32;
        place_span(
            &store,
            0,
            kept,
            H256::repeat_byte(4),
            0,
            1,
            0,
            &[1, 20, 39, kept],
        )?;
        let checksums: Vec<u32> = (0..=39)
            .filter(|offset| !matches!(offset, 1 | 20 | 39))
            .collect();
        store.update(|tx| {
            let rows = checksums
                .iter()
                .copied()
                .map(|offset| PackedOffsetRow {
                    offset: PartitionChunkOffset::from(offset),
                    crc: Some(offset),
                    proof: None,
                })
                .collect();
            tx.write_packed_offset_rows(rows)
        })?;
        store.fail_next_synced_write();
        let err = store
            .update(|tx| {
                tx.clear_paths_in_inclusive_range(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(39),
                )
            })
            .unwrap_err();
        assert!(err.to_string().contains("injected"), "{err}");
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(1)))?
                .is_some(),
            "a rejected clear leaves the proof row"
        );
        assert!(
            store
                .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(2)))?
                .is_some(),
            "a rejected clear leaves the checksum row"
        );
        assert!(store.wal_sync_failed());
        drop(store);

        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(39),
            )
        })?;
        for offset in [1_u32, 20, 39] {
            assert!(
                store
                    .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(offset)))?
                    .is_none(),
                "offset {offset} proof remains"
            );
        }
        for offset in &checksums {
            assert!(
                store
                    .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(*offset)))?
                    .is_none(),
                "checksum {offset} remains"
            );
        }
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(kept)))?
                .is_some()
        );
        assert_retired_content_family_is_empty(&store)?;
        Ok(())
    }

    /// A key that is not a 4-byte offset is inside the span, not its end.
    ///
    /// A read of a span that holds it fails. A read that ends before it, or
    /// starts after it, still reads. A clear of the span drops it with the
    /// span's rows.
    #[test]
    fn short_offset_key_fails_the_span_reads_and_a_clear_drops_it() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_short_offset_key");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        place_span(&store, 0, 20, H256::repeat_byte(4), 0, 1, 0, &[2, 10])?;
        let checksum = PartitionChunkOffset::from(12_u32);
        store.update(|tx| {
            tx.write_packed_offset_rows(vec![PackedOffsetRow {
                offset: checksum,
                crc: Some(12),
                proof: None,
            }])
        })?;
        // Sorts after offset 5 and before offset 6, inside `[0, 20]`.
        let short_key = [0_u8, 0, 0, 5, 0];
        let handle = cf_handle(&store.db, Cf::OffsetMeta)?;
        store.db.put_cf(&handle, short_key, [])?;
        store.db.flush_cf(&handle)?;

        let hashes_wide = store.view(|tx| {
            tx.path_hashes_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(20),
            )
        });
        assert!(
            hashes_wide
                .as_ref()
                .is_err_and(|err| err.to_string().contains("not an offset")),
            "{hashes_wide:?}"
        );
        let metas_wide = store.view(|tx| {
            tx.offset_metas_in_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(20),
            )
        });
        assert!(
            metas_wide
                .as_ref()
                .is_err_and(|err| err.to_string().contains("not an offset")),
            "{metas_wide:?}"
        );

        let before = store.view(|tx| {
            tx.path_hashes_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(4),
            )
        })?;
        assert_eq!(
            before
                .iter()
                .map(|(offset, _)| offset.0)
                .collect::<Vec<_>>(),
            vec![2]
        );
        let after_key = store.view(|tx| {
            tx.offset_metas_in_range(
                PartitionChunkOffset::from(6),
                PartitionChunkOffset::from(20),
            )
        })?;
        assert_eq!(
            after_key
                .iter()
                .map(|(offset, _)| offset.0)
                .collect::<Vec<_>>(),
            vec![10, 12]
        );

        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(20),
            )
        })?;
        assert!(
            store.db.get_cf(&handle, short_key)?.is_none(),
            "the clear drops the short key"
        );
        for offset in [2_u32, 10] {
            assert!(
                store
                    .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(offset)))?
                    .is_none(),
                "offset {offset} proof remains"
            );
            assert!(
                store
                    .view(|tx| tx.placement_at(PartitionChunkOffset::from(offset)))?
                    .is_none()
            );
        }
        assert!(store.view(|tx| tx.get_offset_meta(checksum))?.is_none());
        let metas = store.view(|tx| {
            tx.offset_metas_in_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(20),
            )
        })?;
        assert!(metas.is_empty(), "{metas:?}");
        Ok(())
    }

    fn put_checksums(store: &RocksSubmoduleStore, offsets: &[u32]) -> eyre::Result<()> {
        store.update(|tx| {
            let rows = offsets
                .iter()
                .copied()
                .map(|offset| PackedOffsetRow {
                    offset: PartitionChunkOffset::from(offset),
                    crc: Some(offset),
                    proof: None,
                })
                .collect();
            tx.write_packed_offset_rows(rows)?;
            Ok(())
        })
    }

    fn put_raw_metadata(
        store: &RocksSubmoduleStore,
        key: MetadataKey,
        value: &[u8],
    ) -> eyre::Result<()> {
        let handle = cf_handle(&store.db, Cf::Metadata)?;
        store.db.put_cf(&handle, encode_key(key), value)?;
        store.db.flush_cf(&handle)?;
        Ok(())
    }

    /// An index from before commitment keys that holds only packed entropy:
    /// the row is upgraded, the SCHEMA file and every row stay.
    #[test]
    fn submodule_index_without_data_rows_upgrades_in_place() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_upgrade_entropy");
        let path = dir.path().join("index");
        let partition_hash = [7_u8; 32];
        let before = {
            let store = RocksSubmoduleStore::open(&path)?;
            put_checksums(&store, &[0, 1, 2])?;
            put_raw_metadata(&store, MetadataKey::PartitionHash, &partition_hash)?;
            put_raw_metadata(
                &store,
                MetadataKey::DBSchemaVersion,
                SUBMODULE_SCHEMA_ROCKS_V1.as_bytes(),
            )?;
            store.view(|tx| {
                tx.offset_metas_in_range(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(2),
                )
            })?
        };
        assert_eq!(before.len(), 3);

        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(
            store
                .read_raw_metadata(MetadataKey::DBSchemaVersion)?
                .as_deref(),
            Some(SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes())
        );
        assert_eq!(
            fs::read_to_string(path.join(SCHEMA_FILE))?,
            SUBMODULE_SCHEMA_ROCKS_V1
        );
        let after = store.view(|tx| {
            tx.offset_metas_in_range(PartitionChunkOffset::from(0), PartitionChunkOffset::from(2))
        })?;
        assert_eq!(after, before, "entropy checksum rows must stay");
        let handle = cf_handle(&store.db, Cf::Metadata)?;
        assert_eq!(
            store
                .db
                .get_cf(&handle, encode_key(MetadataKey::PartitionHash))?
                .as_deref(),
            Some(partition_hash.as_slice())
        );
        Ok(())
    }

    /// An index from before commitment keys that holds data is refused, and
    /// its row and data rows stay for the reset.
    #[test]
    fn submodule_index_with_data_rows_refuses_to_open() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_refuse_data");
        let path = dir.path().join("index");
        {
            let store = RocksSubmoduleStore::open(&path)?;
            place_span(&store, 0, 7, H256::repeat_byte(2), 0, 1, 0, &[3])?;
            put_raw_metadata(
                &store,
                MetadataKey::DBSchemaVersion,
                SUBMODULE_SCHEMA_ROCKS_V1.as_bytes(),
            )?;
        }
        let err = RocksSubmoduleStore::open(&path).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("network must reset"), "{text}");

        assert_eq!(
            read_only_value(&path, "Metadata", &encode_key(MetadataKey::DBSchemaVersion))?
                .as_deref(),
            Some(SUBMODULE_SCHEMA_ROCKS_V1.as_bytes())
        );
        let db = open_db_read_only(&path)?;
        let handle = cf_handle(&db, Cf::Interval)?;
        assert_eq!(db.iterator_cf(&handle, IteratorMode::Start).count(), 1);
        Ok(())
    }

    fn put_raw_offset_key(store: &RocksSubmoduleStore, key: &[u8]) -> eyre::Result<()> {
        let handle = cf_handle(&store.db, Cf::OffsetMeta)?;
        store.db.put_cf(&handle, key, [])?;
        store.db.flush_cf(&handle)?;
        Ok(())
    }

    /// A non-offset key at or past the exclusive end ends the checksum scan.
    /// The same shape of key inside the span still fails it. A hole is still
    /// missing when a key past the span follows the rows.
    #[test]
    fn offset_crc_missing_stops_at_a_key_past_the_span() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_crc_past_span");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        put_checksums(&store, &[0, 1, 2, 3, 4])?;
        let complete = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(0), PartitionChunkOffset::from(4))
        })?;
        assert!(
            !complete,
            "a span with a checksum at every offset is complete"
        );

        // encode(5) is the exclusive end of [0, 4]. This key sorts after it.
        put_raw_offset_key(&store, &[0, 0, 0, 5, 0])?;
        let past = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(0), PartitionChunkOffset::from(4))
        });
        let Ok(false) = past else {
            panic!("span is complete, got {past:?}");
        };
        let tail = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(3), PartitionChunkOffset::from(4))
        })?;
        assert!(!tail, "the tail is complete; the key past it is not a hole");

        let holed = temp_dir("submodule_rocks_crc_hole_then_past");
        let store = RocksSubmoduleStore::open(holed.path().join("index"))?;
        put_checksums(&store, &[0, 1, 3, 4])?;
        put_raw_offset_key(&store, &[0, 0, 0, 5, 0])?;
        let missing = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(0), PartitionChunkOffset::from(4))
        })?;
        assert!(missing, "offset 2 has no checksum");
        let tail = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(3), PartitionChunkOffset::from(4))
        })?;
        assert!(!tail, "offsets 3 and 4 are present");

        let inside = temp_dir("submodule_rocks_crc_inside_span");
        let store = RocksSubmoduleStore::open(inside.path().join("index"))?;
        put_checksums(&store, &[0, 1, 2, 3, 4])?;
        // After offset 4 and before encode(5), so it is still inside [0, 4].
        put_raw_offset_key(&store, &[0, 0, 0, 4, 0])?;
        let scanned = store.view(|tx| {
            tx.offset_crc_missing(PartitionChunkOffset::from(0), PartitionChunkOffset::from(4))
        });
        assert!(
            scanned
                .as_ref()
                .is_err_and(|err| err.to_string().contains("not an offset")),
            "{scanned:?}"
        );
        Ok(())
    }

    #[test]
    fn checksum_only_row_is_not_a_stored_proof() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_crc_only");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let entropy = PartitionChunkOffset::from(2);
        let data = PartitionChunkOffset::from(4);
        place_span(&store, 0, 7, H256::repeat_byte(3), 0, 1, 0, &[4])?;
        store.update(|tx| {
            tx.write_packed_offset_rows(vec![
                PackedOffsetRow {
                    offset: entropy,
                    crc: Some(0x1111),
                    proof: None,
                },
                PackedOffsetRow {
                    offset: data,
                    crc: Some(0x2222),
                    proof: None,
                },
            ])
        })?;
        assert!(store.view(|tx| tx.get_data_path_by_offset(data))?.is_none());
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(entropy))?
                .is_none()
        );
        let meta = store
            .view(|tx| tx.get_offset_meta(entropy))?
            .expect("checksum row");
        assert_eq!(meta.crc, Some(0x1111));
        assert!(meta.proof.is_none());
        let hashes = store.view(|tx| tx.path_hashes_in_inclusive_range(entropy, entropy))?;
        assert!(
            hashes.iter().all(|(offset, _)| *offset != entropy),
            "a checksum-only row is not a data-path range entry: {hashes:?}"
        );
        let findings = store.audit_index()?;
        assert!(
            findings.iter().all(|line| !line.contains("data path")),
            "{findings:?}"
        );

        store.update(|tx| tx.add_full_data_path(data, stored_proof(4)))?;
        let kept = store
            .view(|tx| tx.get_offset_meta(data))?
            .expect("proof keeps the checksum");
        assert_eq!(kept.crc, Some(0x2222));
        assert!(kept.proof.is_some());
        let removed = store.retain_entropy_crc_rows(&[(data, data)])?;
        assert_eq!(removed.data_path_rows, 1);
        assert!(
            store.view(|tx| tx.get_offset_meta(data))?.is_none(),
            "an entropy span drops a proof row, checksum included"
        );
        assert!(store.view(|tx| tx.get_offset_meta(entropy))?.is_some());
        Ok(())
    }

    fn assert_no_orphans(store: &RocksSubmoduleStore) -> eyre::Result<()> {
        let orphans = store.audit_index()?;
        assert!(orphans.is_empty(), "{orphans:?}");
        assert_retired_content_family_is_empty(store)
    }

    fn assert_retired_content_family_is_empty(store: &RocksSubmoduleStore) -> eyre::Result<()> {
        assert_eq!(store.cf_key_count(Cf::Content)?, 0);
        Ok(())
    }

    /// A two-hash data chunk proof. The first hash is all `byte`.
    fn stored_proof(byte: u8) -> Vec<u8> {
        let mut proof = vec![0_u8; 64];
        proof[..32].fill(byte);
        proof
    }

    fn write_test_placement(
        tx: &mut RocksWrite<'_>,
        start: u32,
        data_root: H256,
        data_commitment: DataCommitment,
        path_hash: H256,
        block_height: u64,
        tx_index: u32,
    ) -> eyre::Result<()> {
        let end = start + 1;
        let binding = test_binding(data_root, path_hash, 64);
        assert_eq!(binding.data_commitment(&Geometry::TESTING), data_commitment);
        tx.note_placement_origin(0, block_height, tx_index)?;
        tx.add_tx_leaf_binding(path_hash, &binding, &Geometry::TESTING)?;
        tx.add_tx_path_hash_to_offset_range(
            PartitionChunkOffset(start),
            PartitionChunkOffset(end),
            Some(path_hash),
        )?;
        tx.add_data_root_info(
            data_commitment,
            &DataRootInfo {
                start_offset: RelativeChunkOffset(i32::try_from(start).expect("test offset")),
                data_size: 64,
                data_root: DataRoot(data_root),
            },
        )?;
        tx.add_full_data_path(PartitionChunkOffset(start), stored_proof(start as u8))
    }

    #[test]
    fn zero_data_root_placement_fills_and_reads_back() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_zero_data_root");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let data_root = H256::zero();
        let data_commitment = test_commitment(data_root, 64);
        assert_ne!(data_commitment.0, H256::zero());

        store.update(|tx| {
            write_test_placement(
                tx,
                2,
                data_root,
                data_commitment,
                H256::repeat_byte(11),
                7,
                0,
            )
        })?;

        let placements = store.view(|tx| tx.placements_for_data_commitment(data_commitment))?;
        assert_eq!(placements.len(), 1);
        assert_eq!(placements[0].data_root, DataRoot(data_root));
        assert_eq!(placements[0].data_commitment, data_commitment);
        assert_eq!(placements[0].data_size, 64);

        store.view(|tx| {
            let interval = tx
                .tx_interval_at(PartitionChunkOffset(2))?
                .expect("zero-root interval");
            assert_eq!(tx.interval_data_root(&interval)?, data_root);
            assert_eq!(tx.interval_data_commitment(&interval)?, data_commitment);
            assert_eq!(
                tx.get_path_hashes_by_offset(PartitionChunkOffset(2))?
                    .expect("covered offset")
                    .tx_path_hash,
                Some(data_root)
            );
            let rows = tx
                .path_hashes_in_inclusive_range(PartitionChunkOffset(2), PartitionChunkOffset(2))?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.tx_path_hash, Some(data_root));
            Ok(())
        })?;
        assert_no_orphans(&store)
    }

    fn assert_zero_root_batch(zero_first: bool) -> eyre::Result<()> {
        let dir = temp_dir(if zero_first {
            "submodule_rocks_zero_root_first"
        } else {
            "submodule_rocks_zero_root_last"
        });
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let zero_root = H256::zero();
        let normal_root = H256::repeat_byte(9);
        let zero_commitment = test_commitment(zero_root, 64);
        let normal_commitment = test_commitment(normal_root, 64);
        let placements = if zero_first {
            [
                (zero_root, zero_commitment, H256::repeat_byte(11)),
                (normal_root, normal_commitment, H256::repeat_byte(12)),
            ]
        } else {
            [
                (normal_root, normal_commitment, H256::repeat_byte(12)),
                (zero_root, zero_commitment, H256::repeat_byte(11)),
            ]
        };

        store.update(|tx| {
            for (index, (data_root, data_commitment, path_hash)) in
                placements.into_iter().enumerate()
            {
                write_test_placement(
                    tx,
                    u32::try_from(index).expect("test index") * 2,
                    data_root,
                    data_commitment,
                    path_hash,
                    8,
                    u32::try_from(index).expect("test index"),
                )?;
            }
            Ok(())
        })?;

        for (data_root, data_commitment) in [
            (zero_root, zero_commitment),
            (normal_root, normal_commitment),
        ] {
            let indexed = store.view(|tx| tx.placements_for_data_commitment(data_commitment))?;
            assert_eq!(indexed.len(), 1);
            assert_eq!(indexed[0].data_root, DataRoot(data_root));
            assert_eq!(indexed[0].data_size, 64);
            assert_eq!(indexed[0].block_height, Some(8));
        }
        assert_no_orphans(&store)
    }

    #[test]
    fn zero_data_root_then_normal_tx_index_in_one_batch() -> eyre::Result<()> {
        assert_zero_root_batch(true)
    }

    #[test]
    fn normal_then_zero_data_root_tx_index_in_one_batch() -> eyre::Result<()> {
        assert_zero_root_batch(false)
    }

    fn place_span(
        store: &RocksSubmoduleStore,
        start: u32,
        end: u32,
        data_root: H256,
        ledger: u32,
        block_height: u64,
        tx_index: u32,
        data_at: &[u32],
    ) -> eyre::Result<()> {
        let path_hash = H256::repeat_byte(data_root.0[0]);
        let data_size = u64::from(end - start + 1) * 32;
        let binding = test_binding(data_root, path_hash, data_size);
        let data_commitment = binding.data_commitment(&Geometry::TESTING);
        store.update(|tx| {
            tx.note_placement_origin(ledger, block_height, tx_index)?;
            tx.add_tx_leaf_binding(path_hash, &binding, &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(start),
                PartitionChunkOffset::from(end),
                Some(path_hash),
            )?;
            tx.add_data_root_info(
                data_commitment,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(i32::try_from(start).expect("start")),
                    data_size,
                    data_root: DataRoot(data_root),
                },
            )?;
            for offset in data_at {
                tx.add_full_data_path(
                    PartitionChunkOffset::from(*offset),
                    stored_proof(*offset as u8),
                )?;
            }
            Ok(())
        })
    }

    #[test]
    fn placement_read_refuses_a_stale_root_or_size() -> eyre::Result<()> {
        let dir = temp_dir("submodule_stale_placement");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let root = H256::repeat_byte(1);
        place_span(&store, 0, 1, root, 0, 7, 1, &[])?;
        let commitment = test_commitment(root, 64);
        let key = records::data_root_key(&commitment, 0);
        let handle = cf_handle(&store.db, Cf::DataRoots)?;
        for (data_root, data_size) in [(root.0, 63), ([2; 32], 64)] {
            let stale = records::DataRootPlacement {
                end: 1,
                tx_start: 0,
                data_root,
                data_size,
            };
            store
                .db
                .put_cf(&handle, key, records::encode_data_root(&stale))?;
            let err = store
                .view(|tx| tx.placements_for_data_commitment(commitment))
                .unwrap_err();
            assert!(
                err.to_string().contains("does not match its interval"),
                "{err}"
            );
        }
        Ok(())
    }

    #[test]
    fn data_root_prefix_seek_preserves_storage_and_overlay_reads() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_data_root_prefix_seek");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let present = H256::repeat_byte(0x41);
        let other = H256::repeat_byte(0x42);
        place_span(&store, 2, 3, present, 0, 7, 1, &[2])?;
        place_span(&store, 10, 11, present, 0, 7, 2, &[10])?;
        store.flush_memtables()?;
        place_span(&store, 20, 21, present, 0, 7, 3, &[20])?;
        place_span(&store, 40, 40, other, 0, 7, 4, &[40])?;

        let present_commitment = test_commitment(present, 64);
        let other_commitment = test_commitment(other, 32);
        let placements = store.view(|tx| tx.placements_for_data_commitment(present_commitment))?;
        assert_eq!(
            placements
                .iter()
                .map(|placement| placement.start.0)
                .collect::<Vec<_>>(),
            vec![2, 10, 20],
            "the prefix seek must merge persisted and memtable rows"
        );

        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "RocksRead<'_> lifetime parameter requires an HRTB closure"
        )]
        let entries = store.view(|tx| tx.data_root_entries())?;
        assert_eq!(
            entries.len(),
            2,
            "the full scan must return both commitments"
        );
        let present_infos = entries
            .iter()
            .find(|(commitment, _)| *commitment == present_commitment)
            .expect("present commitment");
        assert_eq!(
            present_infos
                .1
                .0
                .iter()
                .map(|info| info.start_offset.0)
                .collect::<Vec<_>>(),
            vec![2, 10, 20],
            "the full scan must cross prefixes and retain every row"
        );
        assert!(
            entries
                .iter()
                .any(|(commitment, infos)| *commitment == other_commitment && infos.0.len() == 1),
            "the full scan must include the other commitment"
        );

        let staged = H256::repeat_byte(0x43);
        let staged_commitment = test_commitment(staged, 64);
        store.update(|tx| {
            tx.add_tx_leaf_binding(
                staged,
                &test_binding(staged, staged, 64),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(30),
                PartitionChunkOffset::from(31),
                Some(staged),
            )?;
            tx.add_data_root_info(
                staged_commitment,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(30),
                    data_size: 64,
                    data_root: DataRoot(staged),
                },
            )?;
            let staged_placements = tx.placements_for_data_commitment(staged_commitment)?;
            assert_eq!(staged_placements.len(), 1, "a staged put must be visible");
            assert_eq!(staged_placements[0].start, PartitionChunkOffset::from(30));

            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(2),
                PartitionChunkOffset::from(3),
            )?;
            let remaining = tx.placements_for_data_commitment(present_commitment)?;
            assert_eq!(
                remaining
                    .iter()
                    .map(|placement| placement.start.0)
                    .collect::<Vec<_>>(),
                vec![10, 20],
                "a staged delete must hide the persisted row"
            );
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn data_root_prefix_seek_uses_bloom_for_missing_commitment() -> eyre::Result<()> {
        use rocksdb::statistics::Ticker::{LastLevelSeekFiltered, NonLastLevelSeekFiltered};

        let dir = temp_dir("submodule_rocks_data_root_bloom");
        let store = RocksSubmoduleStore::open_with_stats(
            dir.path().join("index"),
            RocksTuning::baseline(),
        )?;
        place_span(&store, 2, 3, H256::repeat_byte(0x41), 0, 7, 1, &[2])?;
        place_span(&store, 10, 11, H256::repeat_byte(0x70), 0, 7, 2, &[10])?;
        store.flush_memtables()?;

        let statistics = store.stats.as_ref().expect("statistics enabled");
        // Iterator prefix rejections use the seek-filtered tickers. The
        // prefix-bloom checked/useful tickers belong to the point-get path.
        let filtered_before = statistics
            .get_ticker_count(LastLevelSeekFiltered)
            .saturating_add(statistics.get_ticker_count(NonLastLevelSeekFiltered));
        for byte in 0x50..0x60 {
            let missing = DataCommitment(H256::repeat_byte(byte));
            assert!(
                store
                    .view(|tx| tx.placements_for_data_commitment(missing))?
                    .is_empty(),
                "a missing commitment must remain a clean miss"
            );
        }
        let filtered_after = statistics
            .get_ticker_count(LastLevelSeekFiltered)
            .saturating_add(statistics.get_ticker_count(NonLastLevelSeekFiltered));
        assert!(
            filtered_after > filtered_before,
            "prefix bloom did not reject a sorted-string table seek: before {filtered_before}, after {filtered_after}"
        );
        Ok(())
    }

    /// Overwrite, uninitialized rollback, expiry, and reset leave no row
    /// outside a live interval.
    #[test]
    fn rows_stay_inside_live_intervals() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_no_leak");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let root_a = H256::repeat_byte(4);
        let root_b = H256::repeat_byte(5);
        place_span(&store, 0, 19, root_a, 1, 42, 3, &[0, 8, 19])?;
        assert_no_orphans(&store)?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(8)))?
                .is_some()
        );
        let at_zero = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(0)))?
            .expect("placement");
        assert_eq!(at_zero.data_root.0, root_a);
        assert_eq!(at_zero.ledger, Some(1));
        assert_eq!(at_zero.block_height, Some(42));
        assert_eq!(at_zero.tx_index, Some(3));
        assert_eq!(at_zero.end, PartitionChunkOffset::from(19));

        // Model the coverage-clear step before rollback replay reuses this slice.
        store.update(|tx| {
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(8),
                PartitionChunkOffset::from(11),
                None,
            )
        })?;
        place_span(&store, 8, 11, root_b, 0, 7, 1, &[8])?;
        assert_no_orphans(&store)?;
        let left = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(0)))?
            .expect("left remnant");
        assert_eq!(left.data_root.0, root_a);
        assert_eq!(left.end, PartitionChunkOffset::from(7));
        assert_eq!(left.block_height, Some(42));
        let middle = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(9)))?
            .expect("overwrite");
        assert_eq!(middle.data_root.0, root_b);
        assert_eq!(middle.ledger, Some(0));
        assert_eq!(middle.tx_index, Some(1));
        assert_eq!(middle.start, PartitionChunkOffset::from(8));
        assert_eq!(middle.end, PartitionChunkOffset::from(11));
        let right = store
            .view(|tx| tx.placement_at(PartitionChunkOffset::from(15)))?
            .expect("right remnant");
        assert_eq!(right.data_root.0, root_a);
        assert_eq!(right.start, PartitionChunkOffset::from(12));
        assert_eq!(right.tx_index, Some(3));

        let hole = [(PartitionChunkOffset::from(4), PartitionChunkOffset::from(6))];
        store.drop_presence_in_ranges(&hole)?;
        store.drop_uninitialized_coverage(&hole, 32)?;
        assert_no_orphans(&store)?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(0)))?
                .is_some()
        );
        assert!(
            store
                .view(|tx| tx.placement_at(PartitionChunkOffset::from(5)))?
                .is_none()
        );
        let for_b =
            store.view(|tx| tx.placements_for_data_commitment(test_commitment(root_b, 4 * 32)))?;
        assert_eq!(for_b.len(), 1);
        assert_eq!(for_b[0].start, PartitionChunkOffset::from(8));

        let expired = [(
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(19),
        )];
        store.drop_presence_in_ranges(&expired)?;
        store.drop_uninitialized_coverage(&expired, 32)?;
        assert_no_orphans(&store)?;
        for cf in [
            Cf::Interval,
            Cf::OffsetMeta,
            Cf::DataRoots,
            Cf::Pending,
            Cf::Content,
        ] {
            assert_eq!(store.cf_key_count(cf)?, 0, "{}", cf.name());
        }

        place_span(&store, 1, 2, root_a, 1, 9, 0, &[1])?;
        assert_no_orphans(&store)?;
        store.clear()?;
        assert_no_orphans(&store)?;
        for cf in [
            Cf::Interval,
            Cf::OffsetMeta,
            Cf::DataRoots,
            Cf::Pending,
            Cf::Content,
        ] {
            assert_eq!(store.cf_key_count(cf)?, 0, "{}", cf.name());
        }
        assert_eq!(store.cf_key_count(Cf::Metadata)?, 2);
        Ok(())
    }

    #[test]
    fn refuses_an_unbound_interval_and_an_unowned_info() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_owned");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let root = H256::repeat_byte(4);
        let hash = H256::repeat_byte(6);
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(0),
            data_size: 32,
            data_root: DataRoot(root),
        };
        let err = store
            .update(|tx| {
                tx.add_tx_path_hash_to_offset_range(
                    PartitionChunkOffset::from(0),
                    PartitionChunkOffset::from(1),
                    Some(hash),
                )
            })
            .unwrap_err();
        assert!(err.to_string().contains("leaf binding"), "{err}");
        let err = store
            .update(|tx| tx.add_data_root_info(test_commitment(root, 32), &info))
            .unwrap_err();
        assert!(err.to_string().contains("no unfilled placement"), "{err}");
        store.update(|tx| {
            let commitment = test_commitment(root, 32);
            tx.add_tx_leaf_binding(
                hash,
                &test_binding(root, H256::repeat_byte(1), 32),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(1),
                Some(hash),
            )?;
            let zero = DataRootInfo {
                start_offset: RelativeChunkOffset(0),
                data_size: 0,
                data_root: DataRoot(root),
            };
            let err = tx.add_data_root_info(commitment, &zero).unwrap_err();
            assert!(err.to_string().contains("data_size of 0"), "{err}");
            tx.add_data_root_info(commitment, &info)?;
            Ok(())
        })?;
        store.update(|tx| tx.add_full_data_path(PartitionChunkOffset::from(5), stored_proof(5)))?;
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(5)))?
                .is_none()
        );
        store.update(|tx| {
            tx.add_full_data_path(PartitionChunkOffset::from(0), stored_proof(1))?;
            Ok(())
        })?;
        assert_no_orphans(&store)?;
        store.update(|tx| {
            tx.clear_paths_in_inclusive_range(
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(1),
            )
        })?;
        assert_no_orphans(&store)?;
        Ok(())
    }

    #[test]
    fn packing_identity_binds_once_and_clear_releases_the_partition() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_packing");
        let path = dir.path().join("index");
        let partition = H256::repeat_byte(1);
        let other = H256::repeat_byte(2);
        let packing = PackingRecord {
            packing_address: [9_u8; 20],
            iterations: 7,
            chunk_size: 32,
            chain_id: 1,
        };
        let other_packing = PackingRecord {
            iterations: 9,
            ..packing
        };
        {
            let store = RocksSubmoduleStore::open(&path)?;
            store.bind_packing_identity(None, &packing)?;
            store.bind_packing_identity(Some(partition), &packing)?;
            store.bind_packing_identity(Some(partition), &packing)?;
            let stored = store
                .read_raw_metadata(MetadataKey::PackingRecord)?
                .expect("packing record");
            assert_eq!(stored.as_slice(), packing.encode().as_slice());
            let err = store
                .bind_packing_identity(Some(other), &packing)
                .unwrap_err();
            assert!(err.to_string().contains("does not match"), "{err}");
            let err = store
                .bind_packing_identity(Some(partition), &other_packing)
                .unwrap_err();
            let text = err.to_string();
            assert!(text.contains("does not match"), "{text}");
            assert!(text.contains("recorded:"), "{text}");
            assert!(text.contains("expected:"), "{text}");
            assert!(text.contains("iterations=7"), "{text}");
            assert!(text.contains("iterations=9"), "{text}");
            assert!(text.contains("Reset the storage module"), "{text}");
        }
        {
            let store = RocksSubmoduleStore::open(&path)?;
            let err = store
                .bind_packing_identity(Some(other), &packing)
                .unwrap_err();
            assert!(err.to_string().contains("does not match"), "{err}");
            store.clear()?;
            store.bind_packing_identity(Some(other), &packing)?;
            let err = store
                .bind_packing_identity(Some(other), &other_packing)
                .unwrap_err();
            assert!(err.to_string().contains("does not match"), "{err}");
        }
        Ok(())
    }

    /// A reset in progress replaces a different packing record. After the
    /// marker is cleared, that replacement is refused and the stored record
    /// stays.
    #[test]
    fn reset_marker_replaces_a_different_packing_record() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_packing_reset");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let packing = PackingRecord {
            packing_address: [9_u8; 20],
            iterations: 7,
            chunk_size: 32,
            chain_id: 1,
        };
        let other = PackingRecord {
            iterations: 9,
            ..packing
        };
        store.bind_packing_identity(None, &packing)?;
        store.set_reset_in_progress()?;
        store.bind_packing_identity(None, &other)?;
        let stored = store
            .read_raw_metadata(MetadataKey::PackingRecord)?
            .expect("packing record");
        assert_eq!(stored.as_slice(), other.encode().as_slice());
        store.clear_reset_in_progress()?;
        let err = store
            .bind_packing_identity(None, &packing)
            .expect_err("a different record is refused once the marker is clear");
        assert!(err.to_string().contains("does not match"), "{err}");
        let stored = store
            .read_raw_metadata(MetadataKey::PackingRecord)?
            .expect("packing record");
        assert_eq!(stored.as_slice(), other.encode().as_slice());
        Ok(())
    }

    /// The marker lets a reset replace the iteration count and nothing else.
    /// A different address, chunk size, chain id, or bytes that do not decode
    /// stay refused, and the stored record is left as it was.
    #[test]
    fn reset_marker_replaces_only_a_different_iteration_count() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_packing_reset_scope");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let packing = PackingRecord {
            packing_address: [9_u8; 20],
            iterations: 7,
            chunk_size: 32,
            chain_id: 1,
        };
        store.bind_packing_identity(None, &packing)?;
        store.set_reset_in_progress()?;

        let repacked = PackingRecord {
            iterations: 9,
            ..packing
        };
        store.bind_packing_identity(None, &repacked)?;
        let stored = store
            .read_raw_metadata(MetadataKey::PackingRecord)?
            .expect("packing record");
        assert_eq!(stored.as_slice(), repacked.encode().as_slice());

        let cases = [
            PackingRecord {
                chain_id: 2,
                ..repacked
            },
            PackingRecord {
                packing_address: [8_u8; 20],
                ..repacked
            },
            PackingRecord {
                chunk_size: 64,
                ..repacked
            },
        ];
        for next in cases {
            let err = store
                .bind_packing_identity(None, &next)
                .expect_err("a reset replaces the iteration count and refuses every other field");
            assert!(
                err.to_string()
                    .contains("Refusing to open. Reset the storage module before rebinding."),
                "{err}"
            );
            let stored = store
                .read_raw_metadata(MetadataKey::PackingRecord)?
                .expect("packing record");
            assert_eq!(stored.as_slice(), repacked.encode().as_slice());
        }

        store.write_raw_metadata(MetadataKey::PackingRecord, &[0_u8; 4])?;
        let err = store
            .bind_packing_identity(None, &repacked)
            .expect_err("bytes that do not decode are not a packing this reset may replace");
        assert!(
            err.to_string()
                .contains("Refusing to open. Reset the storage module before rebinding."),
            "{err}"
        );
        let stored = store
            .read_raw_metadata(MetadataKey::PackingRecord)?
            .expect("packing record");
        assert_eq!(stored.as_slice(), &[0_u8; 4]);
        Ok(())
    }

    #[test]
    fn metadata_flags_are_written_raw_and_read_as_set() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_raw_flags");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        assert!(!store.reset_in_progress()?);
        assert!(!store.chunk_crc_complete()?);
        store.set_reset_in_progress()?;
        store.set_chunk_crc_complete(true)?;
        assert_eq!(
            store
                .read_raw_metadata(MetadataKey::SubmoduleResetInProgress)?
                .as_deref(),
            Some(&[1_u8][..])
        );
        assert_eq!(
            store
                .read_raw_metadata(MetadataKey::ChunkCrcComplete)?
                .as_deref(),
            Some(&[1_u8][..])
        );
        assert!(store.reset_in_progress()?);
        assert!(store.chunk_crc_complete()?);
        Ok(())
    }

    #[test]
    fn presets_change_one_knob_and_open() -> eyre::Result<()> {
        let base = RocksTuning::baseline();
        assert_eq!(base, RocksTuning::preset("baseline")?);
        assert_eq!(base.block_bytes, BLOCK_BYTES);
        assert_eq!(base.block_cache_bytes, BLOCK_CACHE_BYTES);
        assert!(
            base.compress
                && !base.blobs
                && !base.direct_io
                && !base.universal
                && base.partition_filters
        );
        assert!(base.describe().contains("blob=off"));
        assert_eq!(base.background_jobs, BACKGROUND_JOBS);
        assert_eq!(base.target_file_bytes, TARGET_FILE_BYTES);
        assert!(base.share_resources);
        assert!(base.describe().contains("shared_resources=on"));

        let block_16k = RocksTuning::preset("block-16k")?;
        let block_256k = RocksTuning::preset("block-256k")?;
        let cache = RocksTuning::preset("cache-1g")?;
        assert_eq!(block_16k.block_bytes, 16 * 1024);
        assert_eq!(block_256k.block_bytes, 256 * 1024);
        assert_eq!(cache.block_cache_bytes, 1 << 30);
        assert!(!cache.share_resources);
        assert!(cache.describe().contains("shared_resources=off"));
        assert!(RocksTuning::preset("blobs")?.blobs);
        assert!(
            RocksTuning::preset("blobs")?
                .describe()
                .contains(&format!("blob=on blob_min_bytes={BLOB_MIN_BYTES}"))
        );
        assert!(!RocksTuning::preset("no-compress")?.compress);
        assert!(RocksTuning::preset("direct-io")?.direct_io);
        assert!(RocksTuning::preset("universal")?.universal);
        let full_filters = RocksTuning::preset("full-filters")?;
        assert!(!full_filters.partition_filters);
        assert_eq!(full_filters.block_cache_bytes, 128 * 1024 * 1024);
        assert_eq!(full_filters.cache_shard_bits, 0);
        assert!(!full_filters.share_resources);
        assert_eq!(base.cache_shard_bits, -1);
        assert_eq!(base.recycle_log_file_num, 4);
        assert!(base.use_fsync);
        assert_eq!(base.max_total_wal_size, 0);
        assert_eq!(base.small_file_compact_threshold, 0);
        assert!(!base.bloom_all_families);
        assert!(base.describe().contains("blooms=miss"));
        let all_blooms = RocksTuning::preset("all-blooms")?;
        assert!(all_blooms.bloom_all_families);
        assert!(all_blooms.partition_filters);
        assert!(all_blooms.describe().contains("blooms=all"));
        let no_recycle = RocksTuning::preset("no-wal-recycle")?;
        assert_eq!(no_recycle.recycle_log_file_num, 0);
        assert!(base.describe().contains("recycle_log_file_num=4"));
        assert!(base.describe().contains("use_fsync=true"));
        assert!(base.describe().contains("max_total_wal_size=0"));
        assert!(base.describe().contains("small_file_compact_threshold=0"));
        assert!(no_recycle.describe().contains("recycle_log_file_num=0"));
        assert!(no_recycle.describe().contains("filters=partitioned"));
        let fdatasync = RocksTuning::preset("fdatasync-wal")?;
        assert!(!fdatasync.use_fsync);
        assert_eq!(fdatasync.max_total_wal_size, 0);
        assert_eq!(fdatasync.recycle_log_file_num, 4);
        assert!(fdatasync.describe().contains("use_fsync=false"));
        let fdatasync_rotate = RocksTuning::preset("fdatasync-wal-rotate")?;
        assert!(!fdatasync_rotate.use_fsync);
        assert_eq!(fdatasync_rotate.max_total_wal_size, WAL_ROTATE_BYTES);
        assert_eq!(fdatasync_rotate.recycle_log_file_num, 4);
        assert_eq!(fdatasync_rotate.small_file_compact_threshold, 0);
        let fsync_rotate = RocksTuning::preset("fsync-wal-rotate")?;
        assert!(fsync_rotate.use_fsync);
        assert_eq!(fsync_rotate.max_total_wal_size, WAL_ROTATE_BYTES);
        assert_eq!(fsync_rotate.small_file_compact_threshold, 0);
        assert!(
            fsync_rotate
                .describe()
                .contains(&format!("max_total_wal_size={WAL_ROTATE_BYTES}"))
        );
        let rotate_compact = RocksTuning::preset("fdatasync-wal-rotate-compact")?;
        assert!(!rotate_compact.use_fsync);
        assert_eq!(rotate_compact.max_total_wal_size, WAL_ROTATE_BYTES);
        assert_eq!(
            rotate_compact.small_file_compact_threshold,
            SMALL_FILE_COMPACT_THRESHOLD
        );
        assert_eq!(rotate_compact.recycle_log_file_num, 4);
        assert!(rotate_compact.describe().contains(&format!(
            "small_file_compact_threshold={SMALL_FILE_COMPACT_THRESHOLD}"
        )));

        let mut names = Vec::new();
        for preset in RocksTuning::presets() {
            assert!(!names.contains(&preset.name), "duplicate {}", preset.name);
            names.push(preset.name);
            if preset.name == "baseline" {
                assert_eq!(preset.knob_diffs(base), 0);
            } else if preset.name == "full-filters" {
                assert_eq!(preset.knob_diffs(base), 3, "{}", preset.name);
            } else if preset.name == "fdatasync-wal-rotate" {
                assert_eq!(preset.knob_diffs(base), 2, "{}", preset.name);
            } else if preset.name == "fdatasync-wal-rotate-compact" {
                assert_eq!(preset.knob_diffs(base), 3, "{}", preset.name);
            } else {
                assert_eq!(preset.knob_diffs(base), 1, "{}", preset.name);
            }
        }
        assert!(RocksTuning::preset("missing").is_err());

        let overridden = cache.with_block_cache(4096);
        assert_eq!(overridden.name, "cache-1g");
        assert_eq!(overridden.block_cache_bytes, 4096);
        assert!(!overridden.share_resources);
        assert_eq!(overridden.knob_diffs(base), 1);
        let private = base.with_block_cache(4096);
        assert!(!private.share_resources);
        assert_eq!(private.block_cache_bytes, 4096);

        let dir = temp_dir("submodule_rocks_presets");
        for preset in RocksTuning::presets() {
            let path = dir.path().join(preset.name);
            let store = RocksSubmoduleStore::open_with(&path, preset)?;
            assert_eq!(store.uses_shared_resources(), preset.share_resources);
            let capacity = property_u64(&store.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?;
            if preset.share_resources {
                assert_eq!(capacity, irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES);
            } else {
                assert_eq!(capacity, preset.block_cache_bytes as u64);
            }
            drop(store);
        }
        let baseline_opts = persisted_options(&dir.path().join("baseline"))?;
        assert_contains(
            &baseline_opts,
            &[
                "recycle_log_file_num=4",
                "wal_recovery_mode=kPointInTimeRecovery",
                "partition_filters=true",
                "index_type=kTwoLevelIndexSearch",
                "pin_top_level_index_and_filter=true",
                "[CFOptions \"PlacementIntervals\"]",
                "[CFOptions \"DataRootPlacements\"]",
                "[CFOptions \"PendingBodyMigrations\"]",
                "[CFOptions \"ChunkMetaByOffset\"]",
                "[CFOptions \"ChunkOffsetsByContentHash\"]",
                "use_fsync=true",
                "max_total_wal_size=0",
            ],
        );
        assert_lacks(
            &baseline_opts,
            &[
                "ChunkDataPathByOffset",
                "TxPathByTxPathHash",
                "ChunkPathHashesByOffset",
            ],
        );
        assert_cf(
            &baseline_opts,
            CHUNK_META_BY_OFFSET_CF,
            "enable_blob_files",
            "false",
        );
        assert_cf(
            &baseline_opts,
            CHUNK_META_BY_OFFSET_CF,
            "enable_blob_garbage_collection",
            "true",
        );
        assert_cf(
            &baseline_opts,
            CHUNK_META_BY_OFFSET_CF,
            "blob_garbage_collection_age_cutoff",
            "1.000000",
        );
        assert_cf(
            &baseline_opts,
            "DataRootPlacements",
            "prefix_extractor",
            "rocksdb.FixedPrefix.32",
        );
        assert!(
            table_options_have_bloom(&baseline_opts, "DataRootPlacements"),
            "{baseline_opts}"
        );
        assert_eq!(
            table_option(&baseline_opts, "DataRootPlacements", "whole_key_filtering").as_deref(),
            Some("false"),
            "{baseline_opts}"
        );
        assert_cf(
            &baseline_opts,
            "ChunkOffsetsByContentHash",
            "prefix_extractor",
            "rocksdb.FixedPrefix.32",
        );
        assert!(
            cf_option(
                &baseline_opts,
                "DataRootPlacements",
                "memtable_prefix_bloom_size_ratio"
            )
            .is_some_and(|value| value.starts_with("0.100")),
            "{baseline_opts}"
        );
        assert!(
            table_options_have_bloom(&baseline_opts, "ChunkOffsetsByContentHash"),
            "{baseline_opts}"
        );
        assert_eq!(
            table_option(
                &baseline_opts,
                "ChunkOffsetsByContentHash",
                "whole_key_filtering"
            )
            .as_deref(),
            Some("false"),
            "{baseline_opts}"
        );
        let blobs_opts = persisted_options(&dir.path().join("blobs"))?;
        let min_blob = BLOB_MIN_BYTES.to_string();
        assert_cf(
            &blobs_opts,
            CHUNK_META_BY_OFFSET_CF,
            "enable_blob_files",
            "true",
        );
        assert_cf(
            &blobs_opts,
            CHUNK_META_BY_OFFSET_CF,
            "min_blob_size",
            min_blob.as_str(),
        );
        assert_cf(
            &blobs_opts,
            CHUNK_META_BY_OFFSET_CF,
            "enable_blob_garbage_collection",
            "true",
        );
        assert_cf(
            &blobs_opts,
            CHUNK_META_BY_OFFSET_CF,
            "blob_garbage_collection_age_cutoff",
            "0.250000",
        );
        // An external block cache is not written to the OPTIONS file.
        // `cache_shard_bits` is checked on the preset above.
        let full = persisted_options(&dir.path().join("full-filters"))?;
        assert_contains(&full, &["partition_filters=false"]);
        assert_lacks(&full, &["index_type=kTwoLevelIndexSearch"]);
        assert_contains(
            &persisted_options(&dir.path().join("no-wal-recycle"))?,
            &[
                "recycle_log_file_num=0",
                "wal_recovery_mode=kPointInTimeRecovery",
                "partition_filters=true",
            ],
        );
        assert_contains(
            &persisted_options(&dir.path().join("fdatasync-wal"))?,
            &[
                "use_fsync=false",
                "max_total_wal_size=0",
                "recycle_log_file_num=4",
            ],
        );
        let wal_cap = format!("max_total_wal_size={WAL_ROTATE_BYTES}");
        assert_contains(
            &persisted_options(&dir.path().join("fdatasync-wal-rotate"))?,
            &["use_fsync=false", wal_cap.as_str()],
        );
        assert_contains(
            &persisted_options(&dir.path().join("fsync-wal-rotate"))?,
            &["use_fsync=true", wal_cap.as_str(), "recycle_log_file_num=4"],
        );
        assert_contains(
            &persisted_options(&dir.path().join("fdatasync-wal-rotate-compact"))?,
            &["use_fsync=false", wal_cap.as_str()],
        );
        Ok(())
    }

    /// An SST written with a bloom on every family still opens and reads when
    /// the next open leaves the always-hit families without a filter policy.
    /// The reverse open reads the same rows. New SSTs take the open's policy.
    /// `ChunkOffsetsByContentHash` keeps its prefix bloom on every open.
    #[test]
    fn bloom_scope_change_reopens_an_existing_db() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_bloom_scope");
        let path = dir.path().join("index");
        let offset = PartitionChunkOffset::from(4);
        let path_bytes = b"data-path".to_vec();
        let root = H256::repeat_byte(3);
        {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::preset("all-blooms")?)?;
            place_span(&store, 0, 7, root, 0, 1, 0, &[])?;
            store.update(|tx| {
                tx.add_full_data_path(offset, path_bytes.clone())?;
                Ok(())
            })?;
            store.flush_memtables()?;
        }
        let written = persisted_options(&path)?;
        assert!(
            table_options_have_bloom(&written, CHUNK_META_BY_OFFSET_CF),
            "{written}"
        );
        assert!(
            table_options_have_bloom(&written, "PendingBodyMigrations"),
            "{written}"
        );
        assert!(
            table_options_have_bloom(&written, "ChunkOffsetsByContentHash"),
            "{written}"
        );

        {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::baseline())?;
            assert_eq!(
                store.view(|tx| tx.get_data_path_by_offset(offset))?,
                Some(path_bytes.clone())
            );
            // Touch the memtable so the following flush writes an SST under
            // the baseline policy. The rows above already live in the old SST.
            store.update(|tx| tx.add_full_data_path(PartitionChunkOffset::from(5), vec![1]))?;
            store.flush_memtables()?;
        }
        let reopened = persisted_options(&path)?;
        assert!(
            !table_options_have_bloom(&reopened, CHUNK_META_BY_OFFSET_CF),
            "{reopened}"
        );
        assert!(
            !table_options_have_bloom(&reopened, "PendingBodyMigrations"),
            "{reopened}"
        );
        assert!(
            table_options_have_bloom(&reopened, "ChunkOffsetsByContentHash"),
            "{reopened}"
        );

        let store = RocksSubmoduleStore::open_with(&path, RocksTuning::preset("all-blooms")?)?;
        assert_eq!(
            store.view(|tx| tx.get_data_path_by_offset(offset))?,
            Some(path_bytes)
        );
        Ok(())
    }

    fn table_section<'a>(opts: &'a str, cf: &str) -> Option<&'a str> {
        let header = format!("[TableOptions/BlockBasedTable \"{cf}\"]");
        let start = opts.find(&header)? + header.len();
        let rest = &opts[start..];
        Some(match rest.find("\n[") {
            Some(end) => &rest[..end],
            None => rest,
        })
    }

    fn table_options_have_bloom(opts: &str, cf: &str) -> bool {
        table_section(opts, cf).is_some_and(|section| section.contains("filter_policy=bloomfilter"))
    }

    fn table_option(opts: &str, cf: &str, key: &str) -> Option<String> {
        let prefix = format!("{key}=");
        table_section(opts, cf)?
            .lines()
            .find_map(|line| line.trim().strip_prefix(&prefix).map(ToString::to_string))
    }

    fn cf_option(opts: &str, cf: &str, key: &str) -> Option<String> {
        let header = format!("[CFOptions \"{cf}\"]");
        let start = opts.find(&header)? + header.len();
        let rest = &opts[start..];
        let section = match rest.find("\n[") {
            Some(end) => &rest[..end],
            None => rest,
        };
        let prefix = format!("{key}=");
        section
            .lines()
            .find_map(|line| line.trim().strip_prefix(&prefix).map(ToString::to_string))
    }

    /// Keeps the next opens in this thread from scheduling compaction.
    ///
    /// `SetOptions` after open loses the race with bottommost compaction.
    /// That job rewrites the blob SST and inlines it. The flag is read while
    /// the column options are built, including a later baseline open.
    struct HoldAutoCompaction;
    impl HoldAutoCompaction {
        fn enter() -> Self {
            OPEN_DISABLE_AUTO_COMPACTION.with(|flag| flag.set(true));
            Self
        }
    }
    impl Drop for HoldAutoCompaction {
        fn drop(&mut self) {
            OPEN_DISABLE_AUTO_COMPACTION.with(|flag| flag.set(false));
        }
    }

    /// Blob files from the `blobs` preset stay readable under baseline.
    /// Forced compaction inlines them. A second baseline open reads every
    /// path while blob values and new inline values are both present.
    #[test]
    fn blob_values_reopen_inline_and_compact_away() -> eyre::Result<()> {
        let _hold = HoldAutoCompaction::enter();
        const LEGACY_PATHS: u32 = 4_096;
        const INLINE_PATHS: u32 = 256;

        let dir = temp_dir("submodule_rocks_blob");
        let path = dir.path().join("index");
        let total = LEGACY_PATHS + INLINE_PATHS;
        let removed = [0_u32, LEGACY_PATHS];
        let root = H256::repeat_byte(7);

        {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::preset("blobs")?)?;
            place_span(&store, 0, total - 1, root, 0, 1, 0, &[])?;
            write_large_paths(&store, 0, LEGACY_PATHS)?;
            store.flush_memtables()?;
            assert!(
                store.blob_file_count(Cf::OffsetMeta)? > 0,
                "data paths did not reach blob files"
            );
        }

        {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::baseline())?;
            assert!(store.blob_file_count(Cf::OffsetMeta)? > 0);
            assert_data_paths(&store, LEGACY_PATHS, &[])?;

            write_large_paths(&store, LEGACY_PATHS, INLINE_PATHS)?;
            store.flush_memtables()?;
            assert!(
                store.blob_file_count(Cf::OffsetMeta)? > 0,
                "flush of inline values dropped blob files"
            );
            assert_data_paths(&store, total, &[])?;

            let stats = store.drop_presence_in_ranges(&[
                (
                    PartitionChunkOffset::from(removed[0]),
                    PartitionChunkOffset::from(removed[0]),
                ),
                (
                    PartitionChunkOffset::from(removed[1]),
                    PartitionChunkOffset::from(removed[1]),
                ),
            ])?;
            assert_eq!(stats.data_path_rows, 2);
            assert_eq!(stats.path_hash_rows, 0);
            assert_data_paths(&store, total, &removed)?;
        }

        {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::baseline())?;
            assert_data_paths(&store, total, &removed)?;
        }

        let store = RocksSubmoduleStore::open_with(&path, RocksTuning::baseline())?;
        assert!(
            store.blob_file_count(Cf::OffsetMeta)? > 0,
            "reopen compacted blob files away"
        );
        store.compact_column_force(Cf::OffsetMeta)?;
        assert_eq!(store.blob_file_count(Cf::OffsetMeta)?, 0);
        assert_data_paths(&store, total, &removed)?;
        Ok(())
    }

    #[test]
    fn small_file_compact_stays_off_when_the_threshold_is_zero() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_compact_off");
        let store =
            RocksSubmoduleStore::open_with(dir.path().join("index"), RocksTuning::baseline())?;
        let rows = 20_u32;
        let files = plant_tiny_ssts(&store, rows)?;
        std::thread::sleep(Duration::from_millis(400));
        let stats = store.ingest_stats()?;
        assert_eq!(stats.small_file_compactions, 0);
        assert!(
            store.sst_file_count(Cf::Interval)? > 8,
            "threshold 0 must leave the tiny SSTs in place, started with {files}"
        );
        assert_planted_rows(&store, rows)
    }

    #[test]
    fn small_file_compact_merges_tiny_ssts_past_the_threshold() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_compact_on");
        let path = dir.path().join("index");
        let rows = 20_u32;
        let files = {
            let store = RocksSubmoduleStore::open_with(&path, RocksTuning::baseline())?;
            let files = plant_tiny_ssts(&store, rows)?;
            assert_eq!(store.ingest_stats()?.small_file_compactions, 0);
            files
        };
        let tuning = RocksTuning {
            small_file_compact_threshold: 8,
            ..RocksTuning::baseline()
        };
        let store = RocksSubmoduleStore::open_with(&path, tuning)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        loop {
            let stats = store.ingest_stats()?;
            let after = store.sst_file_count(Cf::Interval)?;
            if stats.small_file_compactions > 0 && after < files {
                assert!(
                    stats.small_file_compact_files_after < stats.small_file_compact_files_before,
                    "before={} after={}",
                    stats.small_file_compact_files_before,
                    stats.small_file_compact_files_after
                );
                break;
            }
            if std::time::Instant::now() >= deadline {
                eyre::bail!(
                    "compact did not merge tiny SSTs: files {files} -> {after}, compactions {}",
                    stats.small_file_compactions
                );
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_planted_rows(&store, rows)
    }

    /// Writes, flushes until a retired WAL is reused, then reopens.
    /// The last row is only in that WAL.
    #[test]
    fn wal_recycle_reopens_after_a_reused_log() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_wal_recycle");
        let path = dir.path().join("index");
        let preset = RocksTuning::baseline();
        let durable = [(1_u32, 11_u8), (2, 22), (3, 33), (4, 44)];
        let wal_only = (5_u32, 55_u8);
        {
            let store = RocksSubmoduleStore::open_with(&path, preset)?;
            for (offset, byte) in durable {
                put_offset(&store, offset, byte)?;
                store.flush_and_compact()?;
            }
            put_offset(&store, wal_only.0, wal_only.1)?;
        }
        let log = info_log(&path)?;
        assert!(
            log.contains("reusing log"),
            "expected a recycled WAL in the info log: {log}"
        );
        let store = RocksSubmoduleStore::open_with(&path, preset)?;
        for (offset, byte) in durable {
            assert_eq!(path_hashes_at(&store, offset)?, Some(hashes_for(byte)));
        }
        assert_eq!(
            path_hashes_at(&store, wal_only.0)?,
            Some(hashes_for(wal_only.1))
        );
        Ok(())
    }

    #[test]
    fn ingest_stats_reads_the_stall_line_and_zero_counters() -> eyre::Result<()> {
        assert_eq!(
            parse_cumulative_stall_micros("Cumulative stall: 00:00:00.000 H:M:S, 0.0 percent\n"),
            Some(0)
        );
        assert_eq!(
            parse_cumulative_stall_micros(
                "Cumulative writes: 1\nCumulative stall: 01:02:04.250 H:M:S, 9.0 percent\n"
            ),
            Some(3_724_250_000)
        );
        assert!(parse_cumulative_stall_micros("no stall line").is_none());

        let dir = temp_dir("submodule_rocks_stats");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let stats = store.ingest_stats()?;
        assert_eq!(stats.write_stall_micros, 0);
        assert_eq!(stats.pending_compaction_bytes, 0);
        assert_eq!(stats.flushes, 0);
        assert_eq!(stats.running_flushes, 0);
        assert_eq!(stats.wal_syncs, 0);
        assert_eq!(stats.wal_backstop_syncs, 0);
        assert_eq!(stats.small_file_compactions, 0);
        assert_eq!(stats.small_file_compact_files_before, 0);
        assert_eq!(stats.small_file_compact_files_after, 0);
        drop(store);
        let index = RocksSubmoduleStore::open(dir.path().join("index"))?;
        let again = index.ingest_stats()?;
        assert_eq!(again.write_stall_micros, 0);
        Ok(())
    }

    /// Compaction rows share the table. Only the high-priority count is flushes.
    #[test]
    fn high_priority_flush_count_ignores_compaction_rows() -> eyre::Result<()> {
        fn row(name: &str, count: u64) -> String {
            let mut tokens = vec![name.to_string(), "1/0".into(), "0.00".into(), "KB".into()];
            for _ in 0..13 {
                tokens.push("0.0".into());
            }
            tokens.push(count.to_string());
            tokens.extend([
                "0.000".into(),
                "1".into(),
                "0".into(),
                "0.0".into(),
                "0.0".into(),
            ]);
            tokens.join(" ")
        }
        let stats = format!(
            "{}\n{}\n{}\n{}\n",
            row("L0", 9),
            row("Sum", 9),
            row("Low", 4),
            row("High", 2),
        );
        assert_eq!(super::parse_high_priority_flush_count(&stats)?, 2);
        let both = format!("{}\n{}", row("High", 2), row("High", 1));
        assert_eq!(super::parse_high_priority_flush_count(&both)?, 3);
        assert_eq!(super::parse_high_priority_flush_count("no flush yet\n")?, 0);
        let broken = row("High", 1).replace(" 1 ", " not-a-count ");
        assert!(super::parse_high_priority_flush_count(&broken).is_err());
        Ok(())
    }

    /// `flushes` is flush jobs since open. A write that stays in the memtable
    /// does not count. A later compaction of those SSTs does not count either.
    /// The bench subtracts two samples, so the second flush has to move the
    /// counter by the same kind of delta.
    #[test]
    fn ingest_stats_counts_flushes_and_not_compactions() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_flush_count");
        let store = RocksSubmoduleStore::open(dir.path().join("index"))?;
        assert_eq!(store.ingest_stats()?.flushes, 0);
        put_offset(&store, 1, 7)?;
        assert_eq!(
            store.ingest_stats()?.flushes,
            0,
            "a memtable write is not a flush"
        );

        flush_every_family(&store)?;
        let flushed = store.ingest_stats()?.flushes;
        assert!(
            flushed > 0,
            "flush jobs stayed at 0 after flushing every column family\n{}",
            sample_cfstats(&store)
        );

        flush_every_family(&store)?;
        assert_eq!(
            store.ingest_stats()?.flushes,
            flushed,
            "flushing an empty memtable counted as another flush"
        );

        for cf in families() {
            let handle = cf_handle(&store.db, cf)?;
            store
                .db
                .compact_range_cf(&handle, None::<&[u8]>, None::<&[u8]>);
        }
        assert_eq!(
            store.ingest_stats()?.flushes,
            flushed,
            "compaction counted as a flush"
        );

        put_offset(&store, 2, 8)?;
        let before = store.ingest_stats()?.flushes;
        assert_eq!(before, flushed);
        flush_every_family(&store)?;
        let after = store.ingest_stats()?.flushes;
        assert!(
            after > before,
            "second flush delta was 0 (before {before}, after {after})"
        );
        Ok(())
    }

    #[test]
    fn production_open_keeps_tables_and_tickers() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_stats");
        let bench = RocksSubmoduleStore::open_with_stats(
            dir.path().join("bench"),
            RocksTuning::baseline(),
        )?;
        let bg = bench.background()?;
        assert!(bg.no_file_opens.is_some());
        let bench_opts = persisted_options(&dir.path().join("bench"))?;
        assert!(bench_opts.contains("max_open_files=-1"), "{bench_opts}");
        assert!(
            bench_opts.contains("max_file_opening_threads=16"),
            "{bench_opts}"
        );
        assert!(
            bench_opts.contains("skip_stats_update_on_db_open=true"),
            "{bench_opts}"
        );
        let plain = RocksSubmoduleStore::open(dir.path().join("plain"))?;
        assert!(plain.background()?.no_file_opens.is_some());
        assert!(plain.uses_shared_resources());
        assert!(bench.uses_shared_resources());
        assert!(Arc::ptr_eq(
            plain.resources.as_ref().expect("shared"),
            bench.resources.as_ref().expect("shared"),
        ));
        assert_eq!(
            property_u64(&plain.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?,
            irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES
        );
        plain.report_metrics();
        let plain_opts = persisted_options(&dir.path().join("plain"))?;
        assert!(plain_opts.contains("max_open_files=-1"), "{plain_opts}");
        assert!(
            plain_opts.contains("max_file_opening_threads=16"),
            "{plain_opts}"
        );
        assert!(
            !plain_opts.contains("skip_stats_update_on_db_open=true"),
            "{plain_opts}"
        );
        for opts in [&bench_opts, &plain_opts] {
            assert!(opts.contains("partition_filters=true"), "{opts}");
            assert!(opts.contains("index_type=kTwoLevelIndexSearch"), "{opts}");
            assert!(
                opts.contains("pin_top_level_index_and_filter=true"),
                "{opts}"
            );
            assert!(opts.contains("use_fsync=true"), "{opts}");
            assert!(opts.contains("max_total_wal_size=0"), "{opts}");
        }
        let private = RocksSubmoduleStore::open_with_block_cache(
            dir.path().join("private"),
            8 * 1024 * 1024,
        )?;
        assert!(!private.uses_shared_resources());
        assert_eq!(
            property_u64(&private.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?,
            8 * 1024 * 1024
        );
        Ok(())
    }

    #[test]
    fn resource_limits_reject_a_buffer_above_the_cache() {
        let mut config = DatabaseConfig::default();
        config.rocksdb_write_buffer_bytes = config.rocksdb_block_cache_bytes + 1;
        assert!(RocksResourceLimits::from_database(&config).is_err());
        config.rocksdb_write_buffer_bytes = 0;
        assert!(RocksResourceLimits::from_database(&config).is_err());
        config = DatabaseConfig::default();
        config.rocksdb_block_cache_bytes = 0;
        assert!(RocksResourceLimits::from_database(&config).is_err());
        config = DatabaseConfig::default();
        config.rocksdb_flush_threads = 0;
        assert!(RocksResourceLimits::from_database(&config).is_err());
        config = DatabaseConfig::default();
        config.rocksdb_compaction_threads = 0;
        assert!(RocksResourceLimits::from_database(&config).is_err());
        assert_eq!(
            RocksResourceLimits::from_database(&DatabaseConfig::default())
                .expect("production limits")
                .block_cache_bytes,
            irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES
        );
    }

    /// Forty databases on one explicit set stay inside that set.
    ///
    /// The column write buffer stays 64 MiB, so each empty family reserves
    /// about 1 MiB. Forty databases and seven families are about 280 MiB.
    /// That fits in the 512 MiB manager and in the 1 GiB cache. A smaller
    /// manager cannot hold the idle arenas.
    #[test]
    fn forty_databases_share_one_cache_and_write_buffer() -> eyre::Result<()> {
        let limits = RocksResourceLimits::production();
        let resources = RocksResources::new(limits)?;
        let before = rocksdb_thread_count();
        let dir = temp_dir("submodule_rocks_shared");
        let mut stores = Vec::with_capacity(40);
        for index in 0..40 {
            let path = dir.path().join(format!("db-{index}"));
            stores.push(RocksSubmoduleStore::open_with_resources(
                path,
                Arc::clone(&resources),
            )?);
        }
        let after = rocksdb_thread_count();
        if cfg!(target_os = "linux") {
            assert!(
                before >= 6,
                "expected the flush and compaction pools, saw {before}"
            );
            assert_eq!(
                after, before,
                "rocksdb threads changed across 40 opens: {before} -> {after}"
            );
        }
        let mut memtables = 0_u64;
        for store in &stores {
            assert!(store.uses_shared_resources());
            assert!(Arc::ptr_eq(
                store.resources.as_ref().expect("shared"),
                &resources
            ));
            let capacity = property_u64(&store.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?;
            let usage = property_u64(&store.db, rocksdb::properties::BLOCK_CACHE_USAGE)?;
            assert_eq!(capacity, limits.block_cache_bytes);
            assert!(usage <= capacity, "cache usage {usage} exceeds {capacity}");
            memtables = memtables.saturating_add(property_u64(
                &store.db,
                rocksdb::properties::CUR_SIZE_ALL_MEM_TABLES,
            )?);
            store.report_metrics();
        }
        assert!(
            memtables <= limits.write_buffer_bytes,
            "memtables {memtables} exceed {}",
            limits.write_buffer_bytes
        );
        assert!(
            resources.write_buffer_usage() <= resources.write_buffer_capacity(),
            "write buffer {} exceeds {}",
            resources.write_buffer_usage(),
            resources.write_buffer_capacity()
        );
        assert!(resources.block_cache_usage() <= resources.block_cache_capacity());
        assert_eq!(resources.write_buffer_capacity(), limits.write_buffer_bytes);
        Ok(())
    }

    /// The binding creates a limiter inside each open. Two opens must both succeed.
    #[test]
    fn rate_limit_opens_one_limiter_per_database() -> eyre::Result<()> {
        let limits = RocksResourceLimits {
            block_cache_bytes: 8 * 1024 * 1024,
            write_buffer_bytes: 4 * 1024 * 1024,
            flush_threads: irys_types::DEFAULT_ROCKSDB_FLUSH_THREADS,
            compaction_threads: irys_types::DEFAULT_ROCKSDB_COMPACTION_THREADS,
            rate_limit_bytes_per_sec: 1024 * 1024,
        };
        let resources = RocksResources::new(limits)?;
        let dir = temp_dir("submodule_rocks_rate");
        let first =
            RocksSubmoduleStore::open_with_resources(dir.path().join("a"), Arc::clone(&resources))?;
        let second =
            RocksSubmoduleStore::open_with_resources(dir.path().join("b"), Arc::clone(&resources))?;
        assert!(first.uses_shared_resources());
        assert!(second.uses_shared_resources());
        assert_eq!(
            property_u64(&first.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?,
            limits.block_cache_bytes
        );
        assert_eq!(
            property_u64(&second.db, rocksdb::properties::BLOCK_CACHE_CAPACITY)?,
            limits.block_cache_bytes
        );
        Ok(())
    }

    fn rocksdb_thread_count() -> usize {
        let Ok(tasks) = fs::read_dir("/proc/self/task") else {
            return 0;
        };
        tasks
            .flatten()
            .filter(|task| {
                fs::read_to_string(task.path().join("comm"))
                    .is_ok_and(|comm| comm.starts_with("rocksdb:"))
            })
            .count()
    }

    fn hashes_for(byte: u8) -> ChunkPathHashes {
        // No proof is stored, so the data-path hash stays empty. The tx-path
        // hash is the placement data root.
        ChunkPathHashes {
            data_path_hash: None,
            tx_path_hash: Some(H256::repeat_byte(byte.wrapping_add(1))),
        }
    }

    fn plant_tiny_ssts(store: &RocksSubmoduleStore, rows: u32) -> eyre::Result<u64> {
        store.disable_auto_compaction()?;
        for offset in 0..rows {
            put_offset(store, offset, offset as u8)?;
            store.flush_memtables()?;
        }
        let files = store.sst_file_count(Cf::Interval)?;
        assert!(
            files > 8,
            "expected many tiny SSTs after per-row flushes, got {files}"
        );
        Ok(files)
    }

    fn assert_planted_rows(store: &RocksSubmoduleStore, rows: u32) -> eyre::Result<()> {
        for offset in 0..rows {
            assert_eq!(
                path_hashes_at(store, offset)?,
                Some(hashes_for(offset as u8))
            );
        }
        Ok(())
    }

    fn assert_contains(opts: &str, needles: &[&str]) {
        for needle in needles {
            assert!(opts.contains(needle), "missing {needle} in {opts}");
        }
    }

    fn assert_lacks(opts: &str, needles: &[&str]) {
        for needle in needles {
            assert!(!opts.contains(needle), "unexpected {needle} in {opts}");
        }
    }

    fn assert_cf(opts: &str, cf: &str, key: &str, want: &str) {
        assert_eq!(
            cf_option(opts, cf, key).as_deref(),
            Some(want),
            "{key} in {opts}"
        );
    }

    fn sample_cfstats(store: &RocksSubmoduleStore) -> String {
        let Some(cf) = families().next() else {
            return String::new();
        };
        let Ok(handle) = cf_handle(&store.db, cf) else {
            return String::new();
        };
        store
            .db
            .property_value_cf(handle, "rocksdb.cfstats-no-file-histogram")
            .ok()
            .flatten()
            .unwrap_or_default()
    }

    /// Direct `flush_cf`. Not the store's flush helpers, so a counter bumped
    /// only around those helpers stays at 0.
    fn flush_every_family(store: &RocksSubmoduleStore) -> eyre::Result<()> {
        for cf in families() {
            let handle = cf_handle(&store.db, cf)?;
            store
                .db
                .flush_cf(&handle)
                .map_err(|error| eyre::eyre!("flush column family: {error}"))?;
        }
        Ok(())
    }

    fn put_offset(store: &RocksSubmoduleStore, offset: u32, byte: u8) -> eyre::Result<()> {
        let hashes = hashes_for(byte);
        let root = hashes.tx_path_hash.expect("placement root");
        store.update(|tx| {
            tx.add_tx_leaf_binding(root, &test_binding(root, root, 1), &Geometry::TESTING)?;
            tx.set_path_hashes_by_offset(PartitionChunkOffset::from(offset), hashes)
        })
    }

    /// Path bytes at the blob threshold. The offset is in the first four
    /// bytes so two rows cannot compare equal.
    fn large_path(offset: u32) -> Vec<u8> {
        let mut bytes = vec![0_u8; BLOB_MIN_BYTES as usize];
        bytes[..4].copy_from_slice(&offset.to_le_bytes());
        for (index, byte) in bytes.iter_mut().enumerate().skip(4) {
            *byte = (index as u8).wrapping_add(offset as u8);
        }
        bytes
    }

    fn write_large_paths(store: &RocksSubmoduleStore, start: u32, count: u32) -> eyre::Result<()> {
        const BATCH: u32 = 512;
        let end = start + count;
        let mut offset = start;
        while offset < end {
            let batch_end = offset.saturating_add(BATCH).min(end);
            store.update(|tx| {
                for raw in offset..batch_end {
                    tx.add_full_data_path(PartitionChunkOffset::from(raw), large_path(raw))?;
                }
                Ok(())
            })?;
            offset = batch_end;
        }
        Ok(())
    }

    fn assert_data_paths(
        store: &RocksSubmoduleStore,
        end: u32,
        removed: &[u32],
    ) -> eyre::Result<()> {
        store.view(|tx| {
            for raw in 0..end {
                let got = tx.get_data_path_by_offset(PartitionChunkOffset::from(raw))?;
                if removed.contains(&raw) {
                    assert!(got.is_none(), "offset {raw} should be gone");
                } else {
                    assert_eq!(
                        got.as_deref(),
                        Some(large_path(raw).as_slice()),
                        "offset {raw}"
                    );
                }
            }
            Ok(())
        })
    }

    fn path_hashes_at(
        store: &RocksSubmoduleStore,
        offset: u32,
    ) -> eyre::Result<Option<ChunkPathHashes>> {
        store.view(|tx| tx.get_path_hashes_by_offset(PartitionChunkOffset::from(offset)))
    }

    fn info_log(path: &Path) -> eyre::Result<String> {
        let mut text = String::new();
        for entry in fs::read_dir(path).wrap_err("read db dir")? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == "LOG" || name.starts_with("LOG.old") {
                text.push_str(&fs::read_to_string(entry.path()).wrap_err("read info log")?);
            }
        }
        Ok(text)
    }

    /// The newest `OPTIONS-<number>` file. RocksDB keeps the previous one too,
    /// and `read_dir` order is not creation order.
    fn persisted_options(path: &Path) -> eyre::Result<String> {
        let mut newest: Option<(u64, PathBuf)> = None;
        for entry in fs::read_dir(path).wrap_err("read db dir")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(number) = name
                .to_string_lossy()
                .strip_prefix("OPTIONS-")
                .and_then(|n| n.parse::<u64>().ok())
            else {
                continue;
            };
            if newest.as_ref().is_none_or(|(seen, _)| number > *seen) {
                newest = Some((number, entry.path()));
            }
        }
        let (_, file) =
            newest.ok_or_else(|| eyre::eyre!("no OPTIONS file in {}", path.display()))?;
        fs::read_to_string(file).wrap_err("read OPTIONS")
    }

    fn dir_names(path: &Path) -> eyre::Result<Vec<String>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(path).wrap_err("read db dir")? {
            names.push(entry?.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        Ok(names)
    }

    /// Proofs at the start of each of three sub-spans, plus one just past the span.
    fn seed_three_subspans(store: &RocksSubmoduleStore) -> eyre::Result<(u32, u32)> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let span_end = 3 * limit - 1;
        let neighbor = 3 * limit;
        place_span(
            store,
            0,
            neighbor,
            H256::repeat_byte(4),
            0,
            1,
            0,
            &[0, limit, 2 * limit, neighbor],
        )?;
        Ok((span_end, neighbor))
    }

    /// The offsets `seed_three_subspans` gave a proof that still hold one.
    fn proof_offsets(store: &RocksSubmoduleStore) -> eyre::Result<Vec<u32>> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let mut held = Vec::new();
        for offset in [0, limit, 2 * limit, 3 * limit] {
            if store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(offset)))?
                .is_some()
            {
                held.push(offset);
            }
        }
        Ok(held)
    }

    /// A span wider than one sub-span deletes the same rows as one shot of
    /// that span. The neighbor just past the span stays.
    #[test]
    fn subspan_delete_matches_one_shot() -> eyre::Result<()> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let dropped_chunked = temp_dir("submodule_rocks_subspan_drop_chunked");
        let dropped_once = temp_dir("submodule_rocks_subspan_drop_once");
        let chunked = RocksSubmoduleStore::open(dropped_chunked.path().join("index"))?;
        let once = RocksSubmoduleStore::open(dropped_once.path().join("index"))?;
        let (span_end, neighbor) = seed_three_subspans(&chunked)?;
        seed_three_subspans(&once)?;
        let span = (
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(span_end),
        );
        let chunked_stats = chunked.drop_presence_in_ranges(&[span])?;
        let once_stats = once.delete_presence_ranges_one(&[span])?;
        assert_eq!(chunked_stats, once_stats);
        assert_eq!(chunked_stats.data_path_rows, 3);
        assert_eq!(proof_offsets(&chunked)?, proof_offsets(&once)?);
        assert_eq!(proof_offsets(&chunked)?, vec![neighbor]);
        assert_retired_content_family_is_empty(&chunked)?;
        assert_retired_content_family_is_empty(&once)?;

        let retained_chunked = temp_dir("submodule_rocks_subspan_retain_chunked");
        let retained_once = temp_dir("submodule_rocks_subspan_retain_once");
        let chunked = RocksSubmoduleStore::open(retained_chunked.path().join("index"))?;
        let once = RocksSubmoduleStore::open(retained_once.path().join("index"))?;
        seed_three_subspans(&chunked)?;
        seed_three_subspans(&once)?;
        put_checksums(&chunked, &[1, limit + 1])?;
        put_checksums(&once, &[1, limit + 1])?;
        let chunked_stats = chunked.retain_entropy_crc_rows(&[span])?;
        let once_stats = once.retain_entropy_crc_rows_one(&[span])?;
        assert_eq!(chunked_stats, once_stats);
        assert_eq!(chunked_stats.data_path_rows, 3);
        assert_eq!(proof_offsets(&chunked)?, vec![neighbor]);
        assert_eq!(proof_offsets(&chunked)?, proof_offsets(&once)?);
        for offset in [1_u32, limit + 1] {
            let meta = chunked
                .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(offset)))?
                .expect("checksum row");
            assert!(meta.proof.is_none() && meta.crc.is_some());
            let other = once
                .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(offset)))?
                .expect("one-shot checksum row");
            assert_eq!(meta.crc, other.crc);
            assert!(other.proof.is_none());
        }
        assert_retired_content_family_is_empty(&chunked)?;
        assert_retired_content_family_is_empty(&once)?;
        Ok(())
    }

    /// Three offset chunks must not share one synced delete. A proof in each
    /// chunk makes that chunk write. One commit means the whole span was one batch.
    #[test]
    fn presence_delete_commits_once_per_offset_subrange() -> eyre::Result<()> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let span_end = 3 * limit - 1;
        let proofs = [0_u32, limit, 2 * limit];
        let span = (
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(span_end),
        );

        let dropped = temp_dir("submodule_rocks_subrange_drop_commits");
        let store = RocksSubmoduleStore::open(dropped.path().join("index"))?;
        place_span(&store, 0, span_end, H256::repeat_byte(4), 0, 1, 0, &proofs)?;
        let before = store.wal_sync_count();
        store.drop_presence_in_ranges(&[span])?;
        let commits = store.wal_sync_count() - before;
        assert_eq!(
            commits, 3,
            "presence delete of 3 * {limit} offsets used {commits} commits"
        );

        let retained = temp_dir("submodule_rocks_subrange_retain_commits");
        let store = RocksSubmoduleStore::open(retained.path().join("index"))?;
        place_span(&store, 0, span_end, H256::repeat_byte(4), 0, 1, 0, &proofs)?;
        let before = store.wal_sync_count();
        store.retain_entropy_crc_rows(&[span])?;
        let commits = store.wal_sync_count() - before;
        assert_eq!(
            commits, 3,
            "entropy retain of 3 * {limit} offsets used {commits} commits"
        );
        Ok(())
    }

    /// Many small disjoint spans share one commit. Spans whose offset count
    /// exceeds [`DELETE_SUBRANGE_OFFSETS`] take another.
    #[test]
    fn disjoint_presence_spans_share_a_commit_until_the_offset_limit() -> eyre::Result<()> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let small: Vec<_> = (0..8_u32)
            .map(|index| {
                let offset = index * 2;
                (
                    PartitionChunkOffset::from(offset),
                    PartitionChunkOffset::from(offset),
                )
            })
            .collect();
        let seed = |store: &RocksSubmoduleStore,
                    spans: &[(PartitionChunkOffset, PartitionChunkOffset)]|
         -> eyre::Result<()> {
            for (index, (start, end)) in spans.iter().copied().enumerate() {
                place_span(
                    store,
                    start.0,
                    end.0,
                    H256::repeat_byte(u8::try_from(index).unwrap_or(1).saturating_add(1)),
                    0,
                    1,
                    u32::try_from(index).unwrap_or(0),
                    &[start.0],
                )?;
            }
            Ok(())
        };

        let dropped = temp_dir("submodule_rocks_disjoint_drop_commits");
        let store = RocksSubmoduleStore::open(dropped.path().join("index"))?;
        seed(&store, &small)?;
        let before = store.wal_sync_count();
        store.drop_presence_in_ranges(&small)?;
        let commits = store.wal_sync_count() - before;
        assert_eq!(commits, 1, "8 one-offset spans used {commits} drop commits");

        let retained = temp_dir("submodule_rocks_disjoint_retain_commits");
        let store = RocksSubmoduleStore::open(retained.path().join("index"))?;
        seed(&store, &small)?;
        let before = store.wal_sync_count();
        store.retain_entropy_crc_rows(&small)?;
        let commits = store.wal_sync_count() - before;
        assert_eq!(
            commits, 1,
            "8 one-offset spans used {commits} retain commits"
        );

        let wide_start = limit + 10;
        let wide = [
            (
                PartitionChunkOffset::from(0),
                PartitionChunkOffset::from(limit - 1),
            ),
            (
                PartitionChunkOffset::from(wide_start),
                PartitionChunkOffset::from(wide_start + limit - 1),
            ),
        ];
        let wide_dropped = temp_dir("submodule_rocks_disjoint_wide_commits");
        let store = RocksSubmoduleStore::open(wide_dropped.path().join("index"))?;
        seed(&store, &wide)?;
        let before = store.wal_sync_count();
        store.drop_presence_in_ranges(&wide)?;
        let commits = store.wal_sync_count() - before;
        assert!(
            commits > 1,
            "spans totaling more than {limit} offsets used {commits} commits"
        );
        Ok(())
    }

    /// The first sub-span is durable and the rest is still present. Reopen,
    /// then the same delete open reconcile runs finishes the span.
    #[test]
    fn crash_after_first_subspan_reconciles_on_reopen() -> eyre::Result<()> {
        let limit = DELETE_SUBRANGE_OFFSETS;
        let first = (
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(limit - 1),
        );

        let dropped = temp_dir("submodule_rocks_subspan_crash_drop");
        let path = dropped.path().join("index");
        let (span_end, neighbor) = {
            let store = RocksSubmoduleStore::open(&path)?;
            let seeded = seed_three_subspans(&store)?;
            store.delete_presence_ranges_one(&[first])?;
            drop(store);
            seeded
        };
        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(proof_offsets(&store)?, vec![limit, 2 * limit, neighbor]);
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(0)))?
                .is_none()
        );
        assert_retired_content_family_is_empty(&store)?;
        let span = (
            PartitionChunkOffset::from(0),
            PartitionChunkOffset::from(span_end),
        );
        store.drop_presence_in_ranges(&[span])?;
        assert_eq!(proof_offsets(&store)?, vec![neighbor]);
        assert!(
            store
                .view(|tx| tx.get_data_path_by_offset(PartitionChunkOffset::from(limit)))?
                .is_none()
        );
        assert_retired_content_family_is_empty(&store)?;

        let retained = temp_dir("submodule_rocks_subspan_crash_retain");
        let path = retained.path().join("index");
        {
            let store = RocksSubmoduleStore::open(&path)?;
            seed_three_subspans(&store)?;
            put_checksums(&store, &[1])?;
            store.retain_entropy_crc_rows_one(&[first])?;
        }
        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(proof_offsets(&store)?, vec![limit, 2 * limit, neighbor]);
        let checksum = store
            .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(1)))?
            .expect("checksum in the cleared prefix");
        assert!(checksum.proof.is_none() && checksum.crc.is_some());
        assert_retired_content_family_is_empty(&store)?;
        store.retain_entropy_crc_rows(&[span])?;
        assert_eq!(proof_offsets(&store)?, vec![neighbor]);
        let checksum = store
            .view(|tx| tx.get_offset_meta(PartitionChunkOffset::from(1)))?
            .expect("checksum survives entropy retain");
        assert!(checksum.proof.is_none() && checksum.crc.is_some());
        assert_retired_content_family_is_empty(&store)?;
        Ok(())
    }

    #[test]
    fn open_refuses_unresolved_close_scratch_when_rocks_missing() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_close_scratch_missing");
        let rocks_dir = dir.path().join("rocks");
        let parked = dir.path().join(".rocks.close-scratch.1");
        fs::create_dir_all(&parked)?;
        fs::write(
            dir.path().join(".rocks.close-scratch-marker"),
            ".rocks.close-scratch.1\n",
        )?;

        let err = RocksSubmoduleStore::open(&rocks_dir)
            .expect_err("missing rocks/ with unresolved close-scratch marker must be refused");
        let text = format!("{err:#}");
        assert!(text.contains("unresolved close scratch"), "{text}");
        assert!(text.contains(".rocks.close-scratch.1"), "{text}");
        assert!(!rocks_dir.join("CURRENT").exists());
        assert!(!rocks_dir.join("SCHEMA").exists());

        let parked_err = RocksSubmoduleStore::open(&parked)
            .expect_err("opening the parked scratch directory directly must be refused");
        let parked_text = format!("{parked_err:#}");
        assert!(parked_text.contains("close scratch"), "{parked_text}");
        assert!(!parked.join("CURRENT").exists());
        assert!(!parked.join("SCHEMA").exists());
        Ok(())
    }

    #[test]
    fn open_refuses_unresolved_close_scratch_when_rocks_empty() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_close_scratch_empty");
        let rocks_dir = dir.path().join("rocks");
        let parked = dir.path().join(".rocks.close-scratch.2");
        fs::create_dir_all(&rocks_dir)?;
        fs::create_dir_all(&parked)?;
        fs::write(
            dir.path().join(".rocks.close-scratch-marker"),
            ".rocks.close-scratch.2\n",
        )?;

        let err = RocksSubmoduleStore::open(&rocks_dir)
            .expect_err("empty rocks/ with unresolved close-scratch marker must be refused");
        let text = format!("{err:#}");
        assert!(text.contains("unresolved close scratch"), "{text}");
        assert!(text.contains(".rocks.close-scratch.2"), "{text}");
        assert!(!rocks_dir.join("CURRENT").exists());
        assert!(!rocks_dir.join("SCHEMA").exists());
        Ok(())
    }

    #[test]
    fn chunk_intervals_crud_coalesce_clear_and_read_only_probe() -> eyre::Result<()> {
        use super::super::{ChunkIntervalRow, ChunkIntervalType};

        let dir = temp_dir("submodule_rocks_chunk_intervals");
        let rocks_dir = dir.path().join("rocks");
        let store = RocksSubmoduleStore::open(&rocks_dir)?;

        // Empty on fresh DB; metadata schema key stays completely disjoint.
        assert!(store.chunk_intervals()?.is_empty());

        // Replace + coalescing + read-your-own-writes inside one transaction.
        store.update(|tx| {
            tx.replace_chunk_intervals(&[
                ChunkIntervalRow {
                    start: PartitionChunkOffset(0),
                    end: PartitionChunkOffset(3),
                    chunk_type: ChunkIntervalType::Uninitialized,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(4),
                    end: PartitionChunkOffset(9),
                    chunk_type: ChunkIntervalType::Uninitialized,
                },
            ])?;
            assert_eq!(
                tx.rows().chunk_intervals()?,
                vec![ChunkIntervalRow {
                    start: PartitionChunkOffset(0),
                    end: PartitionChunkOffset(9),
                    chunk_type: ChunkIntervalType::Uninitialized,
                }]
            );
            Ok(())
        })?;

        // Incremental span updates split and coalesce neighbors.
        store.update(|tx| {
            tx.set_chunk_interval_spans(&[
                (
                    PartitionChunkOffset(2),
                    PartitionChunkOffset(5),
                    ChunkIntervalType::Entropy,
                ),
                (
                    PartitionChunkOffset(3),
                    PartitionChunkOffset(4),
                    ChunkIntervalType::Data,
                ),
            ])?;
            Ok(())
        })?;
        assert_eq!(
            store.chunk_intervals()?,
            vec![
                ChunkIntervalRow {
                    start: PartitionChunkOffset(0),
                    end: PartitionChunkOffset(1),
                    chunk_type: ChunkIntervalType::Uninitialized,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(2),
                    end: PartitionChunkOffset(2),
                    chunk_type: ChunkIntervalType::Entropy,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(3),
                    end: PartitionChunkOffset(4),
                    chunk_type: ChunkIntervalType::Data,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(5),
                    end: PartitionChunkOffset(5),
                    chunk_type: ChunkIntervalType::Entropy,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(6),
                    end: PartitionChunkOffset(9),
                    chunk_type: ChunkIntervalType::Uninitialized,
                },
            ]
        );

        // Read-only probe detects authority bit and Data/Entropy while closed.
        drop(store);
        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&rocks_dir)?,
            ReadOnlyChunkLabels::Migrated { has_labels: true }
        );

        // `clear()` wipes chunk intervals while keeping the RocksDB schema row
        // and chunk-interval authority bit.
        let store = RocksSubmoduleStore::open(&rocks_dir)?;
        assert!(store.has_chunk_intervals_authority()?);
        store.clear()?;
        assert!(store.chunk_intervals()?.is_empty());
        assert!(store.has_chunk_intervals_authority()?);
        drop(store);
        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&rocks_dir)?,
            ReadOnlyChunkLabels::Migrated { has_labels: false }
        );

        // Reopen succeeds (schema row and authority bit survived `clear()`).
        let reopened = RocksSubmoduleStore::open(&rocks_dir)?;
        assert!(reopened.chunk_intervals()?.is_empty());
        assert!(reopened.has_chunk_intervals_authority()?);
        Ok(())
    }

    #[test]
    fn replace_chunk_intervals_rejects_invalid_rows_without_mutating_overlay() -> eyre::Result<()> {
        use super::super::{ChunkIntervalRow, ChunkIntervalType};

        let dir = temp_dir("submodule_rocks_chunk_intervals_invalid");
        let rocks_dir = dir.path().join("rocks");
        let store = RocksSubmoduleStore::open(&rocks_dir)?;
        let initial = vec![ChunkIntervalRow {
            start: PartitionChunkOffset(0),
            end: PartitionChunkOffset(9),
            chunk_type: ChunkIntervalType::Entropy,
        }];
        store.update(|tx| tx.replace_chunk_intervals(&initial))?;

        let invalid_cases = [
            (
                "inverted",
                vec![ChunkIntervalRow {
                    start: PartitionChunkOffset(5),
                    end: PartitionChunkOffset(3),
                    chunk_type: ChunkIntervalType::Data,
                }],
                "inverted",
            ),
            (
                "duplicate_start",
                vec![
                    ChunkIntervalRow {
                        start: PartitionChunkOffset(2),
                        end: PartitionChunkOffset(3),
                        chunk_type: ChunkIntervalType::Data,
                    },
                    ChunkIntervalRow {
                        start: PartitionChunkOffset(2),
                        end: PartitionChunkOffset(5),
                        chunk_type: ChunkIntervalType::Entropy,
                    },
                ],
                "duplicate",
            ),
            (
                "overlapping",
                vec![
                    ChunkIntervalRow {
                        start: PartitionChunkOffset(0),
                        end: PartitionChunkOffset(4),
                        chunk_type: ChunkIntervalType::Data,
                    },
                    ChunkIntervalRow {
                        start: PartitionChunkOffset(4),
                        end: PartitionChunkOffset(7),
                        chunk_type: ChunkIntervalType::Entropy,
                    },
                ],
                "overlapping",
            ),
        ];

        for (label, bad_rows, expected_msg) in invalid_cases {
            store.update(|tx| {
                let err = tx
                    .replace_chunk_intervals(&bad_rows)
                    .expect_err("invalid rows must be rejected");
                assert!(
                    err.to_string().contains(expected_msg),
                    "{label}: unexpected error {err:#}"
                );
                // Overlay must remain untouched after a rejected replace.
                assert_eq!(tx.rows().chunk_intervals()?, initial, "{label}");
                Ok(())
            })?;
            assert_eq!(store.chunk_intervals()?, initial, "{label}");
        }
        Ok(())
    }

    #[test]
    fn placement_scan_errors_on_malformed_interval_key() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_malformed_interval_key");
        let rocks_dir = dir.path().join("rocks");
        let store = RocksSubmoduleStore::open(&rocks_dir)?;
        let handle = cf_handle(&store.db, Cf::Interval)?;
        // 5-byte key sorts right between offset 5 and offset 6, inside `[0, 10]`.
        store
            .db
            .put_cf(&handle, [0_u8, 0, 0, 5, 0], [0_u8; 4])
            .wrap_err("seed malformed interval key")?;

        let err = store
            .view(|tx| tx.tx_intervals_in_range(PartitionChunkOffset(0), PartitionChunkOffset(10)))
            .expect_err("malformed placement key must error instead of being skipped");
        assert!(err.to_string().contains("invalid placement key"), "{err:#}");
        Ok(())
    }

    #[test]
    fn malformed_chunk_interval_key_returns_error_on_load_and_read_only_probe() -> eyre::Result<()>
    {
        use super::super::{ChunkIntervalRow, ChunkIntervalType};

        for (label, bad_key) in [
            ("short_key", vec![b'I', 0_u8]),
            ("long_key", vec![b'I', 0_u8, 0, 0, 0, 1]),
        ] {
            let dir = temp_dir(&format!("submodule_rocks_bad_chunk_key_{label}"));
            let rocks_dir = dir.path().join("rocks");
            let store = RocksSubmoduleStore::open(&rocks_dir)?;
            // Seed a valid interval after offset 0 so silent truncation would
            // hide stored Data labels.
            store.update(|tx| {
                tx.replace_chunk_intervals(&[ChunkIntervalRow {
                    start: PartitionChunkOffset(2),
                    end: PartitionChunkOffset(5),
                    chunk_type: ChunkIntervalType::Data,
                }])
            })?;
            let handle = cf_handle(&store.db, Cf::Metadata)?;
            store
                .db
                .put_cf(&handle, &bad_key, [0_u8; 5])
                .wrap_err("seed malformed chunk interval key")?;

            let load_err = store
                .chunk_intervals()
                .expect_err("malformed chunk interval key must error on load");
            assert!(
                load_err.to_string().contains("invalid chunk interval key"),
                "{label}: {load_err:#}"
            );

            let touch_err = store
                .view(|tx| {
                    tx.chunk_intervals_cover(
                        PartitionChunkOffset(0),
                        PartitionChunkOffset(5),
                        ChunkIntervalType::Data,
                    )
                })
                .expect_err("malformed chunk interval key must error on touching scan");
            assert!(
                touch_err.to_string().contains("invalid chunk interval key"),
                "{label}: {touch_err:#}"
            );

            drop(store);
            let ro_err = RocksSubmoduleStore::read_only_chunk_labels(&rocks_dir)
                .expect_err("malformed chunk interval key must error on read-only probe");
            assert!(
                ro_err.to_string().contains("invalid chunk interval key"),
                "{label}: {ro_err:#}"
            );
        }
        Ok(())
    }

    #[test]
    fn chunk_interval_at_and_single_point_cover_match_snapshot_and_overlay() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_chunk_interval_at");
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        // Empty chunk intervals (non-interval Metadata keys still exist).
        store.view(|tx| {
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(0))?, None);
            assert!(!tx.chunk_intervals_cover(
                PartitionChunkOffset(0),
                PartitionChunkOffset(0),
                ChunkIntervalType::Data,
            )?);
            Ok(())
        })?;

        store.update(|tx| {
            tx.replace_chunk_intervals(&[
                ChunkIntervalRow {
                    start: PartitionChunkOffset(2),
                    end: PartitionChunkOffset(5),
                    chunk_type: ChunkIntervalType::Entropy,
                },
                ChunkIntervalRow {
                    start: PartitionChunkOffset(8),
                    end: PartitionChunkOffset(12),
                    chunk_type: ChunkIntervalType::Data,
                },
            ])
        })?;

        store.view(|tx| {
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(0))?, None);
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(1))?, None);
            assert_eq!(
                tx.chunk_interval_at(PartitionChunkOffset(2))?
                    .map(|r| r.chunk_type),
                Some(ChunkIntervalType::Entropy)
            );
            assert_eq!(
                tx.chunk_interval_at(PartitionChunkOffset(5))?
                    .map(|r| r.chunk_type),
                Some(ChunkIntervalType::Entropy)
            );
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(6))?, None);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(8),
                PartitionChunkOffset(8),
                ChunkIntervalType::Data,
            )?);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(12),
                PartitionChunkOffset(12),
                ChunkIntervalType::Data,
            )?);
            assert!(!tx.chunk_intervals_cover(
                PartitionChunkOffset(13),
                PartitionChunkOffset(13),
                ChunkIntervalType::Data,
            )?);
            Ok(())
        })?;

        // Overlay visibility inside a write batch (splits, overwrites, and full clear).
        store.update(|tx| {
            tx.set_chunk_interval_spans(&[
                (
                    PartitionChunkOffset(3),
                    PartitionChunkOffset(4),
                    ChunkIntervalType::Data,
                ),
                (
                    PartitionChunkOffset(9),
                    PartitionChunkOffset(10),
                    ChunkIntervalType::Interrupted,
                ),
            ])?;
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(2),
                PartitionChunkOffset(2),
                ChunkIntervalType::Entropy,
            )?);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(3),
                PartitionChunkOffset(3),
                ChunkIntervalType::Data,
            )?);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(5),
                PartitionChunkOffset(5),
                ChunkIntervalType::Entropy,
            )?);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(9),
                PartitionChunkOffset(9),
                ChunkIntervalType::Interrupted,
            )?);
            assert!(tx.chunk_intervals_cover(
                PartitionChunkOffset(11),
                PartitionChunkOffset(11),
                ChunkIntervalType::Data,
            )?);
            tx.replace_chunk_intervals(&[])?;
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(3))?, None);
            assert_eq!(tx.chunk_interval_at(PartitionChunkOffset(11))?, None);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn empty_commit_skips_wal_sync_when_clean_and_syncs_when_group_dirty() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_empty_commit");
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        store.set_wal_backstop(Duration::from_secs(60));
        store.enable_group_commit(8)?;

        let before = store.wal_sync_count();
        store.update(|_| Ok(()))?;
        assert_eq!(
            store.wal_sync_count(),
            before,
            "empty update with clean group must not pay a WAL fsync"
        );

        // Unsynced group-commit registration leaves the WAL dirty; an empty
        // synced update must still flush the WAL and cover the generation.
        store.update_registration(|tx| {
            let root = H256::repeat_byte(0x42);
            tx.add_tx_leaf_binding(root, &test_binding(root, root, 32), &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(
                PartitionChunkOffset(0),
                PartitionChunkOffset(0),
                Some(root),
            )?;
            tx.add_data_root_info(
                test_commitment(root, 32),
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(0),
                    data_size: 32,
                    data_root: DataRoot(root),
                },
            )
        })?;
        let published = store.published_generation();
        assert!(store.durable_generation() < published);
        let before_dirty = store.wal_sync_count();
        store.update(|_| Ok(()))?;
        assert_eq!(store.wal_sync_count(), before_dirty + 1);
        assert!(store.durable_generation() >= published);
        Ok(())
    }

    #[test]
    fn presence_reconcile_methods_respect_wal_failure_guard() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_reconcile_wal_guard");
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        store.update(|tx| {
            tx.write_packed_offset_rows(vec![PackedOffsetRow {
                offset: PartitionChunkOffset(0),
                crc: Some(1234),
                proof: None,
            }])?;
            Ok(())
        })?;
        store.fail_next_synced_write();
        let _ = store.set_reset_in_progress().unwrap_err();
        assert!(store.wal_sync_failed());

        let del_err = store
            .delete_presence_ranges(&[(PartitionChunkOffset(0), PartitionChunkOffset(0))])
            .unwrap_err();
        assert!(del_err.to_string().contains("read-only"), "{del_err:#}");

        let ret_err = store
            .retain_entropy_crc_rows(&[(PartitionChunkOffset(0), PartitionChunkOffset(0))])
            .unwrap_err();
        assert!(ret_err.to_string().contains("read-only"), "{ret_err:#}");
        Ok(())
    }

    #[test]
    fn chunk_intervals_authority_cache_tracks_commit_failure_and_clear() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_authority_cache");
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        assert!(!store.has_chunk_intervals_authority()?);

        // Failed synced write must NOT poison the authority cache.
        store.fail_next_synced_write();
        let _ = store
            .update(|tx| {
                tx.set_chunk_interval_spans(&[(
                    PartitionChunkOffset(0),
                    PartitionChunkOffset(3),
                    ChunkIntervalType::Entropy,
                )])
            })
            .unwrap_err();
        assert!(!store.has_chunk_intervals_authority()?);
        drop(store);

        // Reopen cleanly, commit authority, verify cache + clear.
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        assert!(!store.has_chunk_intervals_authority()?);
        store.update(|tx| {
            tx.set_chunk_interval_spans(&[(
                PartitionChunkOffset(0),
                PartitionChunkOffset(3),
                ChunkIntervalType::Entropy,
            )])
        })?;
        assert!(store.has_chunk_intervals_authority()?);
        store.clear_chunk_intervals_authority_for_test()?;
        assert!(!store.has_chunk_intervals_authority()?);
        #[expect(
            clippy::redundant_closure_for_method_calls,
            reason = "RocksRead<'_> lifetime parameter requires an HRTB closure"
        )]
        let on_disk_authority = store.view(|tx| tx.has_chunk_intervals_authority())?;
        assert!(!on_disk_authority);
        Ok(())
    }

    #[test]
    fn offset_meta_presence_matches_dense_sparse_and_overlay() -> eyre::Result<()> {
        let dir = temp_dir("submodule_rocks_offset_meta_presence");
        let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
        store.update(|tx| {
            let mut rows = Vec::new();
            for offset in [0_u32, 1, 2, 5, 20, 21, 50] {
                rows.push(PackedOffsetRow {
                    offset: PartitionChunkOffset(offset),
                    crc: Some(offset + 1),
                    proof: None,
                });
            }
            tx.write_packed_offset_rows(rows)?;
            Ok(())
        })?;
        let query: Vec<PartitionChunkOffset> = [0_u32, 1, 2, 3, 4, 5, 19, 20, 21, 22, 49, 50, 51]
            .into_iter()
            .map(PartitionChunkOffset)
            .collect();
        let expected = vec![
            true, true, true, false, false, true, false, true, true, false, false, true, false,
        ];
        store.view(|tx| {
            assert_eq!(tx.offset_meta_presence(&query)?, expected);
            for (&offset, &want) in query.iter().zip(&expected) {
                assert_eq!(tx.has_offset_meta(offset)?, want);
            }
            Ok(())
        })?;
        // Verify overlay puts and deletes are respected too.
        store.update(|tx| {
            tx.write_packed_offset_rows(vec![PackedOffsetRow {
                offset: PartitionChunkOffset(3),
                crc: Some(99),
                proof: None,
            }])?;
            tx.delete(Cf::OffsetMeta, &encode_key(PartitionChunkOffset(20)));
            let mut want_overlay = expected.clone();
            want_overlay[3] = true; // offset 3 added
            want_overlay[7] = false; // offset 20 deleted
            assert_eq!(tx.offset_meta_presence(&query)?, want_overlay);
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn has_offset_meta_and_offset_meta_presence_reject_malformed_values() -> eyre::Result<()> {
        let malformed_cases: &[(&str, &[u8])] = &[
            ("too_short", &[1]),
            ("bad_format", &[0x02, 0x99]),
            ("unknown_flags", &[0x82, 0x01]),
            ("no_flags", &[0x00, 0x01]),
            ("truncated_crc", &[0xAA, 0x02, 0x01]),
            ("empty_proof", &[0x01, 0x01]),
            (
                "extra_bytes_before_crc_only",
                &[0xFF, 1, 2, 3, 4, 0x02, 0x01],
            ),
        ];
        for (idx, (label, bad_bytes)) in malformed_cases.iter().enumerate() {
            let dir = temp_dir(&format!("submodule_rocks_bad_offset_meta_{label}"));
            let store = RocksSubmoduleStore::open(dir.path().join("rocks"))?;
            let valid_offset = PartitionChunkOffset(0);
            let bad_offset = PartitionChunkOffset(u32::try_from(idx + 2).unwrap());
            store.update(|tx| {
                tx.write_packed_offset_rows(vec![PackedOffsetRow {
                    offset: valid_offset,
                    crc: Some(42),
                    proof: None,
                }])?;
                Ok(())
            })?;
            // Inject malformed value directly into Cf::OffsetMeta.
            let handle = cf_handle(&store.db, Cf::OffsetMeta)?;
            store
                .db
                .put_cf(&handle, encode_key(bad_offset), bad_bytes)
                .wrap_err("seed malformed offset meta")?;

            store.view(|tx| {
                assert!(tx.has_offset_meta(valid_offset)?);
                assert!(!tx.has_offset_meta(PartitionChunkOffset(1))?);
                assert!(
                    tx.has_offset_meta(bad_offset).is_err(),
                    "{label}: has_offset_meta accepted malformed OffsetMeta"
                );
                assert!(
                    tx.offset_meta_presence(&[valid_offset, bad_offset])
                        .is_err(),
                    "{label}: offset_meta_presence accepted malformed OffsetMeta"
                );
                Ok(())
            })?;
            // Overlay malformed value must also be rejected.
            store.update(|tx| {
                let overlay_offset = PartitionChunkOffset(100);
                tx.put_bytes(
                    Cf::OffsetMeta,
                    &encode_key(overlay_offset),
                    bad_bytes.to_vec(),
                );
                assert!(
                    tx.has_offset_meta(overlay_offset).is_err(),
                    "{label}: overlay has_offset_meta accepted malformed OffsetMeta"
                );
                assert!(
                    tx.offset_meta_presence(&[valid_offset, overlay_offset])
                        .is_err(),
                    "{label}: overlay offset_meta_presence accepted malformed OffsetMeta"
                );
                // Clean overlay before commit so the update stays valid.
                tx.delete(Cf::OffsetMeta, &encode_key(overlay_offset));
                Ok(())
            })?;
        }
        Ok(())
    }
}
