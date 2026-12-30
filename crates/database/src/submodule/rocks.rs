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

/// Bounded prefix scan of data-commitment rows.
///
/// `truncated` is true when another row remained after `limit` rows were read.
/// `error` is set when the iterator failed after those rows were decoded. The
/// rows stay usable. `data_root_rows_read` counts every data-root index row
/// charged against `limit`, decodable or not.
#[derive(Debug)]
pub struct BoundedDataRootInfos {
    pub rows: Vec<DataRootInfo>,
    pub truncated: bool,
    pub error: Option<eyre::Report>,
    pub data_root_rows_read: u32,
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
        let b = Self::baseline();
        [
            b,
            Self {
                name: "block-16k",
                block_bytes: 16 * 1024,
                ..b
            },
            Self {
                name: "block-256k",
                block_bytes: 256 * 1024,
                ..b
            },
            Self {
                name: "cache-1g",
                block_cache_bytes: 1024 * 1024 * 1024,
                share_resources: false,
                ..b
            },
            Self {
                name: "blobs",
                blobs: true,
                ..b
            },
            Self {
                name: "no-compress",
                compress: false,
                ..b
            },
            Self {
                name: "direct-io",
                direct_io: true,
                ..b
            },
            Self {
                name: "universal",
                universal: true,
                ..b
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
                ..b
            },
            // RocksDB 10.4 does not scale this count with buffers or families.
            Self {
                name: "no-wal-recycle",
                recycle_log_file_num: 0,
                ..b
            },
            Self {
                name: "fdatasync-wal",
                use_fsync: false,
                ..b
            },
            // A full log switches, and the next log reuses that file.
            Self {
                name: "fdatasync-wal-rotate",
                use_fsync: false,
                max_total_wal_size: WAL_ROTATE_BYTES,
                ..b
            },
            // Same cap with baseline `fsync`, so a run can separate the two.
            Self {
                name: "fsync-wal-rotate",
                max_total_wal_size: WAL_ROTATE_BYTES,
                ..b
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
                ..b
            },
            Self {
                name: "all-blooms",
                bloom_all_families: true,
                ..b
            },
            Self {
                name: "datapath-bloom",
                data_path_bloom: true,
                ..b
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
        let on = |b| if b { "on" } else { "off" };
        let compression = if self.compress { "lz4" } else { "none" };
        let blob = if self.blobs {
            format!("on blob_min_bytes={BLOB_MIN_BYTES}")
        } else {
            "off".to_string()
        };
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
        format!(
            "rocks={} recycle_log_file_num={} use_fsync={} max_total_wal_size={} small_file_compact_threshold={} compression={compression} block_bytes={} blob={blob} direct_io={} compaction={compaction} filters={filters} blooms={blooms} jobs={} target_file_bytes={} block_cache_bytes={} cache_shard_bits={} shared_resources={}",
            self.name,
            self.recycle_log_file_num,
            self.use_fsync,
            self.max_total_wal_size,
            self.small_file_compact_threshold,
            self.block_bytes,
            on(self.direct_io),
            self.background_jobs,
            self.target_file_bytes,
            self.block_cache_bytes,
            self.cache_shard_bits,
            on(self.share_resources),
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

const CF_COUNT: usize = 7;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cf {
    /// Offset row in `ChunkMetaByOffset`. The value is the versioned proof
    /// and checksum.
    OffsetMeta,
    DataRoots,
    /// Retired pending body migration queue (`PendingBodyMigrations`).
    /// `DataSyncService` is the sole `Entropy -> Data` owner, so nothing
    /// writes or reads this family. Opened lazily only when already present
    /// on disk (e.g. `5.0.2` directories); writable open clears any stale rows.
    Pending,
    Interval,
    /// Pure `MetadataKey` key-value pairs (4-byte little-endian keys).
    Metadata,
    /// Retired content-hash index: content_hash (32 bytes) ‖ partition
    /// offset (u32 big-endian), empty value. Opened lazily only when already
    /// present on disk (e.g. `5.0.2` directories).
    Content,
    /// Chunk-type interval rows (`start_u32_be` -> `end_u32_be ‖ chunk_type`).
    /// Additive RocksDB v1 family created on fresh directories and on first
    /// writable open of pre-upgrade `5.0.2` directories.
    ChunkIntervals,
}

impl Cf {
    const ALL: [Self; CF_COUNT] = [
        Self::OffsetMeta,
        Self::DataRoots,
        Self::Pending,
        Self::Interval,
        Self::Metadata,
        Self::Content,
        Self::ChunkIntervals,
    ];

    /// Live column families created for fresh RocksDB v1 directories.
    const LIVE: [Self; 5] = [
        Self::OffsetMeta,
        Self::DataRoots,
        Self::Interval,
        Self::Metadata,
        Self::ChunkIntervals,
    ];

    /// Live column families that must already exist on any pre-existing
    /// RocksDB v1 directory (`5.0.2`+). `ChunkIntervals` is additive and
    /// created automatically on the first writable open if absent.
    const REQUIRED_EXISTING: [Self; 4] = [
        Self::OffsetMeta,
        Self::DataRoots,
        Self::Interval,
        Self::Metadata,
    ];

    /// Retired column families that are no longer created on fresh directories
    /// and are opened lazily only when `DB::list_cf` reports they already exist
    /// on disk (e.g. `5.0.2` directories).
    const RETIRED: [Self; 2] = [Self::Pending, Self::Content];

    const fn is_retired(self) -> bool {
        matches!(self, Self::Pending | Self::Content)
    }

    fn index(self) -> usize {
        match self {
            Self::OffsetMeta => 0,
            Self::DataRoots => 1,
            Self::Pending => 2,
            Self::Interval => 3,
            Self::Metadata => 4,
            Self::Content => 5,
            Self::ChunkIntervals => 6,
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
            Self::ChunkIntervals => "ChunkIntervals",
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
        fn release<K: Eq + std::hash::Hash>(map: &mut HashMap<K, usize>, key: &K) {
            if let Some(count) = map.get_mut(key) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    map.remove(key);
                }
            }
        }
        let mut held = open_directories()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        release(&mut held.paths, &self.path);
        if let Some(inode) = self.inode {
            release(&mut held.inodes, &inode);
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
        let empty = |name: String| ColumnFileUsage {
            name,
            sst_files: 0,
            sst_bytes: 0,
            blob_files: 0,
            blob_bytes: 0,
        };
        let mut by_name: BTreeMap<String, ColumnFileUsage> = BTreeMap::new();
        for file in self.db.live_files().wrap_err("list live files")? {
            let entry = by_name
                .entry(file.column_family_name.clone())
                .or_insert_with(|| empty(file.column_family_name.clone()));
            let bytes = u64::try_from(file.size).unwrap_or(u64::MAX);
            if file.name.ends_with(".blob") {
                entry.blob_files = entry.blob_files.saturating_add(1);
                entry.blob_bytes = entry.blob_bytes.saturating_add(bytes);
            } else {
                entry.sst_files = entry.sst_files.saturating_add(1);
                entry.sst_bytes = entry.sst_bytes.saturating_add(bytes);
            }
        }
        for name in DB::list_cf(&Options::default(), &self.path).unwrap_or_default() {
            let Some(handle) = self.db.cf_handle(&name) else {
                continue;
            };
            let entry = by_name
                .entry(name.clone())
                .or_insert_with(|| empty(name.clone()));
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

    /// Bounded prefix scan of data-commitment rows, in key order.
    ///
    /// At most `limit` rows are charged. The key is checked before the value is
    /// read. When another row remains after `limit`, `truncated` is set without
    /// reading its value. A key or a value that does not decode still counts
    /// toward `limit` and `data_root_rows_read`. A value is decoded from the
    /// borrowed slice. An iterator error returns the rows already decoded.
    pub fn data_root_infos_bounded(
        &self,
        commitment: DataCommitment,
        limit: usize,
    ) -> eyre::Result<BoundedDataRootInfos> {
        let limit = limit.max(1);
        let handle = cf_handle(&self.db, Cf::DataRoots)?;
        let mut opts = ReadOptions::default();
        opts.set_prefix_same_as_start(true);
        let prefix = commitment.0.0;
        let snap = self.db.snapshot();
        let mut iter = snap.raw_iterator_cf_opt(&handle, opts);
        iter.seek(prefix);
        let mut rows = Vec::new();
        let mut truncated = false;
        let mut error = None;
        let mut data_root_rows_read = 0_usize;
        // Key shape and the budget are decided before `value()`, so a key past
        // the limit and a malformed key do not read a value.
        while let Some(key) = iter.key() {
            if key.len() < 32 || key[..32] != prefix {
                break;
            }
            if data_root_rows_read == limit {
                truncated = true;
                break;
            }
            if records::decode_data_root_key(key).is_err() {
                data_root_rows_read += 1;
                iter.next();
                continue;
            }
            let Some(value) = iter.value() else {
                error = Some(match iter.status() {
                    Err(err) => eyre::eyre!("scan data-root placements: {err}"),
                    Ok(()) => eyre::eyre!("scan data-root placements: missing value"),
                });
                break;
            };
            // Count the read, not the decode. A bad value still costs a read.
            #[cfg(any(test, feature = "test-utils"))]
            note_data_root_row_read();
            data_root_rows_read += 1;
            if let Ok(point) = records::decode_data_root(value) {
                rows.push(DataRootInfo {
                    start_offset: irys_types::RelativeChunkOffset(point.tx_start),
                    data_size: point.data_size,
                    data_root: DataRoot(H256(point.data_root)),
                });
            }
            iter.next();
        }
        if error.is_none()
            && let Err(err) = iter.status()
        {
            truncated = false;
            error = Some(eyre::eyre!("scan data-root placements: {err}"));
        }
        Ok(BoundedDataRootInfos {
            rows,
            truncated,
            error,
            data_root_rows_read: u32::try_from(data_root_rows_read).unwrap_or(u32::MAX),
        })
    }

    /// Extra data-commitment rows for one upload. The interval and the path are not written.
    ///
    /// A receipt test uses these rows to count a prefix scan. `starts` are partition starts.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn insert_data_root_copies(
        &self,
        commitment: &DataCommitment,
        data_root: &DataRoot,
        data_size: u64,
        starts: std::ops::Range<u32>,
    ) -> eyre::Result<()> {
        let _guard = self.lock_write();
        let handle = cf_handle(&self.db, Cf::DataRoots)?;
        let mut batch = WriteBatch::default();
        for start in starts {
            let value = records::DataRootPlacement {
                end: start,
                tx_start: i32::try_from(start).unwrap_or(i32::MAX),
                data_size,
                data_root: data_root.0.0,
            };
            batch.put_cf(
                &handle,
                records::data_root_key(commitment, start),
                records::encode_data_root(&value),
            );
        }
        self.db
            .write_opt(batch, &write_opts(false, false))
            .wrap_err("write data-root copies")?;
        Ok(())
    }

    /// One raw data-commitment row, including a key or value the decoder rejects.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn insert_raw_data_root(&self, key: &[u8], value: &[u8]) -> eyre::Result<()> {
        let _guard = self.lock_write();
        let handle = cf_handle(&self.db, Cf::DataRoots)?;
        let mut batch = WriteBatch::default();
        batch.put_cf(&handle, key, value);
        self.db
            .write_opt(batch, &write_opts(false, false))
            .wrap_err("write raw data-root row")?;
        Ok(())
    }

    /// Flush and compact the offset family, rewriting the bottom level.
    #[cfg(any(test, feature = "bench"))]
    pub fn compact_data_paths(&self) -> eyre::Result<()> {
        self.compact_column_force(Cf::OffsetMeta)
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
        // every required RocksDB v1 family. `ChunkIntervals` is additive and
        // created on first writable open if absent. Retired families (Pending,
        // Content) are opened lazily only when already present on disk.
        let (present_retired, unknown, create_missing_cfs) = existing_families(&path)?;
        log_unknown_families(&path, &unknown);
        // Recovery flushes a non-empty memtable with the options of this
        // open. Default options drop a prefix extractor. Refuse before open.
        refuse_unknown_prefix_extractor(&path, &unknown)?;
        // That flush retires the WAL before the feature flags and the schema
        // row are checked, so a refusal keeps the new SST and manifest.
        // Read both through a read-only open: it applies the log in memory
        // and does not write it. A missing row is not stamped on that open.
        refuse_unwritable_recovery(&path)?;
        let create_if_missing = !path.join("CURRENT").is_file();
        let (db, stats) = open_db(
            &path,
            &tuning,
            collect_stats,
            preload_tables,
            resources.as_deref(),
            create_if_missing,
            create_if_missing || create_missing_cfs,
            &present_retired,
            &unknown,
        )?;
        ensure_feature_flags(&db, &path, true)?;
        let chunk_intervals_authoritative = read_feature_flags(&db)?
            .is_some_and(|flags| (flags.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) != 0);
        ensure_schema_row(&db, &path)?;
        clear_retired_families(&db, &path)?;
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
        use rocksdb::properties as prop;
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
            (prop::IS_WRITE_STOPPED, "irys.rocksdb.write_stopped"),
            (
                prop::ACTUAL_DELAYED_WRITE_RATE,
                "irys.rocksdb.delayed_write_rate",
            ),
            (
                prop::NUM_RUNNING_COMPACTIONS,
                "irys.rocksdb.running_compactions",
            ),
            (prop::NUM_RUNNING_FLUSHES, "irys.rocksdb.running_flushes"),
            (prop::COMPACTION_PENDING, "irys.rocksdb.compaction_pending"),
            (
                prop::BLOCK_CACHE_USAGE,
                "irys.rocksdb.block_cache_usage_bytes",
            ),
            (
                prop::BLOCK_CACHE_CAPACITY,
                "irys.rocksdb.block_cache_capacity_bytes",
            ),
            (
                prop::BLOCK_CACHE_PINNED_USAGE,
                "irys.rocksdb.block_cache_pinned_bytes",
            ),
            (prop::CUR_SIZE_ALL_MEM_TABLES, "irys.rocksdb.memtable_bytes"),
        ] {
            set_db_gauge(&self.db, property, metric, submodule);
        }
        for cf in families() {
            let Ok(handle) = cf_handle(&self.db, cf) else {
                continue;
            };
            let name = cf.name();
            for (property, metric) in [
                (prop::ESTIMATE_NUM_KEYS, "irys.rocksdb.estimate_num_keys"),
                (
                    prop::LIVE_SST_FILES_SIZE,
                    "irys.rocksdb.live_sst_files_size_bytes",
                ),
                (
                    prop::SIZE_ALL_MEM_TABLES,
                    "irys.rocksdb.memtable_size_bytes",
                ),
                (
                    prop::ESTIMATE_PENDING_COMPACTION_BYTES,
                    "irys.rocksdb.pending_compaction_bytes",
                ),
            ] {
                set_cf_gauge(&self.db, handle, property, metric, submodule, name);
            }
            // Level property is owned. It does not share the `&PropName` table.
            set_cf_gauge(
                &self.db,
                handle,
                prop::num_files_at_level(0),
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
        let _guard = self.lock_write();
        for cf in families() {
            let Some(handle) = cf_handle_if_present(&self.db, cf)? else {
                continue;
            };
            self.db.flush_cf(handle).wrap_err("flush column family")?;
            self.db
                .compact_range_cf(handle, None::<&[u8]>, None::<&[u8]>);
        }
        // The injected failure stands in for `flush_wal` returning an error.
        check_injected_synced_write_failure(&self.group, &self.submodule)?;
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
        let mut add_cf = |handle: &rocksdb::ColumnFamily| -> eyre::Result<()> {
            pending_compaction_bytes = pending_compaction_bytes.saturating_add(int_property_cf(
                &self.db,
                handle,
                "rocksdb.estimate-pending-compaction-bytes",
            )?);
            flushes = flushes.saturating_add(flush_jobs_cf(&self.db, handle)?);
            Ok(())
        };
        for cf in families() {
            if let Some(handle) = cf_handle_if_present(&self.db, cf)? {
                add_cf(handle)?;
            }
        }
        if let Some(handle) = self.db.cf_handle("default") {
            add_cf(handle)?;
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

    fn reconcile_presence_groups(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
        mut step: impl FnMut(
            &[(PartitionChunkOffset, PartitionChunkOffset)],
        ) -> eyre::Result<PresenceReconcile>,
    ) -> eyre::Result<PresenceReconcile> {
        let mut total = PresenceReconcile::default();
        for group in group_presence_pieces(presence_subspans(self, ranges)?) {
            let part = step(&group)?;
            total.path_hash_rows = total.path_hash_rows.saturating_add(part.path_hash_rows);
            total.data_path_rows = total.data_path_rows.saturating_add(part.data_path_rows);
        }
        Ok(total)
    }

    /// Delete presence rows in each inclusive span.
    ///
    /// Consecutive pieces share one synced batch while their offset count stays
    /// within [`DELETE_SUBRANGE_OFFSETS`].
    pub(super) fn delete_presence_ranges(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        self.reconcile_presence_groups(ranges, |group| self.delete_presence_ranges_one(group))
    }

    fn reconcile_presence_batch(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
        context: &'static str,
        build: impl FnOnce(
            &[(u32, u32)],
            &rocksdb::Snapshot<'_>,
            &rocksdb::ColumnFamily,
            &mut WriteBatch,
        ) -> eyre::Result<u64>,
    ) -> eyre::Result<PresenceReconcile> {
        self.ensure_writable()?;
        let spans = coalesced_u32_spans(ranges);
        if spans.is_empty() {
            return Ok(PresenceReconcile::default());
        }
        let _guard = self.lock_write();
        self.ensure_writable()?;
        let snap = self.db.snapshot();
        let data = cf_handle(&self.db, Cf::OffsetMeta)?;
        let mut batch = WriteBatch::new();
        let data_path_rows = build(&spans, &snap, data, &mut batch)?;
        drop(snap);
        if data_path_rows == 0 {
            return Ok(PresenceReconcile::default());
        }
        self.write_synced_batch(batch, context)?;
        Ok(PresenceReconcile {
            path_hash_rows: 0,
            data_path_rows,
        })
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
        self.reconcile_presence_batch(
            ranges,
            "reconcile presence rows",
            |spans, snap, data, batch| {
                let mut counts = vec![0_u64; spans.len()];
                let mut sparse_keys = vec![Vec::<Vec<u8>>::new(); spans.len()];
                // One iterator for every span. A fresh iterator per span rebuilds the
                // range-tombstone map, which dominates when the family is fragmented.
                scan_offset_spans(&self.db, snap, Cf::OffsetMeta, spans, |key, _| {
                    let offset = PartitionChunkOffset::decode(key)?;
                    let Some(index) = span_of(spans, offset.0) else {
                        return Ok(false);
                    };
                    counts[index] = counts[index].saturating_add(1);
                    if (counts[index] as usize) <= RANGE_TOMBSTONE_KEY_LIMIT {
                        sparse_keys[index].push(key.to_vec());
                    }
                    Ok(false)
                })?;
                let total = counts.iter().fold(0_u64, |sum, c| sum.saturating_add(*c));
                for (index, count) in counts.into_iter().enumerate() {
                    if count == 0 {
                        continue;
                    }
                    if sparse_keys[index].len() as u64 == count {
                        for key in &sparse_keys[index] {
                            batch.delete_cf(data, key);
                        }
                    } else {
                        let (start, end) = spans[index];
                        batch.delete_range_cf(
                            data,
                            encode_key(PartitionChunkOffset(start)),
                            exclusive_end_key(PartitionChunkOffset(end)),
                        );
                    }
                }
                Ok(total)
            },
        )
    }

    /// Drop proof rows in each span. Keep a checksum-only row.
    ///
    /// Consecutive pieces share one synced batch under the same offset bound as
    /// [`Self::delete_presence_ranges`].
    pub fn retain_entropy_crc_rows(
        &self,
        ranges: &[(PartitionChunkOffset, PartitionChunkOffset)],
    ) -> eyre::Result<PresenceReconcile> {
        self.reconcile_presence_groups(ranges, |group| self.retain_entropy_crc_rows_one(group))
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
        self.reconcile_presence_batch(
            ranges,
            "drop entropy proof rows",
            |spans, snap, data, batch| {
                let mut count = 0_u64;
                scan_offset_spans(&self.db, snap, Cf::OffsetMeta, spans, |key, value| {
                    if stored_offset_meta(value)?.proof.is_some() {
                        batch.delete_cf(data, key);
                        count = count.saturating_add(1);
                    }
                    Ok(false)
                })?;
                Ok(count)
            },
        )
    }

    #[cfg(test)]
    fn flush_memtables(&self) -> eyre::Result<()> {
        let _guard = self.lock_write();
        for cf in families() {
            let Some(handle) = cf_handle_if_present(&self.db, cf)? else {
                continue;
            };
            self.db.flush_cf(handle).wrap_err("flush column family")?;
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
    #[cfg(any(test, feature = "bench"))]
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
            let Some(handle) = cf_handle_if_present(&self.db, cf)? else {
                continue;
            };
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
        {
            let authoritative = self.has_chunk_intervals_authority()?;
            match self.db.cf_handle(Cf::ChunkIntervals.name()) {
                None if authoritative => {
                    findings.push(format!(
                        "chunk-interval authority bit is set but {} column family is missing",
                        Cf::ChunkIntervals.name()
                    ));
                }
                None => {}
                Some(handle) => {
                    let mut prev_end: Option<u32> = None;
                    let mut any_row = false;
                    for item in
                        snap.iterator_cf_opt(handle, full_scan_options(), IteratorMode::Start)
                    {
                        let (key, value) = item.wrap_err("scan chunk intervals")?;
                        any_row = true;
                        match records::decode_chunk_interval_row(&key, &value) {
                            Ok(row) => {
                                if let Err(err) =
                                    records::check_chunk_interval_order(&mut prev_end, row)
                                {
                                    findings.push(err.to_string());
                                }
                            }
                            Err(err) => {
                                findings.push(format!("invalid chunk interval: {err}"));
                            }
                        }
                    }
                    if !authoritative && any_row {
                        findings.push(format!(
                            "{} column family holds rows while chunk-interval authority bit is unset",
                            Cf::ChunkIntervals.name()
                        ));
                    }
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
        let Some(handle) = cf_handle_if_present(&self.db, cf)? else {
            return Ok(0);
        };
        let snap = self.db.snapshot();
        let mut iter = snap.raw_iterator_cf_opt(handle, full_scan_options());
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
        let meta_handle = cf_handle(&self.db, Cf::Metadata)?;
        let ci_handle = cf_handle(&self.db, Cf::ChunkIntervals)?;
        let mut batch = WriteBatch::new();
        batch.delete_range_cf(ci_handle, Vec::<u8>::new(), full_cf_end(Cf::ChunkIntervals));
        batch.put_cf(
            meta_handle,
            encode_key(MetadataKey::FeatureFlags),
            encoded_flags,
        );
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
        Ok(self
            .read_raw_metadata(MetadataKey::SubmoduleResetInProgress)?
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
        refuse_incomplete_directory(path)?;
        check_schema_marker(path)?;
        if !path.join("CURRENT").is_file() {
            return Ok(ReadOnlyChunkLabels::LegacyNotMigrated);
        }
        let db = open_db_read_only(path)?;
        refuse_present_schema_row(&db)?;
        let flags = read_feature_flags(&db)?;
        if let Some(flags) = flags.as_ref() {
            refuse_unknown_feature_bits(path, flags, false)?;
        }
        let authoritative = check_chunk_intervals_authority_invariant(&db, path, flags.as_ref())?;
        if !authoritative {
            return Ok(ReadOnlyChunkLabels::LegacyNotMigrated);
        }
        let handle = db.cf_handle(Cf::ChunkIntervals.name()).ok_or_else(|| {
            eyre::eyre!(
                "submodule index {} is missing column family {}",
                path.display(),
                Cf::ChunkIntervals.name()
            )
        })?;
        let mut iter = db.raw_iterator_cf_opt(&handle, full_scan_options());
        iter.seek_to_first();
        let mut has_labels = false;
        let mut prev_end: Option<u32> = None;
        while let Some(key) = iter.key() {
            let value = iter.value().unwrap_or(&[]);
            let row = records::decode_chunk_interval_row(key, value)?;
            records::check_chunk_interval_order(&mut prev_end, row)?;
            if row.chunk_type != ChunkIntervalType::Uninitialized {
                has_labels = true;
            }
            iter.next();
        }
        iter.status().wrap_err("scan chunk intervals read-only")?;
        Ok(ReadOnlyChunkLabels::Migrated { has_labels })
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
        check_injected_synced_write_failure(&self.group, &self.submodule)?;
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

#[cfg(any(test, feature = "test-utils"))]
fn check_injected_synced_write_failure(group: &GroupCommit, submodule: &str) -> eyre::Result<()> {
    if group.take_fail_next_synced_write() {
        return Err(note_wal_sync_failure(
            group,
            submodule,
            eyre::eyre!("injected submodule index synced write failure for {submodule}"),
        ));
    }
    Ok(())
}

#[cfg(not(any(test, feature = "test-utils")))]
fn check_injected_synced_write_failure(_group: &GroupCommit, _submodule: &str) -> eyre::Result<()> {
    Ok(())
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

#[expect(clippy::too_many_arguments, reason = "internal RocksDB open helper")]
fn open_db(
    path: &Path,
    tuning: &RocksTuning,
    collect_stats: bool,
    preload_tables: bool,
    resources: Option<&RocksResources>,
    create_if_missing: bool,
    create_missing_cfs: bool,
    present_retired: &[Cf],
    extra_families: &[String],
) -> eyre::Result<(DB, Option<Arc<Options>>)> {
    let cache = open_cache(tuning, resources);
    let mut db_opts = Options::default();
    // Missing families are created for a new directory or when adding an
    // additive RocksDB v1 family (`ChunkIntervals`) to a pre-upgrade `5.0.2`
    // directory. Every required existing family was already verified by
    // `existing_families`.
    db_opts.create_if_missing(create_if_missing);
    db_opts.create_missing_column_families(create_missing_cfs);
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

    let families = user_column_families(&cache, tuning, present_retired, extra_families);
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
    present_retired: &[Cf],
    extra_families: &[String],
) -> Vec<rocksdb::ColumnFamilyDescriptor> {
    let mut families: Vec<_> = Cf::LIVE
        .into_iter()
        .chain(present_retired.iter().copied())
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

/// Families on an existing database: returns `(present_retired, unknown, create_missing_cfs)`.
///
/// `CURRENT` means the directory is not new. Every required RocksDB v1 family
/// (`Cf::REQUIRED_EXISTING`) must already be there; creating a missing one
/// would hide lost rows. `Cf::ChunkIntervals` is additive and created on first
/// writable open if absent (`create_missing_cfs = true`). Retired families
/// (`PendingBodyMigrations`, `ChunkOffsetsByContentHash`) are opened lazily
/// only when already present on disk. Families that are not in this binary are
/// returned in `unknown` so open can pass them to RocksDB.
fn existing_families(path: &Path) -> eyre::Result<(Vec<Cf>, Vec<String>, bool)> {
    if !path.join("CURRENT").is_file() {
        return Ok((Vec::new(), Vec::new(), false));
    }
    let names = DB::list_cf(&Options::default(), path).wrap_err("list column families")?;
    let mut missing = Vec::new();
    for cf in Cf::REQUIRED_EXISTING {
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
    let create_missing_cfs = !names.iter().any(|found| found == Cf::ChunkIntervals.name());
    let present_retired: Vec<Cf> = Cf::RETIRED
        .into_iter()
        .filter(|cf| names.iter().any(|found| found == cf.name()))
        .collect();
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
    Ok((present_retired, unknown, create_missing_cfs))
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
/// (`Cf::ChunkIntervals`) and RocksDB is the sole authority for chunk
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

/// Enforce consistency between `ROCKS_V1_INCOMPAT_CHUNK_INTERVALS` and the
/// `ChunkIntervals` column family on an existing database.
///
/// - When the authority bit is set, `ChunkIntervals` MUST already exist on disk
///   (even if empty) so we never silently recreate it empty or treat a missing
///   authoritative family as unlabelled.
/// - When the authority bit is unset, `ChunkIntervals` may be absent or empty,
///   but MUST NOT hold rows.
fn check_chunk_intervals_authority_invariant(
    db: &DB,
    path: &Path,
    flags: Option<&FeatureBits>,
) -> eyre::Result<bool> {
    let authoritative =
        flags.is_some_and(|f| (f.incompat & ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) != 0);
    let ci_handle = db.cf_handle(Cf::ChunkIntervals.name());
    if authoritative {
        if ci_handle.is_none() {
            eyre::bail!(
                "submodule index {} has chunk-interval authority bit set (ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) but is missing column family {}. Refusing to open or recreate it empty.",
                path.display(),
                Cf::ChunkIntervals.name()
            );
        }
        return Ok(true);
    }
    if let Some(handle) = ci_handle {
        let mut iter = db.raw_iterator_cf_opt(&handle, full_scan_options());
        iter.seek_to_first();
        let has_rows = iter.key().is_some();
        iter.status()
            .wrap_err("scan ChunkIntervals for authority invariant")?;
        if has_rows {
            eyre::bail!(
                "submodule index {} has populated column family {} while chunk-interval authority bit (ROCKS_V1_INCOMPAT_CHUNK_INTERVALS) is unset. Refusing to open.",
                path.display(),
                Cf::ChunkIntervals.name()
            );
        }
    }
    Ok(false)
}

/// Refuse flags or a schema row this binary must not rewrite, before `DB::open`.
///
/// No `CURRENT` means a new directory: there is no log to flush. A present
/// row is checked with writable rules (`ro_compat` refuses). An absent
/// `DBSchemaVersion` row is only permitted when no live data rows exist.
fn refuse_unwritable_recovery(path: &Path) -> eyre::Result<()> {
    if !path.join("CURRENT").is_file() {
        return Ok(());
    }
    let db = open_db_read_only(path)?;
    let flags = read_feature_flags(&db)?;
    if let Some(flags) = flags.as_ref() {
        refuse_unknown_feature_bits(path, flags, true)?;
    }
    check_chunk_intervals_authority_invariant(&db, path, flags.as_ref())?;
    refuse_present_schema_row(&db)?;
    // Refuse data rows keyed by the data root — or live data with unknown
    // schema provenance (missing DBSchemaVersion) — before the writable open
    // flushes recovery, so the refused directory keeps its files untouched.
    match read_schema_row(&db)?.as_deref() {
        Some(row) if row == SUBMODULE_SCHEMA_ROCKS_V1.as_bytes() && rocks_has_data_rows(&db)? => {
            eyre::bail!("{}", super::tables::data_root_keyed_index(path));
        }
        None if rocks_has_data_rows(&db)? => {
            eyre::bail!(
                "submodule index {} is missing DBSchemaVersion metadata but contains live data rows; refusing to stamp current schema over unknown provenance. Reset this storage module.",
                path.display()
            );
        }
        _ => {}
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

fn put_metadata_synced(
    db: &DB,
    key: MetadataKey,
    value: &[u8],
    action: &'static str,
) -> eyre::Result<()> {
    let handle = cf_handle(db, Cf::Metadata)?;
    let mut batch = WriteBatch::new();
    batch.put_cf(&handle, encode_key(key), value);
    db.write_opt(batch, &write_opts(true, false))
        .wrap_err(action)
}

/// The current row and the data-root keyed row are read. A writable open
/// upgrades or refuses the data-root keyed row after recovery.
fn refuse_present_schema_row(db: &DB) -> eyre::Result<()> {
    match read_schema_row(db)? {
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
        None if writable => put_metadata_synced(
            db,
            MetadataKey::FeatureFlags,
            &[0_u8; FEATURE_FLAGS_LEN],
            "write feature flags",
        ),
        None => Ok(()),
    }
}

fn ensure_schema_row(db: &DB, path: &Path) -> eyre::Result<()> {
    upgrade_data_root_keyed_row(db, path)?;
    write_schema_row(db, path)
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
    put_metadata_synced(
        db,
        MetadataKey::DBSchemaVersion,
        SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes(),
        "write schema row",
    )?;
    tracing::info!(
        path = %path.display(),
        "submodule index had no data rows; schema row upgraded to data commitment keys"
    );
    Ok(())
}

/// `true` when any live data family holds a placement (`Cf::Interval`), a
/// data-commitment row (`Cf::DataRoots`), or an offset row with a data proof
/// (`Cf::OffsetMeta`).
///
/// Checksum-only offset rows (packed entropy) and retired bookkeeping families
/// (`Cf::Pending`, `Cf::Content`) do not count as live data.
fn rocks_has_data_rows(db: &DB) -> eyre::Result<bool> {
    for cf in [Cf::Interval, Cf::DataRoots] {
        let Some(handle) = cf_handle_if_present(db, cf)? else {
            continue;
        };
        let mut iter = db.raw_iterator_cf_opt(handle, full_scan_options());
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

fn write_schema_row(db: &DB, path: &Path) -> eyre::Result<()> {
    let expected = SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes();
    match read_schema_row(db)? {
        Some(found) if found == expected => Ok(()),
        Some(found) => eyre::bail!(
            "{}",
            unrecognised_rocks_layout(&String::from_utf8_lossy(&found))
        ),
        None => {
            if rocks_has_data_rows(db)? {
                eyre::bail!(
                    "submodule index {} is missing DBSchemaVersion metadata but contains live data rows; refusing to stamp current schema over unknown provenance. Reset this storage module.",
                    path.display()
                );
            }
            put_metadata_synced(
                db,
                MetadataKey::DBSchemaVersion,
                expected,
                "write schema row",
            )
        }
    }
}

/// Clear any stale pre-upgrade rows left in retired column families
/// (`PendingBodyMigrations`, `ChunkOffsetsByContentHash`) on a writable open.
///
/// No-op when all retired families are absent or already empty so steady-state
/// opens do zero writes. Read-only opens never call this.
fn clear_retired_families(db: &DB, path: &Path) -> eyre::Result<()> {
    let mut batch = WriteBatch::new();
    let mut cleared = Vec::new();
    for cf in Cf::RETIRED {
        let Some(handle) = cf_handle_if_present(db, cf)? else {
            continue;
        };
        let mut iter = db.raw_iterator_cf_opt(handle, full_scan_options());
        iter.seek_to_last();
        let last = iter.key().map(ToOwned::to_owned);
        iter.status()
            .wrap_err_with(|| format!("scan retired {} column family", cf.name()))?;
        let Some(mut last_key) = last else {
            continue;
        };
        // Bytewise comparator sorts `last_key || 0x00` strictly after `last_key`,
        // so `[b"", end)` covers every existing key regardless of key width.
        last_key.push(0);
        batch.delete_range_cf(handle, Vec::<u8>::new(), last_key);
        cleared.push(cf.name());
    }
    if cleared.is_empty() {
        return Ok(());
    }
    db.write_opt(batch, &write_opts(true, false))
        .wrap_err("clear retired column families")?;
    tracing::info!(
        path = %path.display(),
        families = %cleared.join(","),
        "cleared stale pre-upgrade rows from retired column families"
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

fn cf_handle_if_present(db: &DB, cf: Cf) -> eyre::Result<Option<&rocksdb::ColumnFamily>> {
    if let Some(handle) = db.cf_handle(cf.name()) {
        Ok(Some(handle))
    } else if cf.is_retired() {
        Ok(None)
    } else {
        Err(eyre::eyre!("missing column family {}", cf.name()))
    }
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
        Cf::OffsetMeta | Cf::Pending | Cf::Interval | Cf::ChunkIntervals => {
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
/// Returns `false` for absent retired families.
fn cf_has_key(db: &DB, snap: &rocksdb::Snapshot<'_>, cf: Cf) -> eyre::Result<bool> {
    let Some(handle) = cf_handle_if_present(db, cf)? else {
        return Ok(false);
    };
    let mut iter = snap.raw_iterator_cf_opt(handle, full_scan_options());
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
    /// Inclusive offset spans removed with `DeleteRange` at commit.
    ///
    /// Only offset-keyed families use this. A put stored after the span is
    /// recorded stays in `maps` and is applied after the tombstone.
    deleted_ranges: [Vec<(u32, u32)>; CF_COUNT],
}

impl Overlay {
    fn hides_db_key(&self, cf: Cf, key: &[u8]) -> bool {
        self.cleared[cf.index()] || offset_key_in_ranges(&self.deleted_ranges[cf.index()], key)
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
            let Some(handle) = cf_handle_if_present(self.db, cf)? else {
                continue;
            };
            // One range tombstone covers the family. A point delete per key
            // would read every value, including blobs, into this batch.
            // Dropping the family is not one batch: a crash can leave it missing.
            if self.overlay.cleared[cf.index()] {
                if cf_has_key(self.db, self.snap, cf)? {
                    // Empty begin sorts before every key. `from` and `to` share one type.
                    batch.delete_range_cf(handle, Vec::<u8>::new(), full_cf_end(cf));
                }
            } else {
                for &(start, end) in &self.overlay.deleted_ranges[cf.index()] {
                    batch.delete_range_cf(
                        handle,
                        encode_key(PartitionChunkOffset(start)),
                        exclusive_end_key(PartitionChunkOffset(end)),
                    );
                }
            }
            for (key, value) in &self.overlay.maps[cf.index()] {
                match value {
                    Some(value) => batch.put_cf(handle, key, value),
                    None => batch.delete_cf(handle, key),
                }
            }
        }
        if batch.is_empty() {
            if sync && !disable_wal && group.dirty_generation().is_some() {
                check_injected_synced_write_failure(group, submodule)?;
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
        if sync && !disable_wal {
            check_injected_synced_write_failure(group, submodule)?;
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

#[cfg(any(test, feature = "test-utils"))]
thread_local! {
    /// Data-root index values read on this thread. A malformed key does not
    /// count. A parallel test does not add to it.
    static DATA_ROOT_ROWS_READ: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-utils"))]
pub fn take_data_root_rows_read() -> u64 {
    DATA_ROOT_ROWS_READ.with(|cell| cell.replace(0))
}

#[cfg(any(test, feature = "test-utils"))]
fn note_data_root_row_read() {
    DATA_ROOT_ROWS_READ.with(|cell| cell.set(cell.get().saturating_add(1)));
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
        let db =
            self.snap
                .iterator_cf_opt(&handle, opts, mode)
                .filter_map(move |item| match item {
                    Ok((key, _)) if offset_key_in_ranges(&hidden, &key) => None,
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
        let index = Cf::ChunkIntervals.index();
        let cleared = self.overlay.is_some_and(|o| o.cleared[index]);
        if let Some(overlay) = self.overlay {
            for (key, value) in &overlay.maps[index] {
                let Some(bytes) = value else {
                    continue;
                };
                let row = records::decode_chunk_interval_row(key, bytes)?;
                if row_touches_spans(spans, row.start.0, row.end.0) {
                    rows.insert(row.start.0, row);
                }
            }
            if cleared {
                let ordered: Vec<ChunkIntervalRow> = rows.into_values().collect();
                let mut prev_end = None;
                for row in &ordered {
                    records::check_chunk_interval_order(&mut prev_end, *row)?;
                }
                return Ok(ordered);
            }
        }
        let handle = cf_handle(self.db, Cf::ChunkIntervals)?;
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        let mut iter = self.snap.raw_iterator_cf_opt(handle, opts);
        for &(start, end) in spans {
            let seek_key = records::chunk_interval_key(start.saturating_sub(1));
            let right = end.saturating_add(1);
            iter.seek_for_prev(seek_key);
            if iter.key().is_none() {
                iter.status().wrap_err("scan chunk intervals")?;
                iter.seek_to_first();
            }
            while let Some(key) = iter.key() {
                let row_start = records::decode_chunk_interval_key(key)?;
                if row_start > right {
                    break;
                }
                if !self
                    .overlay
                    .is_some_and(|o| o.hides_snapshot_key(Cf::ChunkIntervals, key))
                {
                    let row = records::decode_chunk_interval_row(key, iter.value().unwrap_or(&[]))?;
                    if row.end.0.saturating_add(1) >= start {
                        rows.insert(row.start.0, row);
                    }
                }
                if row_start >= right {
                    break;
                }
                iter.next();
            }
            iter.status().wrap_err("scan chunk intervals")?;
        }
        let ordered: Vec<ChunkIntervalRow> = rows.into_values().collect();
        let mut prev_end = None;
        for row in &ordered {
            records::check_chunk_interval_order(&mut prev_end, *row)?;
        }
        Ok(ordered)
    }

    fn seek_chunk_interval_in_snap(
        &self,
        seek_key: &[u8; records::CHUNK_INTERVAL_KEY_LEN],
        overlay: Option<&Overlay>,
    ) -> eyre::Result<Option<ChunkIntervalRow>> {
        let handle = cf_handle(self.db, Cf::ChunkIntervals)?;
        let mut opts = ReadOptions::default();
        opts.set_total_order_seek(true);
        let mut iter = self.snap.raw_iterator_cf_opt(handle, opts);
        iter.seek_for_prev(seek_key);
        while let Some(key) = iter.key() {
            if overlay.is_some_and(|o| o.hides_snapshot_key(Cf::ChunkIntervals, key)) {
                iter.prev();
                continue;
            }
            let row = records::decode_chunk_interval_row(key, iter.value().unwrap_or(&[]))?;
            iter.status().wrap_err("seek chunk interval")?;
            return Ok(Some(row));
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
            #[cfg(any(test, feature = "test-utils"))]
            note_data_root_row_read();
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
        let mut cursor = self.cursor(Cf::ChunkIntervals, None)?;
        let mut rows = Vec::new();
        let mut prev_end: Option<u32> = None;
        while let Some((key, value)) = cursor.next_kv()? {
            let row = records::decode_chunk_interval_row(&key, &value)?;
            records::check_chunk_interval_order(&mut prev_end, row)?;
            rows.push(row);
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
            let index = Cf::ChunkIntervals.index();
            let cleared = overlay.cleared[index];
            let mut db_row = if cleared {
                None
            } else {
                self.seek_chunk_interval_in_snap(&seek_key, Some(overlay))?
            };
            let end_bound = std::ops::Bound::Included(seek_key.as_slice());
            for (key, value) in overlay.maps[index]
                .range::<[u8], _>((std::ops::Bound::Unbounded, end_bound))
                .rev()
            {
                let Some(bytes) = value else {
                    continue;
                };
                let row = records::decode_chunk_interval_row(key, bytes)?;
                if db_row.is_none_or(|db| row.start >= db.start) {
                    db_row = Some(row);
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
    /// `Cf::ChunkIntervals` are read and rewritten.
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
            self.delete(Cf::ChunkIntervals, &records::chunk_interval_key(start));
        }
        for row in put {
            self.put_bytes(
                Cf::ChunkIntervals,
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
        self.overlay.cleared[Cf::ChunkIntervals.index()] = true;
        self.overlay.maps[Cf::ChunkIntervals.index()].clear();
        for row in coalesced {
            self.put_bytes(
                Cf::ChunkIntervals,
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
    use irys_types::{DataCommitment, DataRoot, H256, RelativeChunkOffset};
    use rstest::rstest;

    /// Metadata key 6: three little-endian u64 bitsets (compat, ro_compat, incompat).
    const FEATURE_FLAGS_KEY: [u8; 4] = 6_u32.to_le_bytes();

    fn off(n: u32) -> PartitionChunkOffset {
        PartitionChunkOffset(n)
    }

    fn temp_dir(prefix: &str) -> irys_testing_utils::utils::tempfile::TempDir {
        TempDirBuilder::new().prefix(prefix).build()
    }

    fn open(p: impl AsRef<Path>) -> eyre::Result<RocksSubmoduleStore> {
        RocksSubmoduleStore::open(p)
    }

    fn open_with(p: impl AsRef<Path>, t: RocksTuning) -> eyre::Result<RocksSubmoduleStore> {
        RocksSubmoduleStore::open_with(p, t)
    }

    fn open_tmp(
        prefix: &str,
    ) -> eyre::Result<(
        irys_testing_utils::utils::tempfile::TempDir,
        PathBuf,
        RocksSubmoduleStore,
    )> {
        let dir = temp_dir(prefix);
        let path = dir.path().join("index");
        let store = open(&path)?;
        Ok((dir, path, store))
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

    fn assert_err(err: &eyre::Report, needles: &[&str]) {
        let text = format!("{err:#}");
        for n in needles {
            assert!(text.contains(n), "missing {n:?} in: {text}");
        }
    }

    fn assert_open_err(path: &Path, needles: &[&str]) {
        assert_err(&open(path).unwrap_err(), needles);
    }

    fn assert_live_refused(path: &Path) {
        let text = format!("{:#}", open(path).unwrap_err());
        assert!(text.contains("already open in this process"), "{text}");
        assert!(
            !text.contains("Corruption") && !text.contains("No such file"),
            "{text}"
        );
    }

    fn flag_bytes(compat: u64, ro_compat: u64, incompat: u64) -> [u8; FEATURE_FLAGS_LEN] {
        encode_feature_flags(&FeatureBits {
            compat,
            ro_compat,
            incompat,
        })
    }

    /// Writable reopen has to keep each known prefix extractor.
    fn reopen_opts(name: &str) -> Options {
        let mut opts = Options::default();
        if matches!(name, "DataRootPlacements" | "ChunkOffsetsByContentHash") {
            opts.set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(32));
        }
        opts
    }

    fn reopen_for_edit(path: &Path) -> eyre::Result<DB> {
        let mut db_opts = Options::default();
        db_opts.create_if_missing(false);
        db_opts.create_missing_column_families(false);
        let fams = DB::list_cf(&Options::default(), path)?
            .into_iter()
            .map(|n| rocksdb::ColumnFamilyDescriptor::new(n.clone(), reopen_opts(&n)));
        DB::open_cf_descriptors(&db_opts, path, fams).wrap_err("reopen rocksdb for edit")
    }

    fn ro_get(path: &Path, family: &str, key: &[u8]) -> eyre::Result<Option<Vec<u8>>> {
        let db = open_db_read_only(path)?;
        let h = db
            .cf_handle(family)
            .ok_or_else(|| eyre::eyre!("missing {family}"))?;
        Ok(db.get_cf(&h, key)?)
    }

    fn edit_meta(path: &Path, key: &[u8], val: Option<&[u8]>) -> eyre::Result<()> {
        let db = reopen_for_edit(path)?;
        let h = cf_handle(&db, Cf::Metadata)?;
        match val {
            Some(v) => db.put_cf(&h, key, v)?,
            None => db.delete_cf(&h, key)?,
        }
        Ok(())
    }

    fn recovery_snapshot(path: &Path) -> eyre::Result<Vec<(String, Vec<u8>)>> {
        let mut rows = Vec::new();
        for e in fs::read_dir(path)? {
            let e = e?;
            let n = e.file_name().to_string_lossy().into_owned();
            if n == "CURRENT"
                || n.starts_with("MANIFEST-")
                || n.ends_with(".sst")
                || n.ends_with(".log")
            {
                rows.push((n, fs::read(e.path())?));
            }
        }
        rows.sort();
        Ok(rows)
    }

    fn stored_proof(byte: u8) -> Vec<u8> {
        let mut p = vec![0_u8; 64];
        p[..32].fill(byte);
        p
    }

    fn hashes_for(byte: u8) -> ChunkPathHashes {
        ChunkPathHashes {
            data_path_hash: None,
            tx_path_hash: Some(H256::repeat_byte(byte.wrapping_add(1))),
        }
    }

    fn ci_row(s: u32, e: u32, chunk_type: ChunkIntervalType) -> ChunkIntervalRow {
        ChunkIntervalRow {
            start: off(s),
            end: off(e),
            chunk_type,
        }
    }

    fn dir_names(path: &Path) -> eyre::Result<Vec<String>> {
        let mut names: Vec<_> = fs::read_dir(path)?
            .map(|e| Ok::<_, eyre::Report>(e?.file_name().to_string_lossy().into_owned()))
            .collect::<eyre::Result<_>>()?;
        names.sort();
        Ok(names)
    }

    fn table_section<'a>(opts: &'a str, cf: &str) -> Option<&'a str> {
        let hdr = format!("[TableOptions/BlockBasedTable \"{cf}\"]");
        let rest = &opts[opts.find(&hdr)? + hdr.len()..];
        Some(rest.find("\n[").map_or(rest, |e| &rest[..e]))
    }

    fn has_bloom(opts: &str, cf: &str) -> bool {
        table_section(opts, cf).is_some_and(|s| s.contains("filter_policy=bloomfilter"))
    }

    fn table_opt(opts: &str, cf: &str, key: &str) -> Option<String> {
        let prefix = format!("{key}=");
        table_section(opts, cf)?
            .lines()
            .find_map(|l| l.trim().strip_prefix(&prefix).map(String::from))
    }

    fn assert_tokens(text: &str, tokens: &str) {
        for tok in tokens.split_whitespace() {
            assert!(text.contains(tok), "missing {tok:?} in {text}");
        }
    }

    fn assert_cf_kvs(opts: &str, cf: &str, kvs: &str) {
        for kv in kvs.split_whitespace() {
            let (k, v) = kv.split_once('=').expect("k=v");
            assert_eq!(
                cf_options_value(opts, cf, k).as_deref(),
                Some(v),
                "{cf}.{k}"
            );
        }
    }

    fn large_path(offset: u32) -> Vec<u8> {
        let mut b = vec![0_u8; BLOB_MIN_BYTES as usize];
        b[..4].copy_from_slice(&offset.to_le_bytes());
        for (i, x) in b.iter_mut().enumerate().skip(4) {
            *x = (i as u8).wrapping_add(offset as u8);
        }
        b
    }

    impl RocksSubmoduleStore {
        fn proof(&self, o: u32) -> eyre::Result<Option<ChunkDataPath>> {
            self.view(|tx| tx.get_data_path_by_offset(off(o)))
        }
        fn meta(&self, o: u32) -> eyre::Result<Option<OffsetMeta>> {
            self.view(|tx| tx.get_offset_meta(off(o)))
        }
        fn placed(&self, o: u32) -> eyre::Result<Option<Placement>> {
            self.view(|tx| tx.placement_at(off(o)))
        }
        fn hashes(&self, o: u32) -> eyre::Result<Option<ChunkPathHashes>> {
            self.view(|tx| tx.get_path_hashes_by_offset(off(o)))
        }
        fn placements_of(&self, c: DataCommitment) -> eyre::Result<Vec<Placement>> {
            self.view(|tx| tx.placements_for_data_commitment(c))
        }
        fn crc_missing(&self, s: u32, e: u32) -> eyre::Result<bool> {
            self.view(|tx| tx.offset_crc_missing(off(s), off(e)))
        }
        fn raw_meta(&self, k: MetadataKey) -> eyre::Result<Option<Vec<u8>>> {
            self.read_raw_metadata(k)
        }
        fn prop(&self, name: impl rocksdb::CStrLike) -> eyre::Result<u64> {
            property_u64(&self.db, name)
        }
        fn put_offset(&self, o: u32, byte: u8) -> eyre::Result<()> {
            let h = hashes_for(byte);
            let r = h.tx_path_hash.unwrap();
            self.update(|tx| {
                tx.add_tx_leaf_binding(r, &test_binding(r, r, 1), &Geometry::TESTING)?;
                tx.set_path_hashes_by_offset(off(o), h)
            })
        }
        fn put_crcs(&self, offsets: &[u32]) -> eyre::Result<()> {
            self.update(|tx| {
                let rows = offsets
                    .iter()
                    .map(|&o| PackedOffsetRow {
                        offset: off(o),
                        crc: Some(o),
                        proof: None,
                    })
                    .collect();
                tx.write_packed_offset_rows(rows)?;
                Ok(())
            })
        }
        fn put_raw(&self, cf: Cf, key: &[u8], val: &[u8], flush: bool) -> eyre::Result<()> {
            let h = cf_handle(&self.db, cf)?;
            self.db.put_cf(&h, key, val)?;
            if flush {
                self.db.flush_cf(&h)?;
            }
            Ok(())
        }
        fn assert_clean(&self) -> eyre::Result<()> {
            let f = self.audit_index()?;
            assert!(f.is_empty(), "{f:?}");
            assert_eq!(self.cf_key_count(Cf::Content)?, 0);
            Ok(())
        }
        fn assert_empty_data(&self) -> eyre::Result<()> {
            for cf in families().filter(|cf| !matches!(cf, Cf::Metadata)) {
                assert_eq!(self.cf_key_count(cf)?, 0, "{}", cf.name());
            }
            Ok(())
        }
        fn assert_schema_row(&self) -> eyre::Result<()> {
            assert_eq!(
                self.raw_meta(MetadataKey::DBSchemaVersion)?.as_deref(),
                Some(SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes())
            );
            Ok(())
        }
        fn bind_err(&self, part: Option<H256>, rec: &PackingRecord, needles: &[&str]) {
            assert_err(&self.bind_packing_identity(part, rec).unwrap_err(), needles);
        }
        #[expect(clippy::too_many_arguments, reason = "compact test helper")]
        fn place(
            &self,
            s: u32,
            e: u32,
            root: H256,
            ledger: u32,
            h: u64,
            tx_i: u32,
            data: &[u32],
        ) -> eyre::Result<()> {
            let ph = H256::repeat_byte(root.0[0]);
            let sz = u64::from(e - s + 1) * 32;
            let b = test_binding(root, ph, sz);
            let c = b.data_commitment(&Geometry::TESTING);
            self.update(|tx| {
                tx.note_placement_origin(ledger, h, tx_i)?;
                tx.add_tx_leaf_binding(ph, &b, &Geometry::TESTING)?;
                tx.add_tx_path_hash_to_offset_range(off(s), off(e), Some(ph))?;
                tx.add_data_root_info(
                    c,
                    &DataRootInfo {
                        start_offset: RelativeChunkOffset(s as i32),
                        data_size: sz,
                        data_root: DataRoot(root),
                    },
                )?;
                for &o in data {
                    tx.add_full_data_path(off(o), stored_proof(o as u8))?;
                }
                Ok(())
            })
        }
        fn seed_subspans(&self) -> eyre::Result<(u32, u32)> {
            let lim = DELETE_SUBRANGE_OFFSETS;
            let (end, nbr) = (3 * lim - 1, 3 * lim);
            self.place(
                0,
                nbr,
                H256::repeat_byte(4),
                0,
                1,
                0,
                &[0, lim, 2 * lim, nbr],
            )?;
            Ok((end, nbr))
        }
        fn subspan_proofs(&self) -> eyre::Result<Vec<u32>> {
            let lim = DELETE_SUBRANGE_OFFSETS;
            let mut out = Vec::new();
            for o in [0, lim, 2 * lim, 3 * lim] {
                if self.proof(o)?.is_some() {
                    out.push(o);
                }
            }
            Ok(out)
        }
    }

    fn write_test_placement(
        tx: &mut RocksWrite<'_>,
        s: u32,
        root: H256,
        c: DataCommitment,
        ph: H256,
        h: u64,
        idx: u32,
    ) -> eyre::Result<()> {
        let b = test_binding(root, ph, 64);
        assert_eq!(b.data_commitment(&Geometry::TESTING), c);
        tx.note_placement_origin(0, h, idx)?;
        tx.add_tx_leaf_binding(ph, &b, &Geometry::TESTING)?;
        tx.add_tx_path_hash_to_offset_range(off(s), off(s + 1), Some(ph))?;
        tx.add_data_root_info(
            c,
            &DataRootInfo {
                start_offset: RelativeChunkOffset(s as i32),
                data_size: 64,
                data_root: DataRoot(root),
            },
        )?;
        tx.add_full_data_path(off(s), stored_proof(s as u8))
    }

    /// Keeps the next opens in this thread from scheduling compaction so tests
    /// can inspect legacy blob files before forcing bottommost compaction.
    struct HoldAutoCompaction;
    impl HoldAutoCompaction {
        fn enter() -> Self {
            OPEN_DISABLE_AUTO_COMPACTION.with(|f| f.set(true));
            Self
        }
    }
    impl Drop for HoldAutoCompaction {
        fn drop(&mut self) {
            OPEN_DISABLE_AUTO_COMPACTION.with(|f| f.set(false));
        }
    }

    #[test]
    fn deleted_ranges_merge_and_search_logarithmically() {
        let mut ranges = Vec::new();
        for (s, e) in [(0, 1), (3, 4), (2, 2)] {
            insert_deleted_range(&mut ranges, s, e);
        }
        assert_eq!(ranges, vec![(0, 4)]);
        insert_deleted_range(&mut ranges, 8, 8);
        insert_deleted_range(&mut ranges, 6, 6);
        assert_eq!(ranges, vec![(0, 4), (6, 6), (8, 8)]);
        assert!(offset_key_in_ranges(&ranges, &encode_key(off(6))));
        assert!(!offset_key_in_ranges(&ranges, &encode_key(off(5))));
        assert!(!offset_key_in_ranges(&ranges, &encode_key(off(7))));
        assert!(!offset_key_in_ranges(&ranges, b"not-an-offset"));

        let n = 100_000_u32;
        let big: Vec<(u32, u32)> = (0..n).map(|i| (i, i)).collect();
        let last = encode_key(off(n - 1));
        let started = Instant::now();
        let mut hits = 0_usize;
        for probe in 0..n {
            if offset_key_in_ranges(&big, &last) {
                hits += 1;
            }
            if probe == 499 && started.elapsed() > Duration::from_millis(250) {
                panic!(
                    "membership still linear after 500 probes: {:?}",
                    started.elapsed()
                );
            }
        }
        assert_eq!(hits, n as usize);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    /// One process must not open the same directory twice across clones,
    /// symlinks, renames, `.`, `..`, or missing final components without
    /// claiming the parent. After all handles drop, every path opens cleanly.
    #[test]
    fn live_open_claim_blocks_reopen_clone_rename_and_symlinks() -> eyre::Result<()> {
        let dir = temp_dir("probe_claim_rename");
        let rocks = dir.path().join("rocks");
        fs::create_dir(&rocks)?;
        let store = open(&rocks)?;
        assert_live_refused(&rocks);
        store.disable_auto_compaction()?;
        for o in 0..6 {
            store.put_offset(o, o as u8)?;
            store.flush_memtables()?;
        }

        let same = dir.path().join("same-link");
        std::os::unix::fs::symlink(&rocks, &same)?;
        assert_live_refused(&same);

        let moved = dir.path().join("rocks-moved");
        fs::rename(&rocks, &moved)?;
        let link = dir.path().join("moved-link");
        std::os::unix::fs::symlink(&moved, &link)?;
        let nested = dir.path().join("nested");
        fs::create_dir(&nested)?;
        let via_dotdot = nested.join("..").join("rocks-moved");
        let before = dir_names(&moved)?;

        // Old spelling stays claimed without creating a DB; extra dirs stay openable.
        assert_live_refused(&rocks);
        assert!(!rocks.join("CURRENT").exists());
        let extras: Vec<_> = (0..4)
            .map(|i| open(dir.path().join(format!("extra-{i}"))))
            .collect::<eyre::Result<_>>()?;

        for cand in [&moved, &link, &moved.join("."), &via_dotdot] {
            let s0 = claim_directory_stats();
            assert_live_refused(cand);
            assert_eq!(claim_directory_stats().saturating_sub(s0), 1);
            assert_eq!(dir_names(&moved)?, before);
        }

        let sibling = open(dir.path().join("sibling"))?;
        sibling.put_offset(2, 2)?;
        assert!(sibling.hashes(2)?.is_some());
        drop(sibling);

        // Clone holds path & inode with zero extra stats until every clone drops.
        let s0 = claim_directory_stats();
        let cloned = store.clone();
        assert_eq!(claim_directory_stats(), s0);
        drop(store);
        assert_live_refused(&link);
        drop((cloned, extras));

        let reader = open(&link)?;
        reader.assert_schema_row()?;
        for o in 0..6 {
            assert!(reader.hashes(o)?.is_some());
        }
        drop(reader);

        // Old spelling is free and distinct from the renamed directory.
        let fresh = open(&rocks)?;
        fresh.put_offset(0, 1)?;
        assert!(fresh.hashes(0)?.is_some());
        drop(fresh);
        let again = open(&moved)?;
        for o in 0..6 {
            assert!(again.hashes(o)?.is_some());
        }
        drop(again);

        // Missing final component has no inode: must not claim parent or block siblings.
        let parent = dir.path().join("parent");
        fs::create_dir(&parent)?;
        open(&parent)?.put_offset(3, 3)?;
        let parent_link = dir.path().join("parent-link");
        std::os::unix::fs::symlink(&parent, &parent_link)?;
        let (via_link, via_real) = (parent_link.join("fresh"), parent.join("fresh"));
        let opened = open(&via_link)?;
        opened.put_offset(0, 4)?;
        assert_live_refused(&via_real);
        assert!(open(&parent)?.hashes(3)?.is_some());
        let sib = open(parent.join("sibling"))?;
        sib.put_offset(1, 5)?;
        assert!(sib.hashes(1)?.is_some());
        drop((sib, opened));
        assert!(open(&via_real)?.hashes(0)?.is_some());
        drop(open(&via_link)?);
        assert!(open(&parent_link)?.hashes(3)?.is_some());
        Ok(())
    }

    #[test]
    fn open_refuses_invalid_incomplete_and_close_scratch_layouts() -> eyre::Result<()> {
        // 1. Foreign SCHEMA marker refuses and writes nothing.
        let dir = temp_dir("rocks_foreign");
        let p = dir.path().join("index");
        fs::create_dir_all(&p)?;
        fs::write(p.join(SCHEMA_FILE), "foreign-layout\n")?;
        assert_open_err(
            &p,
            &["unrecognised RocksDB index layout", "RocksDB v1 only"],
        );
        assert!(!p.join("CURRENT").is_file());
        assert_eq!(fs::read_to_string(p.join(SCHEMA_FILE))?, "foreign-layout\n");

        // 2. Incomplete directories: CONVERTING sentinel or stray file.
        let conv = b"irys-submodule-index convert-incomplete\n";
        for (name, bytes) in [("CONVERTING", &conv[..]), ("notes", b"stray")] {
            let d = temp_dir("rocks_inc");
            let p = d.path().join("index");
            fs::create_dir_all(&p)?;
            fs::write(p.join(name), bytes)?;
            assert_open_err(&p, &["incomplete", "SCHEMA"]);
            assert_eq!(fs::read(p.join(name))?, bytes);
            assert_eq!(dir_names(&p)?, vec![name.to_string()]);
        }

        // 3. Crashed first open (CURRENT without SCHEMA or CONVERTING).
        let (_d, p, s) = open_tmp("rocks_crash")?;
        drop(s);
        fs::remove_file(p.join(SCHEMA_FILE))?;
        let err = open(&p).unwrap_err();
        assert_err(&err, &["SCHEMA", "Delete this directory", "no CONVERTING"]);
        assert!(!format!("{err:#}").contains("with --replace-incomplete"));
        assert!(!p.join(SCHEMA_FILE).exists());

        // 4. SCHEMA beside CONVERTING still opens without deleting either file.
        let (_d, p, s) = open_tmp("rocks_schema_conv")?;
        drop(s);
        fs::write(p.join("CONVERTING"), conv)?;
        drop(open(&p)?);
        assert_eq!(fs::read(p.join("CONVERTING"))?, conv);
        assert_eq!(
            fs::read_to_string(p.join(SCHEMA_FILE))?,
            SUBMODULE_SCHEMA_ROCKS_V1
        );

        // 5. SCHEMA without CURRENT refuses; restoring CURRENT recovers flushed row.
        let (_d, p, s) = open_tmp("rocks_no_cur")?;
        s.place(0, 7, H256::repeat_byte(4), 0, 1, 0, &[4])?;
        s.flush_memtables()?;
        drop(s);
        let current = fs::read(p.join("CURRENT"))?;
        let manifest_name = String::from_utf8(current.clone())?.trim().to_owned();
        let manifest = fs::read(p.join(&manifest_name))?;
        for e in fs::read_dir(&p)? {
            let e = e?;
            if e.file_name().to_string_lossy().ends_with(".log") {
                fs::remove_file(e.path())?;
            }
        }
        fs::remove_file(p.join("CURRENT"))?;
        assert_open_err(&p, &["not a new database", "CURRENT", "Restore"]);
        assert!(!p.join("CURRENT").is_file() && fs::read(p.join(&manifest_name))? == manifest);
        fs::write(p.join("CURRENT"), &current)?;
        assert!(open(&p)?.proof(4)?.is_some());

        // 6. Unresolved close-scratch marker (missing & empty rocks/, plus direct parked open).
        for (idx, mk_rocks) in [(1, false), (2, true)] {
            let d = temp_dir("rocks_scratch");
            let rocks_dir = d.path().join("rocks");
            let sname = format!(".rocks.close-scratch.{idx}");
            let parked = d.path().join(&sname);
            if mk_rocks {
                fs::create_dir_all(&rocks_dir)?;
            }
            fs::create_dir_all(&parked)?;
            fs::write(
                d.path().join(".rocks.close-scratch-marker"),
                format!("{sname}\n"),
            )?;
            assert_open_err(&rocks_dir, &["unresolved close scratch", &sname]);
            assert!(!rocks_dir.join("CURRENT").exists() && !rocks_dir.join("SCHEMA").exists());
            if !mk_rocks {
                assert_open_err(&parked, &["close scratch"]);
                assert!(!parked.join("CURRENT").exists() && !parked.join("SCHEMA").exists());
            }
        }

        // 7. Missing known column family is refused and not created empty.
        let all = [
            "default",
            "PlacementIntervals",
            "DataRootPlacements",
            "PendingBodyMigrations",
            "Metadata",
            "ChunkOffsetsByContentHash",
            CHUNK_META_BY_OFFSET_CF,
        ];
        for (missing, with_prefix) in [
            (CHUNK_META_BY_OFFSET_CF, false),
            ("PlacementIntervals", true),
        ] {
            let d = temp_dir("rocks_missing_cf");
            let path = d.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let fams = all.iter().filter(|&&n| n != missing).map(|&n| {
                let o = if with_prefix {
                    reopen_opts(n)
                } else {
                    Options::default()
                };
                rocksdb::ColumnFamilyDescriptor::new(n, o)
            });
            drop(DB::open_cf_descriptors(&db_opts, &path, fams)?);
            fs::write(path.join(SCHEMA_FILE), SUBMODULE_SCHEMA_ROCKS_V1)?;
            let before = DB::list_cf(&Options::default(), &path)?;
            assert_open_err(&path, &[missing, "does not create it empty"]);
            let after = DB::list_cf(&Options::default(), &path)?;
            assert!(before == after && !after.iter().any(|n| n == missing));
        }
        Ok(())
    }

    #[test]
    fn feature_flags_unknown_families_and_wal_only_recovery() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_feature_compat")?;
        drop(store);
        let zeros = vec![0_u8; FEATURE_FLAGS_LEN];
        assert_eq!(
            ro_get(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(zeros.clone())
        );

        // Re-stamps absent flags on writable open; recovers a WAL-only metadata row.
        edit_meta(&path, &FEATURE_FLAGS_KEY, None)?;
        let wal_key = 9_u32.to_le_bytes();
        edit_meta(&path, &wal_key, Some(b"wal-only-row"))?;
        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(ro_get(&path, "Metadata", &FEATURE_FLAGS_KEY)?, Some(zeros));
        assert_eq!(
            ro_get(&path, "Metadata", &wal_key)?,
            Some(b"wal-only-row".to_vec())
        );

        // Unknown compat bit & unprefixed CF open untouched with auto-compaction off.
        let compat = flag_bytes(0b101, 0, 0);
        let family = "FutureIndex";
        {
            let mut db = reopen_for_edit(&path)?;
            db.create_cf(family, &Options::default())?;
            db.put_cf(&cf_handle(&db, Cf::Metadata)?, FEATURE_FLAGS_KEY, compat)?;
            db.put_cf(&db.cf_handle(family).unwrap(), b"k", b"leave-me")?;
        }
        drop(RocksSubmoduleStore::open(&path)?);
        assert_eq!(
            ro_get(&path, "Metadata", &FEATURE_FLAGS_KEY)?,
            Some(compat.to_vec())
        );
        assert_eq!(ro_get(&path, family, b"k")?, Some(b"leave-me".to_vec()));
        assert!(
            DB::list_cf(&Options::default(), &path)?
                .iter()
                .any(|n| n == family)
        );
        let opts = latest_options_text(&path)?;
        assert_cf_kvs(
            &opts,
            family,
            "prefix_extractor=nullptr disable_auto_compactions=true",
        );
        assert_ne!(
            cf_options_value(&opts, "Metadata", "disable_auto_compactions").as_deref(),
            Some("true")
        );

        // Unknown prefixed CF refuses writable open and keeps key readable.
        let prefixed = "FuturePrefixed";
        {
            let mut db = reopen_for_edit(&path)?;
            let mut cf_opts = Options::default();
            cf_opts.set_prefix_extractor(rocksdb::SliceTransform::create_fixed_prefix(8));
            db.create_cf(prefixed, &cf_opts)?;
            db.put_cf(&db.cf_handle(prefixed).unwrap(), b"k", b"leave-me")?;
        }
        assert_open_err(&path, &[prefixed, "prefix extractor"]);
        assert_eq!(ro_get(&path, prefixed, b"k")?, Some(b"leave-me".to_vec()));
        Ok(())
    }

    /// Refused opens for unknown incompat/ro_compat bits or foreign schema rows
    /// must leave WAL, manifest, SSTs, and the stored row byte-identical.
    #[rstest]
    #[case::incompat(FEATURE_FLAGS_KEY, flag_bytes(0, 0, 1 << 3).to_vec(), &["too old", "incompatible feature bits 3 (0x8)"][..])]
    #[case::ro_compat(FEATURE_FLAGS_KEY, flag_bytes(0, 1, 0).to_vec(), &["too old", "read-only compatible feature bits 0 (0x1)"][..])]
    #[case::foreign_schema_row(1_u32.to_le_bytes(), b"irys-submodule-index rocksdb 99\n".to_vec(), &["unrecognised RocksDB index layout"][..])]
    fn refused_open_preserves_wal_and_stored_row(
        #[case] key: [u8; 4],
        #[case] value: Vec<u8>,
        #[case] err_needles: &[&str],
    ) -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_refuse_wal")?;
        drop(store);
        edit_meta(&path, &key, Some(&value))?;
        let before = recovery_snapshot(&path)?;
        assert!(
            before
                .iter()
                .any(|(n, b)| n.ends_with(".log") && !b.is_empty())
        );
        assert_open_err(&path, err_needles);
        assert_eq!(recovery_snapshot(&path)?, before);
        assert_eq!(ro_get(&path, "Metadata", &key)?, Some(value));
        Ok(())
    }

    #[test]
    fn retired_families_audit_and_content_cf_stays_empty() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_retired")?;
        store.place(0, 20, H256::repeat_byte(9), 0, 1, 0, &[])?;
        store.update(|tx| {
            tx.add_full_data_path(off(4), stored_proof(1))?;
            tx.add_full_data_path(off(4), stored_proof(2))?;
            tx.add_full_data_path(off(9), stored_proof(1))
        })?;
        store.assert_clean()?;
        drop(store);

        let store = RocksSubmoduleStore::open(&path)?;
        assert_eq!(store.proof(4)?, Some(stored_proof(2)));
        store.update(|tx| tx.clear_paths_in_inclusive_range(off(9), off(9)))?;
        store.drop_presence_in_ranges(&[(off(4), off(4))])?;
        assert_eq!(store.cf_key_count(Cf::Content)?, 0);
        store.update(|tx| {
            tx.add_full_data_path(off(4), stored_proof(1))?;
            tx.add_full_data_path(off(9), vec![7_u8; 32])
        })?;
        store.clear()?;
        assert_eq!(store.cf_key_count(Cf::Content)?, 0);

        store.place(0, 7, H256::repeat_byte(4), 0, 1, 0, &[1])?;
        assert!(store.audit_index()?.is_empty());
        drop(store);

        // Simulate a legacy 5.0.2 directory that still carries the retired CFs.
        {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(false);
            db_opts.create_missing_column_families(true);
            let fams: Vec<_> = Cf::ALL
                .into_iter()
                .map(|cf| rocksdb::ColumnFamilyDescriptor::new(cf.name(), reopen_opts(cf.name())))
                .chain(std::iter::once(rocksdb::ColumnFamilyDescriptor::new(
                    rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
                    Options::default(),
                )))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &path, fams)?;
            drop(db);
        }
        let store = open(&path)?;
        store.put_raw(Cf::Content, &[1_u8; 36], &[], false)?;
        store.put_raw(Cf::Pending, &encode_key(off(1)), &[0_u8; 88], false)?;
        let f = store.audit_index()?;
        assert!(f.iter().any(|l| l.contains("retired content-hash family")));
        assert!(
            f.iter()
                .any(|l| l.contains("retired pending-body-migration family"))
        );
        Ok(())
    }

    /// W4-F: Stale rows in retired `PendingBodyMigrations` are preserved by
    /// read-only opens and durably cleared by writable opens without harming live data.
    #[test]
    fn retired_pending_family_read_only_preserves_and_writable_open_clears() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_pending_upgrade")?;
        let stale = [
            encode_key(off(0)),
            encode_key(off(42)),
            encode_key(off(u32::MAX)),
        ];
        store.place(0, 7, H256::repeat_byte(7), 0, 1, 0, &[1])?;
        store.update(|tx| tx.replace_chunk_intervals(&[ci_row(0, 7, ChunkIntervalType::Data)]))?;
        drop(store);

        // Simulate a legacy 5.0.2 directory that has `PendingBodyMigrations` on disk.
        {
            let mut db_opts = Options::default();
            db_opts.create_if_missing(false);
            db_opts.create_missing_column_families(true);
            let fams: Vec<_> = Cf::LIVE
                .into_iter()
                .chain(std::iter::once(Cf::Pending))
                .map(|cf| rocksdb::ColumnFamilyDescriptor::new(cf.name(), reopen_opts(cf.name())))
                .chain(std::iter::once(rocksdb::ColumnFamilyDescriptor::new(
                    rocksdb::DEFAULT_COLUMN_FAMILY_NAME,
                    Options::default(),
                )))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &path, fams)?;
            let handle = cf_handle(&db, Cf::Pending)?;
            for (i, k) in stale.iter().enumerate() {
                db.put_cf(handle, k, [i as u8; 88])?;
            }
            db.flush_cf(handle)?;
        }

        let ro_pending = |p: &Path| -> eyre::Result<Vec<Vec<u8>>> {
            let ro = open_db_read_only(p)?;
            let mut it = ro.raw_iterator_cf_opt(&cf_handle(&ro, Cf::Pending)?, full_scan_options());
            it.seek_to_first();
            let mut keys = Vec::new();
            while let Some(k) = it.key() {
                keys.push(k.to_vec());
                it.next();
            }
            it.status()?;
            Ok(keys)
        };

        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&path)?,
            ReadOnlyChunkLabels::Migrated { has_labels: true }
        );
        assert_eq!(ro_pending(&path)?, stale);

        {
            let store = RocksSubmoduleStore::open(&path)?;
            assert_eq!(store.cf_key_count(Cf::Pending)?, 0);
            store.assert_clean()?;
            assert!(store.placed(1)?.is_some());
            assert_eq!(store.proof(1)?, Some(stored_proof(1)));
        }
        assert!(ro_pending(&path)?.is_empty());
        Ok(())
    }

    #[test]
    fn data_root_keyed_schema_upgrades_entropy_only_and_refuses_data_rows() -> eyre::Result<()> {
        let (_d1, p1, s1) = open_tmp("rocks_up_entropy")?;
        let part = [7_u8; 32];
        let schema_key = encode_key(MetadataKey::DBSchemaVersion);
        s1.put_crcs(&[0, 1, 2])?;
        s1.put_raw(
            Cf::Metadata,
            &encode_key(MetadataKey::PartitionHash),
            &part,
            true,
        )?;
        s1.put_raw(
            Cf::Metadata,
            &schema_key,
            SUBMODULE_SCHEMA_ROCKS_V1.as_bytes(),
            true,
        )?;
        let before = s1.view(|tx| tx.offset_metas_in_range(off(0), off(2)))?;
        assert_eq!(before.len(), 3);
        drop(s1);

        let up = open(&p1)?;
        up.assert_schema_row()?;
        assert_eq!(
            fs::read_to_string(p1.join(SCHEMA_FILE))?,
            SUBMODULE_SCHEMA_ROCKS_V1
        );
        assert_eq!(
            up.view(|tx| tx.offset_metas_in_range(off(0), off(2)))?,
            before
        );
        assert_eq!(
            up.raw_meta(MetadataKey::PartitionHash)?.as_deref(),
            Some(part.as_slice())
        );
        drop(up);

        let (_d2, p2, s2) = open_tmp("rocks_refuse_data")?;
        s2.place(0, 7, H256::repeat_byte(2), 0, 1, 0, &[3])?;
        s2.put_raw(
            Cf::Metadata,
            &schema_key,
            SUBMODULE_SCHEMA_ROCKS_V1.as_bytes(),
            true,
        )?;
        drop(s2);
        assert_open_err(&p2, &["network must reset"]);
        assert_eq!(
            ro_get(&p2, "Metadata", &schema_key)?.as_deref(),
            Some(SUBMODULE_SCHEMA_ROCKS_V1.as_bytes())
        );
        let ro = open_db_read_only(&p2)?;
        assert_eq!(
            ro.iterator_cf(&cf_handle(&ro, Cf::Interval)?, IteratorMode::Start)
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn placement_validation_reopen_and_uncovered_proofs() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_placement_valid")?;
        let (root, hash) = (H256::repeat_byte(4), H256::repeat_byte(6));
        let commitment = test_commitment(root, 32);
        let info = DataRootInfo {
            start_offset: RelativeChunkOffset(1),
            data_size: 32,
            data_root: DataRoot(root),
        };

        assert_err(
            &store
                .update(|tx| tx.add_tx_path_hash_to_offset_range(off(0), off(1), Some(hash)))
                .unwrap_err(),
            &["leaf binding"],
        );
        assert_err(
            &store
                .update(|tx| tx.add_data_root_info(commitment, &info))
                .unwrap_err(),
            &["no unfilled placement"],
        );

        store.update(|tx| {
            tx.add_tx_leaf_binding(
                hash,
                &test_binding(root, H256::repeat_byte(1), 32),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(off(1), off(1), Some(hash))?;
            assert_err(
                &tx.add_data_root_info(
                    commitment,
                    &DataRootInfo {
                        data_size: 0,
                        ..info
                    },
                )
                .unwrap_err(),
                &["data_size of 0"],
            );
            tx.add_data_root_info(commitment, &info)
        })?;

        let missed = store.update(|tx| {
            tx.write_data_path_updates(vec![
                (off(4), H256::repeat_byte(4), vec![4, 4]),
                (off(1), H256::repeat_byte(1), vec![1, 1]),
            ])
        })?;
        assert_eq!(missed, vec![off(4)]);
        assert_eq!(store.proof(1)?, Some(vec![1, 1]));
        store.update(|tx| tx.add_full_data_path(off(4), vec![9, 9]))?;
        assert!(store.proof(4)?.is_none());
        store.assert_clean()?;

        // Tampered DataRoots (size or root) refused on read.
        let dr_key = records::data_root_key(&commitment, 1);
        for (r, sz) in [(root.0, 31), ([2; 32], 32)] {
            let stale = records::DataRootPlacement {
                end: 1,
                tx_start: 1,
                data_root: r,
                data_size: sz,
            };
            store.put_raw(
                Cf::DataRoots,
                &dr_key,
                &records::encode_data_root(&stale),
                false,
            )?;
            assert_err(
                &store.placements_of(commitment).unwrap_err(),
                &["does not match its interval"],
            );
        }

        // Reopen reads row; clear wipes data while keeping schema row & SCHEMA marker.
        drop(store);
        let store = open(&path)?;
        assert_eq!(store.hashes(1)?.and_then(|h| h.tx_path_hash), Some(root));
        store.clear()?;
        store.assert_schema_row()?;
        assert!(store.hashes(1)?.is_none());
        drop(store);
        assert!(open(&path)?.hashes(1)?.is_none());
        assert_eq!(
            fs::read_to_string(path.join(SCHEMA_FILE))?,
            SUBMODULE_SCHEMA_ROCKS_V1
        );
        Ok(())
    }

    #[test]
    fn zero_data_root_placement_and_batch_ordering() -> eyre::Result<()> {
        let (_dir, _, store) = open_tmp("rocks_zero_root")?;
        let zero = H256::zero();
        let zero_c = test_commitment(zero, 64);
        assert_ne!(zero_c.0, H256::zero());

        store
            .update(|tx| write_test_placement(tx, 2, zero, zero_c, H256::repeat_byte(11), 7, 0))?;
        let ps = store.placements_of(zero_c)?;
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].data_root, DataRoot(zero));
        assert_eq!((ps[0].data_commitment, ps[0].data_size), (zero_c, 64));
        store.view(|tx| {
            let iv = tx.tx_interval_at(off(2))?.expect("zero-root interval");
            assert_eq!(tx.interval_data_root(&iv)?, zero);
            assert_eq!(tx.interval_data_commitment(&iv)?, zero_c);
            assert_eq!(
                tx.get_path_hashes_by_offset(off(2))?.unwrap().tx_path_hash,
                Some(zero)
            );
            let rows = tx.path_hashes_in_inclusive_range(off(2), off(2))?;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].1.tx_path_hash, Some(zero));
            Ok(())
        })?;
        store.assert_clean()?;

        let normal = H256::repeat_byte(9);
        let normal_c = test_commitment(normal, 64);
        for zero_first in [true, false] {
            let (_d, _, s) = open_tmp("rocks_zero_batch")?;
            let a = (zero, zero_c, H256::repeat_byte(11));
            let b = (normal, normal_c, H256::repeat_byte(12));
            let pair = if zero_first { [a, b] } else { [b, a] };
            s.update(|tx| {
                for (i, (r, c, ph)) in pair.into_iter().enumerate() {
                    write_test_placement(tx, i as u32 * 2, r, c, ph, 8, i as u32)?;
                }
                Ok(())
            })?;
            for (r, c) in [(zero, zero_c), (normal, normal_c)] {
                let ps = s.placements_of(c)?;
                assert_eq!(ps.len(), 1);
                assert_eq!(ps[0].data_root, DataRoot(r));
                assert_eq!((ps[0].data_size, ps[0].block_height), (64, Some(8)));
            }
            s.assert_clean()?;
        }
        Ok(())
    }

    #[test]
    fn data_root_prefix_seek_overlay_and_bloom() -> eyre::Result<()> {
        use rocksdb::statistics::Ticker::{LastLevelSeekFiltered, NonLastLevelSeekFiltered};

        let dir = temp_dir("rocks_prefix_seek_bloom");
        let store = RocksSubmoduleStore::open_with_stats(
            dir.path().join("index"),
            RocksTuning::baseline(),
        )?;
        let (present, other) = (H256::repeat_byte(0x41), H256::repeat_byte(0x70));
        store.place(2, 3, present, 0, 7, 1, &[2])?;
        store.place(10, 11, present, 0, 7, 2, &[10])?;
        store.place(40, 40, other, 0, 7, 4, &[40])?;
        store.flush_memtables()?;

        // Prefix bloom rejects missing commitments on flushed SSTs.
        let stats = store.stats.as_ref().expect("stats");
        let filtered = || {
            stats
                .get_ticker_count(LastLevelSeekFiltered)
                .saturating_add(stats.get_ticker_count(NonLastLevelSeekFiltered))
        };
        let f0 = filtered();
        for b in 0x50..0x60 {
            assert!(
                store
                    .placements_of(DataCommitment(H256::repeat_byte(b)))?
                    .is_empty()
            );
        }
        assert!(filtered() > f0, "prefix bloom did not reject SST seeks");

        // Memtable row merges with flushed rows; full scan crosses prefixes.
        store.place(20, 21, present, 0, 7, 3, &[20])?;
        let (pc, oc) = (test_commitment(present, 64), test_commitment(other, 32));
        let starts = |rows: Vec<Placement>| rows.into_iter().map(|p| p.start.0).collect::<Vec<_>>();
        assert_eq!(starts(store.placements_of(pc)?), vec![2, 10, 20]);

        #[expect(clippy::redundant_closure_for_method_calls, reason = "HRTB closure")]
        let entries = store.view(|tx| tx.data_root_entries())?;
        assert_eq!(entries.len(), 2);
        let pe = entries.iter().find(|(c, _)| *c == pc).expect("present");
        assert_eq!(
            pe.1.0.iter().map(|i| i.start_offset.0).collect::<Vec<_>>(),
            vec![2, 10, 20]
        );
        assert!(
            entries
                .iter()
                .any(|(c, infos)| *c == oc && infos.0.len() == 1)
        );

        let staged = H256::repeat_byte(0x43);
        let sc = test_commitment(staged, 64);
        store.update(|tx| {
            tx.add_tx_leaf_binding(
                staged,
                &test_binding(staged, staged, 64),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(off(30), off(31), Some(staged))?;
            let info = DataRootInfo {
                start_offset: RelativeChunkOffset(30),
                data_size: 64,
                data_root: DataRoot(staged),
            };
            tx.add_data_root_info(sc, &info)?;
            assert_eq!(starts(tx.placements_for_data_commitment(sc)?), vec![30]);
            tx.clear_paths_in_inclusive_range(off(2), off(3))?;
            assert_eq!(starts(tx.placements_for_data_commitment(pc)?), vec![10, 20]);
            Ok(())
        })
    }

    #[test]
    fn rows_stay_inside_live_intervals() -> eyre::Result<()> {
        let (_dir, _, store) = open_tmp("rocks_no_leak")?;
        let (a, b) = (H256::repeat_byte(4), H256::repeat_byte(5));
        store.place(0, 19, a, 1, 42, 3, &[0, 8, 19])?;
        store.assert_clean()?;
        assert!(store.proof(8)?.is_some());
        let p0 = store.placed(0)?.unwrap();
        assert_eq!(
            (
                p0.data_root.0,
                p0.ledger,
                p0.block_height,
                p0.tx_index,
                p0.end
            ),
            (a, Some(1), Some(42), Some(3), off(19))
        );

        // Overwrite middle slice -> splits into left [0,7], middle [8,11], right [12,19].
        store.update(|tx| tx.add_tx_path_hash_to_offset_range(off(8), off(11), None))?;
        store.place(8, 11, b, 0, 7, 1, &[8])?;
        store.assert_clean()?;
        let left = store.placed(0)?.unwrap();
        assert_eq!(
            (left.data_root.0, left.end, left.block_height),
            (a, off(7), Some(42))
        );
        let mid = store.placed(9)?.unwrap();
        assert_eq!(
            (
                mid.data_root.0,
                mid.ledger,
                mid.tx_index,
                mid.start,
                mid.end
            ),
            (b, Some(0), Some(1), off(8), off(11))
        );
        let right = store.placed(15)?.unwrap();
        assert_eq!(
            (right.data_root.0, right.start, right.tx_index),
            (a, off(12), Some(3))
        );

        let hole = [(off(4), off(6))];
        store.drop_presence_in_ranges(&hole)?;
        store.drop_uninitialized_coverage(&hole, 32)?;
        store.assert_clean()?;
        assert!(store.proof(0)?.is_some() && store.placed(5)?.is_none());
        let fb = store.placements_of(test_commitment(b, 4 * 32))?;
        assert_eq!(fb.len(), 1);
        assert_eq!(fb[0].start, off(8));

        let all = [(off(0), off(19))];
        store.drop_presence_in_ranges(&all)?;
        store.drop_uninitialized_coverage(&all, 32)?;
        store.assert_clean()?;
        store.assert_empty_data()?;

        store.place(1, 2, a, 1, 9, 0, &[1])?;
        store.assert_clean()?;
        store.clear()?;
        store.assert_clean()?;
        store.assert_empty_data()?;
        assert_eq!(store.cf_key_count(Cf::Metadata)?, 2);
        Ok(())
    }

    #[test]
    fn clear_of_a_large_index_leaves_only_metadata() -> eyre::Result<()> {
        const ROWS: u32 = 100_000;
        let (_dir, path, store) = open_tmp("rocks_clear_large")?;
        let (tx_hash, root) = (H256::repeat_byte(9), H256::repeat_byte(4));
        let dc = test_commitment(root, 64);
        store.update(|tx| {
            tx.add_tx_leaf_binding(
                tx_hash,
                &test_binding(root, H256::repeat_byte(1), 64),
                &Geometry::TESTING,
            )?;
            tx.add_tx_path_hash_to_offset_range(off(0), off(ROWS - 1), Some(tx_hash))?;
            tx.add_data_root_info(
                dc,
                &DataRootInfo {
                    start_offset: RelativeChunkOffset(0),
                    data_size: 64,
                    data_root: DataRoot(root),
                },
            )
        })?;
        for s in (0..ROWS).step_by(20_000) {
            let e = s.saturating_add(20_000).min(ROWS);
            store.update(|tx| {
                tx.write_data_path_updates(
                    (s..e)
                        .map(|o| (off(o), H256::repeat_byte((o % 200) as u8), vec![o as u8]))
                        .collect(),
                )
            })?;
        }
        store.update(|tx| tx.add_full_data_path(off(0), vec![7_u8; 256 * 1024]))?;
        assert!(store.cf_key_count(Cf::OffsetMeta)? >= ROWS as usize);

        let started = Instant::now();
        store.clear()?;
        assert!(started.elapsed() < Duration::from_secs(5));
        store.assert_empty_data()?;
        assert_eq!(store.cf_key_count(Cf::Metadata)?, 2);
        store.assert_schema_row()?;
        assert!(store.hashes(50_000)?.is_none() && store.proof(0)?.is_none());
        assert!(
            store
                .view(|tx| tx.get_data_root_infos_for_commitment(dc))?
                .is_none()
        );
        assert_eq!(store.interval_row_count()?, 0);
        drop(store);

        let r = open(&path)?;
        assert_eq!(
            (
                r.cf_key_count(Cf::OffsetMeta)?,
                r.cf_key_count(Cf::Metadata)?
            ),
            (0, 2)
        );
        r.assert_schema_row()?;
        Ok(())
    }

    /// HARDEN-1: Failed synced write leaves rows intact, latches `wal_sync_failed`,
    /// blocks `delete_presence_ranges` / `retain_entropy_crc_rows` until reopen.
    #[test]
    fn clear_and_presence_reconcile_respect_wal_failure_atomicity() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_clear_wal_guard")?;
        let kept = 50_u32;
        store.place(0, kept, H256::repeat_byte(4), 0, 1, 0, &[1, 20, 39, kept])?;
        let crcs: Vec<u32> = (0..=39).filter(|o| !matches!(o, 1 | 20 | 39)).collect();
        store.put_crcs(&crcs)?;

        store.fail_next_synced_write();
        assert_err(
            &store
                .update(|tx| tx.clear_paths_in_inclusive_range(off(0), off(39)))
                .unwrap_err(),
            &["injected"],
        );
        assert!(store.wal_sync_failed());
        assert!(store.proof(1)?.is_some() && store.meta(2)?.is_some());
        assert_err(
            &store
                .delete_presence_ranges(&[(off(0), off(0))])
                .unwrap_err(),
            &["read-only"],
        );
        assert_err(
            &store
                .retain_entropy_crc_rows(&[(off(0), off(0))])
                .unwrap_err(),
            &["read-only"],
        );
        drop(store);

        let store = RocksSubmoduleStore::open(&path)?;
        store.update(|tx| tx.clear_paths_in_inclusive_range(off(0), off(39)))?;
        for o in [1, 20, 39] {
            assert!(store.proof(o)?.is_none());
        }
        for &o in &crcs {
            assert!(store.meta(o)?.is_none());
        }
        assert!(store.proof(kept)?.is_some());
        assert_eq!(store.cf_key_count(Cf::Content)?, 0);
        Ok(())
    }

    #[test]
    fn malformed_offset_and_interval_keys_handling() -> eyre::Result<()> {
        let (_dir, _, store) = open_tmp("rocks_short_offset")?;
        store.place(0, 20, H256::repeat_byte(4), 0, 1, 0, &[2, 10])?;
        store.put_crcs(&[12])?;
        let short_key = [0_u8, 0, 0, 5, 0];
        store.put_raw(Cf::OffsetMeta, &short_key, &[], true)?;

        assert_err(
            &store
                .view(|tx| tx.path_hashes_in_inclusive_range(off(0), off(20)))
                .unwrap_err(),
            &["not an offset"],
        );
        assert_err(
            &store
                .view(|tx| tx.offset_metas_in_range(off(0), off(20)))
                .unwrap_err(),
            &["not an offset"],
        );
        let b = store.view(|tx| tx.path_hashes_in_inclusive_range(off(0), off(4)))?;
        assert_eq!(b.iter().map(|(o, _)| o.0).collect::<Vec<_>>(), vec![2]);
        let a = store.view(|tx| tx.offset_metas_in_range(off(6), off(20)))?;
        assert_eq!(a.iter().map(|(o, _)| o.0).collect::<Vec<_>>(), vec![10, 12]);

        store.update(|tx| tx.clear_paths_in_inclusive_range(off(0), off(20)))?;
        assert!(
            store
                .db
                .get_cf(&cf_handle(&store.db, Cf::OffsetMeta)?, short_key)?
                .is_none()
        );
        for o in [2, 10] {
            assert!(store.proof(o)?.is_none() && store.placed(o)?.is_none());
        }
        assert!(store.meta(12)?.is_none());
        assert!(
            store
                .view(|tx| tx.offset_metas_in_range(off(0), off(20)))?
                .is_empty()
        );

        store.put_raw(Cf::Interval, &[0, 0, 0, 5, 0], &[0; 4], false)?;
        assert_err(
            &store
                .view(|tx| tx.tx_intervals_in_range(off(0), off(10)))
                .unwrap_err(),
            &["invalid placement key"],
        );

        let (_d1, _, s1) = open_tmp("rocks_crc_past")?;
        s1.put_crcs(&[0, 1, 2, 3, 4])?;
        assert!(!s1.crc_missing(0, 4)?);
        s1.put_raw(Cf::OffsetMeta, &[0, 0, 0, 5, 0], &[], true)?;
        assert!(!s1.crc_missing(0, 4)? && !s1.crc_missing(3, 4)?);

        let (_d2, _, s2) = open_tmp("rocks_crc_hole")?;
        s2.put_crcs(&[0, 1, 3, 4])?;
        s2.put_raw(Cf::OffsetMeta, &[0, 0, 0, 5, 0], &[], true)?;
        assert!(s2.crc_missing(0, 4)? && !s2.crc_missing(3, 4)?);

        s1.put_raw(Cf::OffsetMeta, &[0, 0, 0, 4, 0], &[], true)?;
        assert_err(&s1.crc_missing(0, 4).unwrap_err(), &["not an offset"]);
        Ok(())
    }

    #[test]
    fn offset_meta_checksum_presence_and_malformed_rejection() -> eyre::Result<()> {
        let (_dir, _, store) = open_tmp("rocks_offset_meta")?;
        store.place(0, 7, H256::repeat_byte(3), 0, 1, 0, &[4])?;
        store.update(|tx| {
            tx.write_packed_offset_rows(vec![
                PackedOffsetRow {
                    offset: off(2),
                    crc: Some(0x1111),
                    proof: None,
                },
                PackedOffsetRow {
                    offset: off(4),
                    crc: Some(0x2222),
                    proof: None,
                },
            ])
        })?;
        assert!(store.proof(4)?.is_none() && store.proof(2)?.is_none());
        let m2 = store.meta(2)?.unwrap();
        assert_eq!((m2.crc, m2.proof), (Some(0x1111), None));
        assert!(
            store
                .view(|tx| tx.path_hashes_in_inclusive_range(off(2), off(2)))?
                .is_empty()
        );
        assert!(
            store
                .audit_index()?
                .iter()
                .all(|l| !l.contains("data path"))
        );

        store.update(|tx| tx.add_full_data_path(off(4), stored_proof(4)))?;
        let m4 = store.meta(4)?.unwrap();
        assert!(m4.crc == Some(0x2222) && m4.proof.is_some());
        assert_eq!(
            store
                .retain_entropy_crc_rows(&[(off(4), off(4))])?
                .data_path_rows,
            1
        );
        assert!(store.meta(4)?.is_none() && store.meta(2)?.is_some());

        let (_d2, _, s2) = open_tmp("rocks_presence")?;
        s2.put_crcs(&[0, 1, 2, 5, 20, 21, 50])?;
        let q: Vec<_> = [0, 1, 2, 3, 4, 5, 19, 20, 21, 22, 49, 50, 51]
            .into_iter()
            .map(off)
            .collect();
        let want = vec![
            true, true, true, false, false, true, false, true, true, false, false, true, false,
        ];
        s2.view(|tx| {
            assert_eq!(tx.offset_meta_presence(&q)?, want);
            for (&o, &w) in q.iter().zip(&want) {
                assert_eq!(tx.has_offset_meta(o)?, w);
            }
            Ok(())
        })?;
        s2.update(|tx| {
            tx.write_packed_offset_rows(vec![PackedOffsetRow {
                offset: off(3),
                crc: Some(99),
                proof: None,
            }])?;
            tx.delete(Cf::OffsetMeta, &encode_key(off(20)));
            let mut w = want.clone();
            w[3] = true;
            w[7] = false;
            assert_eq!(tx.offset_meta_presence(&q)?, w);
            Ok(())
        })?;

        let bad: &[(&str, &[u8])] = &[
            ("short", &[1]),
            ("fmt", &[0x02, 0x99]),
            ("flags", &[0x82, 0x01]),
            ("zero_flags", &[0x00, 0x01]),
            ("trunc_crc", &[0xAA, 0x02, 0x01]),
            ("empty_proof", &[0x01, 0x01]),
            ("extra_crc", &[0xFF, 1, 2, 3, 4, 0x02, 0x01]),
        ];
        for (i, (lbl, bytes)) in bad.iter().enumerate() {
            let (_d, _, s) = open_tmp("rocks_bad_meta")?;
            let bo = off(i as u32 + 2);
            s.put_crcs(&[0])?;
            s.put_raw(Cf::OffsetMeta, &encode_key(bo), bytes, false)?;
            s.view(|tx| {
                assert!(tx.has_offset_meta(off(0))? && !tx.has_offset_meta(off(1))?);
                assert!(
                    tx.has_offset_meta(bo).is_err()
                        && tx.offset_meta_presence(&[off(0), bo]).is_err(),
                    "{lbl}"
                );
                Ok(())
            })?;
            s.update(|tx| {
                let ov = off(100);
                tx.put_bytes(Cf::OffsetMeta, &encode_key(ov), bytes.to_vec());
                assert!(
                    tx.has_offset_meta(ov).is_err()
                        && tx.offset_meta_presence(&[off(0), ov]).is_err(),
                    "ov {lbl}"
                );
                tx.delete(Cf::OffsetMeta, &encode_key(ov));
                Ok(())
            })?;
        }
        Ok(())
    }

    #[test]
    fn empty_commit_skips_wal_sync_when_clean_and_syncs_when_group_dirty() -> eyre::Result<()> {
        let (_dir, _, store) = open_tmp("rocks_empty_commit")?;
        store.set_wal_backstop(Duration::from_secs(60));
        store.enable_group_commit(8)?;
        let before = store.wal_sync_count();
        store.update(|_| Ok(()))?;
        assert_eq!(store.wal_sync_count(), before);

        store.update_registration(|tx| {
            let r = H256::repeat_byte(0x42);
            tx.add_tx_leaf_binding(r, &test_binding(r, r, 32), &Geometry::TESTING)?;
            tx.add_tx_path_hash_to_offset_range(off(0), off(0), Some(r))?;
            let info = DataRootInfo {
                start_offset: RelativeChunkOffset(0),
                data_size: 32,
                data_root: DataRoot(r),
            };
            tx.add_data_root_info(test_commitment(r, 32), &info)
        })?;
        let pub_gen = store.published_generation();
        assert!(store.durable_generation() < pub_gen);
        let b2 = store.wal_sync_count();
        store.update(|_| Ok(()))?;
        assert_eq!(store.wal_sync_count(), b2 + 1);
        assert!(store.durable_generation() >= pub_gen);
        Ok(())
    }

    #[test]
    fn chunk_intervals_lifecycle_overlay_and_authority_cache() -> eyre::Result<()> {
        use ChunkIntervalType::{Data, Entropy, Interrupted, Uninitialized};
        let (_dir, path, store) = open_tmp("rocks_chunk_intervals")?;
        assert!(store.chunk_intervals()?.is_empty() && !store.has_chunk_intervals_authority()?);
        store.view(|tx| {
            assert_eq!(tx.chunk_interval_at(off(0))?, None);
            assert!(!tx.chunk_intervals_cover(off(0), off(0), Data)?);
            Ok(())
        })?;

        // Failed synced write must NOT poison the authority cache.
        store.fail_next_synced_write();
        let _ = store
            .update(|tx| tx.set_chunk_interval_spans(&[(off(0), off(3), Entropy)]))
            .unwrap_err();
        assert!(!store.has_chunk_intervals_authority()?);
        drop(store);

        let store = RocksSubmoduleStore::open(&path)?;
        assert!(!store.has_chunk_intervals_authority()?);
        store.update(|tx| {
            tx.replace_chunk_intervals(&[
                ci_row(0, 3, Uninitialized),
                ci_row(4, 9, Uninitialized),
            ])?;
            assert_eq!(
                tx.rows().chunk_intervals()?,
                vec![ci_row(0, 9, Uninitialized)]
            );
            Ok(())
        })?;
        assert!(store.has_chunk_intervals_authority()?);

        store.update(|tx| {
            tx.set_chunk_interval_spans(&[(off(2), off(5), Entropy), (off(3), off(4), Data)])
        })?;
        assert_eq!(
            store.chunk_intervals()?,
            vec![
                ci_row(0, 1, Uninitialized),
                ci_row(2, 2, Entropy),
                ci_row(3, 4, Data),
                ci_row(5, 5, Entropy),
                ci_row(6, 9, Uninitialized),
            ]
        );

        store.update(|tx| {
            tx.replace_chunk_intervals(&[ci_row(2, 5, Entropy), ci_row(8, 12, Data)])
        })?;
        store.view(|tx| {
            for (o, want) in [
                (0, None),
                (1, None),
                (2, Some(Entropy)),
                (5, Some(Entropy)),
                (6, None),
            ] {
                assert_eq!(tx.chunk_interval_at(off(o))?.map(|r| r.chunk_type), want);
            }
            for (o, want) in [(8, true), (12, true), (13, false)] {
                assert_eq!(tx.chunk_intervals_cover(off(o), off(o), Data)?, want);
            }
            Ok(())
        })?;
        store.update(|tx| {
            tx.set_chunk_interval_spans(&[(off(3), off(4), Data), (off(9), off(10), Interrupted)])?;
            for (o, ty) in [
                (2, Entropy),
                (3, Data),
                (5, Entropy),
                (9, Interrupted),
                (11, Data),
            ] {
                assert!(tx.chunk_intervals_cover(off(o), off(o), ty)?);
            }
            tx.replace_chunk_intervals(&[])?;
            assert!(
                tx.chunk_interval_at(off(3))?.is_none() && tx.chunk_interval_at(off(11))?.is_none()
            );
            tx.replace_chunk_intervals(&[ci_row(2, 5, Data)])
        })?;
        drop(store);

        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&path)?,
            ReadOnlyChunkLabels::Migrated { has_labels: true }
        );
        let store = open(&path)?;
        store.clear()?;
        assert!(store.chunk_intervals()?.is_empty() && store.has_chunk_intervals_authority()?);
        drop(store);
        assert_eq!(
            RocksSubmoduleStore::read_only_chunk_labels(&path)?,
            ReadOnlyChunkLabels::Migrated { has_labels: false }
        );

        let reopened = open(&path)?;
        assert!(
            reopened.chunk_intervals()?.is_empty() && reopened.has_chunk_intervals_authority()?
        );
        reopened.clear_chunk_intervals_authority_for_test()?;
        assert!(!reopened.has_chunk_intervals_authority()?);
        #[expect(clippy::redundant_closure_for_method_calls, reason = "HRTB closure")]
        let on_disk = reopened.view(|tx| tx.has_chunk_intervals_authority())?;
        assert!(!on_disk);

        // Invalid replacement rows (inverted, duplicate, overlapping) leave state untouched.
        let init = vec![ci_row(0, 9, Entropy)];
        reopened.update(|tx| tx.replace_chunk_intervals(&init))?;
        for (rows, msg) in [
            (vec![ci_row(5, 3, Data)], "inverted"),
            (vec![ci_row(2, 3, Data), ci_row(2, 5, Entropy)], "duplicate"),
            (
                vec![ci_row(0, 4, Data), ci_row(4, 7, Entropy)],
                "overlapping",
            ),
        ] {
            reopened.update(|tx| {
                assert_err(&tx.replace_chunk_intervals(&rows).unwrap_err(), &[msg]);
                assert_eq!(tx.rows().chunk_intervals()?, init);
                Ok(())
            })?;
            assert_eq!(reopened.chunk_intervals()?, init);
        }
        drop(reopened);

        // Malformed chunk-interval keys rejected across live, cover, and read-only paths.
        for key in [&[0_u8, 1][..], &[0, 0, 0, 0, 1][..]] {
            let (_d, p, s) = open_tmp("rocks_bad_ci_key")?;
            s.update(|tx| tx.replace_chunk_intervals(&[ci_row(2, 5, Data)]))?;
            s.put_raw(Cf::ChunkIntervals, key, &[0; 5], false)?;
            assert_err(
                &s.chunk_intervals().unwrap_err(),
                &["invalid chunk interval key"],
            );
            assert_err(
                &s.view(|tx| tx.chunk_intervals_cover(off(0), off(5), Data))
                    .unwrap_err(),
                &["invalid chunk interval key"],
            );
            drop(s);
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["invalid chunk interval key"],
            );
        }

        // Edge case: `start == u32::MAX` round-trips and clears cleanly via DeleteRange.
        {
            let (_d, _p, s) = open_tmp("rocks_ci_u32_max")?;
            let max_row = ci_row(u32::MAX, u32::MAX, Data);
            s.update(|tx| tx.replace_chunk_intervals(&[max_row]))?;
            assert_eq!(s.chunk_intervals()?, vec![max_row]);
            assert_eq!(
                s.view(|tx| tx.chunk_interval_at(off(u32::MAX)))?,
                Some(max_row)
            );
            s.update(|tx| tx.replace_chunk_intervals(&[]))?;
            assert!(s.chunk_intervals()?.is_empty());
        }

        // Existing 5.0.2 directory without `ChunkIntervals` CF upgrades seamlessly on RW open.
        {
            let d = temp_dir("rocks_legacy_502_no_ci_cf");
            let p = d.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let legacy_cfs = [
                "default",
                "PlacementIntervals",
                "DataRootPlacements",
                "PendingBodyMigrations",
                "Metadata",
                "ChunkOffsetsByContentHash",
                CHUNK_META_BY_OFFSET_CF,
            ];
            let fams: Vec<_> = legacy_cfs
                .iter()
                .map(|&n| rocksdb::ColumnFamilyDescriptor::new(n, reopen_opts(n)))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &p, fams)?;
            let meta = cf_handle(&db, Cf::Metadata)?;
            db.put_cf(
                meta,
                encode_key(MetadataKey::DBSchemaVersion),
                SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes(),
            )?;
            drop(db);
            write_schema_marker_file(&p, SUBMODULE_SCHEMA_ROCKS_V1)?;

            assert_eq!(
                RocksSubmoduleStore::read_only_chunk_labels(&p)?,
                ReadOnlyChunkLabels::LegacyNotMigrated
            );
            let store = open(&p)?;
            store.update(|tx| tx.replace_chunk_intervals(&[ci_row(0, 4, Data)]))?;
            assert_eq!(store.chunk_intervals()?, vec![ci_row(0, 4, Data)]);
            drop(store);
            assert_eq!(
                RocksSubmoduleStore::read_only_chunk_labels(&p)?,
                ReadOnlyChunkLabels::Migrated { has_labels: true }
            );
        }

        // read_only_chunk_labels validates SCHEMA, DBSchemaVersion, and unknown incompat bits.
        {
            let (_d, p, s) = open_tmp("rocks_ro_labels_incompat")?;
            s.update(|tx| tx.replace_chunk_intervals(&[ci_row(0, 3, Data)]))?;
            let unknown_incompat = encode_feature_flags(&FeatureBits {
                compat: 0,
                ro_compat: 0,
                incompat: ROCKS_V1_INCOMPAT_CHUNK_INTERVALS | (1 << 5),
            });
            s.put_raw(
                Cf::Metadata,
                &encode_key(MetadataKey::FeatureFlags),
                &unknown_incompat,
                true,
            )?;
            drop(s);
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["incompatible feature bits"],
            );
        }
        {
            let (_d, p, s) = open_tmp("rocks_ro_labels_bad_schema_row")?;
            s.update(|tx| tx.replace_chunk_intervals(&[ci_row(0, 3, Data)]))?;
            s.put_raw(
                Cf::Metadata,
                &encode_key(MetadataKey::DBSchemaVersion),
                b"future-rocks-layout-v99",
                true,
            )?;
            drop(s);
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["future-rocks-layout-v99"],
            );
        }
        {
            let (_d, p, s) = open_tmp("rocks_ro_labels_bad_schema_file")?;
            s.update(|tx| tx.replace_chunk_intervals(&[ci_row(0, 3, Data)]))?;
            drop(s);
            fs::write(p.join(SCHEMA_FILE), "rocks-v99\n")?;
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["rocks-v99"],
            );
        }
        Ok(())
    }

    #[test]
    fn packing_identity_binding_reset_scope_and_metadata_flags() -> eyre::Result<()> {
        let (_dir, path, store) = open_tmp("rocks_packing")?;
        let (p1, p2) = (H256::repeat_byte(1), H256::repeat_byte(2));
        let rec = PackingRecord {
            packing_address: [9_u8; 20],
            iterations: 7,
            chunk_size: 32,
            chain_id: 1,
        };
        let other = PackingRecord {
            iterations: 9,
            ..rec
        };
        let get_pack = |s: &RocksSubmoduleStore| s.read_raw_metadata(MetadataKey::PackingRecord);

        assert!(!store.reset_in_progress()? && !store.chunk_crc_complete()?);
        store.set_chunk_crc_complete(true)?;
        assert_eq!(
            store.raw_meta(MetadataKey::ChunkCrcComplete)?.as_deref(),
            Some(&[1_u8][..])
        );
        assert!(store.chunk_crc_complete()?);

        store.bind_packing_identity(None, &rec)?;
        store.bind_packing_identity(Some(p1), &rec)?;
        store.bind_packing_identity(Some(p1), &rec)?;
        assert_eq!(get_pack(&store)?.as_deref(), Some(rec.encode().as_slice()));
        store.bind_err(Some(p2), &rec, &["does not match"]);
        store.bind_err(
            Some(p1),
            &other,
            &[
                "does not match",
                "recorded:",
                "expected:",
                "iterations=7",
                "iterations=9",
                "Reset the storage module",
            ],
        );
        drop(store);

        let store = open(&path)?;
        store.bind_err(Some(p2), &rec, &["does not match"]);
        store.clear()?;
        store.bind_packing_identity(Some(p2), &rec)?;
        store.bind_err(Some(p2), &other, &["does not match"]);

        store.set_reset_in_progress()?;
        assert_eq!(
            store
                .raw_meta(MetadataKey::SubmoduleResetInProgress)?
                .as_deref(),
            Some(&[1_u8][..])
        );
        assert!(store.reset_in_progress()?);
        store.bind_packing_identity(None, &other)?;
        assert_eq!(
            get_pack(&store)?.as_deref(),
            Some(other.encode().as_slice())
        );

        let refuse_msg = "Refusing to open. Reset the storage module before rebinding.";
        for bad in [
            PackingRecord {
                chain_id: 2,
                ..other
            },
            PackingRecord {
                packing_address: [8_u8; 20],
                ..other
            },
            PackingRecord {
                chunk_size: 64,
                ..other
            },
        ] {
            store.bind_err(None, &bad, &[refuse_msg]);
            assert_eq!(
                get_pack(&store)?.as_deref(),
                Some(other.encode().as_slice())
            );
        }

        store.clear_reset_in_progress()?;
        store.bind_err(None, &rec, &["does not match"]);
        assert_eq!(
            get_pack(&store)?.as_deref(),
            Some(other.encode().as_slice())
        );

        store.set_reset_in_progress()?;
        store.write_raw_metadata(MetadataKey::PackingRecord, &[0_u8; 4])?;
        store.bind_err(None, &other, &[refuse_msg]);
        assert_eq!(get_pack(&store)?.as_deref(), Some(&[0_u8; 4][..]));
        Ok(())
    }

    #[test]
    fn presets_and_production_open_options_and_tickers() -> eyre::Result<()> {
        let base = RocksTuning::baseline();
        assert_eq!(base, RocksTuning::preset("baseline")?);
        assert!(RocksTuning::preset("missing").is_err());
        let blob_desc = format!("blob=on blob_min_bytes={BLOB_MIN_BYTES}");
        let wal_desc = format!("max_total_wal_size={WAL_ROTATE_BYTES}");
        let cmp_desc = format!("small_file_compact_threshold={SMALL_FILE_COMPACT_THRESHOLD}");

        let mut seen = HashSet::new();
        for p in RocksTuning::presets() {
            assert!(seen.insert(p.name), "duplicate {}", p.name);
            let want = match p.name {
                "baseline" => 0,
                "fdatasync-wal-rotate" => 2,
                "full-filters" | "fdatasync-wal-rotate-compact" => 3,
                _ => 1,
            };
            assert_eq!(p.knob_diffs(base), want, "{}", p.name);
        }
        for (name, toks) in [
            (
                "baseline",
                "blob=off shared_resources=on blooms=miss recycle_log_file_num=4 use_fsync=true max_total_wal_size=0 small_file_compact_threshold=0",
            ),
            ("cache-1g", "shared_resources=off"),
            ("blobs", blob_desc.as_str()),
            ("all-blooms", "blooms=all"),
            (
                "no-wal-recycle",
                "recycle_log_file_num=0 filters=partitioned",
            ),
            ("fdatasync-wal", "use_fsync=false"),
            ("fsync-wal-rotate", wal_desc.as_str()),
            ("fdatasync-wal-rotate-compact", cmp_desc.as_str()),
        ] {
            assert_tokens(&RocksTuning::preset(name)?.describe(), toks);
        }
        let cache = RocksTuning::preset("cache-1g")?;
        assert!(!cache.share_resources && cache.block_cache_bytes == (1 << 30));
        let ov = cache.with_block_cache(4096);
        assert!(
            ov.name == "cache-1g"
                && ov.block_cache_bytes == 4096
                && !ov.share_resources
                && ov.knob_diffs(base) == 1
        );
        assert!(!base.with_block_cache(4096).share_resources);

        // Open every preset and verify cache capacity & persisted OPTIONS.
        let dir = temp_dir("rocks_presets");
        let bc_prop = rocksdb::properties::BLOCK_CACHE_CAPACITY;
        for p in RocksTuning::presets() {
            let s = open_with(dir.path().join(p.name), p)?;
            assert_eq!(s.uses_shared_resources(), p.share_resources);
            let want = if p.share_resources {
                irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES
            } else {
                p.block_cache_bytes as u64
            };
            assert_eq!(s.prop(bc_prop)?, want, "{}", p.name);
        }
        let base_opts = latest_options_text(&dir.path().join("baseline"))?;
        assert_tokens(
            &base_opts,
            "recycle_log_file_num=4 wal_recovery_mode=kPointInTimeRecovery partition_filters=true index_type=kTwoLevelIndexSearch pin_top_level_index_and_filter=true use_fsync=true max_total_wal_size=0",
        );
        for cf in [
            "PlacementIntervals",
            "DataRootPlacements",
            "ChunkMetaByOffset",
            "Metadata",
            "ChunkIntervals",
        ] {
            assert!(base_opts.contains(&format!("[CFOptions \"{cf}\"]")));
        }
        // Retired CFs are not created on fresh RocksDB directories.
        for retired in ["PendingBodyMigrations", "ChunkOffsetsByContentHash"] {
            assert!(!base_opts.contains(&format!("[CFOptions \"{retired}\"]")));
        }
        for legacy in [
            "ChunkDataPathByOffset",
            "TxPathByTxPathHash",
            "ChunkPathHashesByOffset",
        ] {
            assert!(!base_opts.contains(legacy));
        }
        assert_cf_kvs(
            &base_opts,
            CHUNK_META_BY_OFFSET_CF,
            "enable_blob_files=false enable_blob_garbage_collection=true blob_garbage_collection_age_cutoff=1.000000",
        );
        assert_cf_kvs(
            &base_opts,
            "DataRootPlacements",
            "prefix_extractor=rocksdb.FixedPrefix.32",
        );
        assert!(has_bloom(&base_opts, "DataRootPlacements"));
        assert_eq!(
            table_opt(&base_opts, "DataRootPlacements", "whole_key_filtering").as_deref(),
            Some("false")
        );
        assert!(
            cf_options_value(
                &base_opts,
                "DataRootPlacements",
                "memtable_prefix_bloom_size_ratio"
            )
            .is_some_and(|v| v.starts_with("0.100"))
        );

        let blobs_opts = latest_options_text(&dir.path().join("blobs"))?;
        assert_cf_kvs(
            &blobs_opts,
            CHUNK_META_BY_OFFSET_CF,
            &format!(
                "enable_blob_files=true min_blob_size={BLOB_MIN_BYTES} enable_blob_garbage_collection=true blob_garbage_collection_age_cutoff=0.250000"
            ),
        );

        let full = latest_options_text(&dir.path().join("full-filters"))?;
        assert!(
            full.contains("partition_filters=false")
                && !full.contains("index_type=kTwoLevelIndexSearch")
        );
        let fdatasync_rot = format!("use_fsync=false {wal_desc}");
        let fsync_rot = format!("use_fsync=true {wal_desc} recycle_log_file_num=4");
        for (name, toks) in [
            (
                "no-wal-recycle",
                "recycle_log_file_num=0 wal_recovery_mode=kPointInTimeRecovery partition_filters=true",
            ),
            (
                "fdatasync-wal",
                "use_fsync=false max_total_wal_size=0 recycle_log_file_num=4",
            ),
            ("fdatasync-wal-rotate", fdatasync_rot.as_str()),
            ("fsync-wal-rotate", fsync_rot.as_str()),
            ("fdatasync-wal-rotate-compact", fdatasync_rot.as_str()),
        ] {
            assert_tokens(&latest_options_text(&dir.path().join(name))?, toks);
        }

        // Production open vs open_with_stats vs private block cache.
        let bench = RocksSubmoduleStore::open_with_stats(dir.path().join("bench"), base)?;
        let plain = open(dir.path().join("plain"))?;
        assert!(
            bench.background()?.no_file_opens.is_some()
                && plain.background()?.no_file_opens.is_some()
        );
        assert!(plain.uses_shared_resources() && bench.uses_shared_resources());
        assert!(Arc::ptr_eq(
            plain.resources.as_ref().unwrap(),
            bench.resources.as_ref().unwrap()
        ));
        assert_eq!(
            plain.prop(bc_prop)?,
            irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES
        );
        plain.report_metrics();
        let (b_opts, p_opts) = (
            latest_options_text(&dir.path().join("bench"))?,
            latest_options_text(&dir.path().join("plain"))?,
        );
        assert!(
            b_opts.contains("skip_stats_update_on_db_open=true")
                && !p_opts.contains("skip_stats_update_on_db_open=true")
        );
        for o in [&b_opts, &p_opts] {
            assert_tokens(
                o,
                "max_open_files=-1 max_file_opening_threads=16 partition_filters=true index_type=kTwoLevelIndexSearch pin_top_level_index_and_filter=true use_fsync=true max_total_wal_size=0",
            );
        }
        let priv_s = RocksSubmoduleStore::open_with_block_cache(
            dir.path().join("private"),
            8 * 1024 * 1024,
        )?;
        assert!(!priv_s.uses_shared_resources() && priv_s.prop(bc_prop)? == 8 * 1024 * 1024);

        // Changing bloom scope reopens an existing DB cleanly across all-blooms <-> baseline.
        let bp = dir.path().join("bloom-scope");
        let path_bytes = b"data-path".to_vec();
        {
            let s = open_with(&bp, RocksTuning::preset("all-blooms")?)?;
            s.place(0, 7, H256::repeat_byte(3), 0, 1, 0, &[])?;
            s.update(|tx| tx.add_full_data_path(off(4), path_bytes.clone()))?;
            s.flush_memtables()?;
        }
        let o1 = latest_options_text(&bp)?;
        for cf in [
            CHUNK_META_BY_OFFSET_CF,
            "PlacementIntervals",
            "DataRootPlacements",
        ] {
            assert!(has_bloom(&o1, cf), "{cf}");
        }
        {
            let s = open_with(&bp, base)?;
            assert_eq!(s.proof(4)?, Some(path_bytes.clone()));
            s.update(|tx| tx.add_full_data_path(off(5), vec![1]))?;
            s.flush_memtables()?;
        }
        let o2 = latest_options_text(&bp)?;
        assert!(
            !has_bloom(&o2, CHUNK_META_BY_OFFSET_CF)
                && !has_bloom(&o2, "PlacementIntervals")
                && has_bloom(&o2, "DataRootPlacements")
        );
        assert_eq!(
            open_with(&bp, RocksTuning::preset("all-blooms")?)?.proof(4)?,
            Some(path_bytes)
        );
        Ok(())
    }

    #[test]
    fn blob_values_reopen_inline_and_compact_away() -> eyre::Result<()> {
        let _hold = HoldAutoCompaction::enter();
        const LEGACY: u32 = 4_096;
        const INLINE: u32 = 256;
        let (total, removed) = (LEGACY + INLINE, [0_u32, LEGACY]);
        let write_paths = |s: &RocksSubmoduleStore, start: u32, count: u32| -> eyre::Result<()> {
            for cur in (start..start + count).step_by(512) {
                let end = (cur + 512).min(start + count);
                s.update(|tx| {
                    for r in cur..end {
                        tx.add_full_data_path(off(r), large_path(r))?;
                    }
                    Ok(())
                })?;
            }
            Ok(())
        };
        let check_paths = |s: &RocksSubmoduleStore, end: u32, gone: &[u32]| -> eyre::Result<()> {
            s.view(|tx| {
                for r in 0..end {
                    let got = tx.get_data_path_by_offset(off(r))?;
                    if gone.contains(&r) {
                        assert!(got.is_none());
                    } else {
                        assert_eq!(got.as_deref(), Some(large_path(r).as_slice()));
                    }
                }
                Ok(())
            })
        };

        let dir = temp_dir("rocks_blob");
        let path = dir.path().join("index");
        {
            let s = open_with(&path, RocksTuning::preset("blobs")?)?;
            s.place(0, total - 1, H256::repeat_byte(7), 0, 1, 0, &[])?;
            write_paths(&s, 0, LEGACY)?;
            s.flush_memtables()?;
            assert!(s.blob_file_count(Cf::OffsetMeta)? > 0);
        }
        {
            let s = open_with(&path, RocksTuning::baseline())?;
            assert!(s.blob_file_count(Cf::OffsetMeta)? > 0);
            check_paths(&s, LEGACY, &[])?;
            write_paths(&s, LEGACY, INLINE)?;
            s.flush_memtables()?;
            assert!(s.blob_file_count(Cf::OffsetMeta)? > 0);
            check_paths(&s, total, &[])?;
            let st = s.drop_presence_in_ranges(&[
                (off(removed[0]), off(removed[0])),
                (off(removed[1]), off(removed[1])),
            ])?;
            assert_eq!((st.data_path_rows, st.path_hash_rows), (2, 0));
            check_paths(&s, total, &removed)?;
        }
        let s = open_with(&path, RocksTuning::baseline())?;
        assert!(s.blob_file_count(Cf::OffsetMeta)? > 0);
        check_paths(&s, total, &removed)?;
        s.compact_column_force(Cf::OffsetMeta)?;
        assert_eq!(s.blob_file_count(Cf::OffsetMeta)?, 0);
        check_paths(&s, total, &removed)
    }

    #[test]
    fn small_file_compact_stays_off_at_zero_and_merges_past_threshold() -> eyre::Result<()> {
        let dir = temp_dir("rocks_small_compact");
        let path = dir.path().join("index");
        let rows = 20_u32;
        let check = |s: &RocksSubmoduleStore| -> eyre::Result<()> {
            for o in 0..rows {
                assert_eq!(s.hashes(o)?, Some(hashes_for(o as u8)));
            }
            Ok(())
        };
        let files = {
            let s = open_with(&path, RocksTuning::baseline())?;
            s.disable_auto_compaction()?;
            for o in 0..rows {
                s.put_offset(o, o as u8)?;
                s.flush_memtables()?;
            }
            let files = s.sst_file_count(Cf::Interval)?;
            assert!(files > 8);
            std::thread::sleep(Duration::from_millis(400));
            assert_eq!(s.ingest_stats()?.small_file_compactions, 0);
            assert!(s.sst_file_count(Cf::Interval)? > 8);
            check(&s)?;
            files
        };
        let tuning = RocksTuning {
            small_file_compact_threshold: 8,
            ..RocksTuning::baseline()
        };
        let s = open_with(&path, tuning)?;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let (st, after) = (s.ingest_stats()?, s.sst_file_count(Cf::Interval)?);
            if st.small_file_compactions > 0 && after < files {
                assert!(st.small_file_compact_files_after < st.small_file_compact_files_before);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "did not merge tiny SSTs: {files} -> {after}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        check(&s)
    }

    #[test]
    fn wal_recycle_reopens_after_a_reused_log() -> eyre::Result<()> {
        let dir = temp_dir("rocks_wal_recycle");
        let path = dir.path().join("index");
        let durable = [(1_u32, 11_u8), (2, 22), (3, 33), (4, 44)];
        let wal_only = (5_u32, 55_u8);
        {
            let s = open_with(&path, RocksTuning::baseline())?;
            for (o, b) in durable {
                s.put_offset(o, b)?;
                s.flush_and_compact()?;
            }
            s.put_offset(wal_only.0, wal_only.1)?;
        }
        let log: String = fs::read_dir(&path)?
            .filter_map(Result::ok)
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n == "LOG" || n.starts_with("LOG.old")
            })
            .filter_map(|e| fs::read_to_string(e.path()).ok())
            .collect();
        assert!(log.contains("reusing log"));
        let s = open_with(&path, RocksTuning::baseline())?;
        for (o, b) in durable.into_iter().chain(std::iter::once(wal_only)) {
            assert_eq!(s.hashes(o)?, Some(hashes_for(b)));
        }
        Ok(())
    }

    #[test]
    fn ingest_stats_parsers_and_flush_counting() -> eyre::Result<()> {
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

        let row = |name: &str, cnt: u64| {
            let mut t = vec![name.to_string(), "1/0".into(), "0.00".into(), "KB".into()];
            t.extend(std::iter::repeat_n("0.0".to_string(), 13));
            t.push(cnt.to_string());
            t.extend(["0.000", "1", "0", "0.0", "0.0"].map(String::from));
            t.join(" ")
        };
        let txt = format!(
            "{}\n{}\n{}\n{}\n",
            row("L0", 9),
            row("Sum", 9),
            row("Low", 4),
            row("High", 2)
        );
        assert_eq!(parse_high_priority_flush_count(&txt)?, 2);
        assert_eq!(
            parse_high_priority_flush_count(&format!("{}\n{}", row("High", 2), row("High", 1)))?,
            3
        );
        assert_eq!(parse_high_priority_flush_count("no flush yet\n")?, 0);
        assert!(parse_high_priority_flush_count(&row("High", 1).replace(" 1 ", " bad ")).is_err());

        let (_dir, path, s) = open_tmp("rocks_stats")?;
        assert_eq!(s.ingest_stats()?, RocksIngestStats::default());
        s.put_offset(1, 7)?;
        assert_eq!(s.ingest_stats()?.flushes, 0);
        s.flush_memtables()?;
        let flushed = s.ingest_stats()?.flushes;
        assert!(flushed > 0);
        s.flush_memtables()?;
        assert_eq!(s.ingest_stats()?.flushes, flushed);
        for cf in families() {
            if let Some(handle) = cf_handle_if_present(&s.db, cf)? {
                s.db.compact_range_cf(handle, None::<&[u8]>, None::<&[u8]>);
            }
        }
        assert_eq!(s.ingest_stats()?.flushes, flushed);
        s.put_offset(2, 8)?;
        s.flush_memtables()?;
        assert!(s.ingest_stats()?.flushes > flushed);
        drop(s);
        assert_eq!(
            RocksSubmoduleStore::open(&path)?
                .ingest_stats()?
                .write_stall_micros,
            0
        );
        Ok(())
    }

    #[test]
    fn shared_resources_limits_pooling_and_rate_limiter() -> eyre::Result<()> {
        let base_cfg = DatabaseConfig::default();
        assert_eq!(
            RocksResourceLimits::from_database(&base_cfg)?.block_cache_bytes,
            irys_types::DEFAULT_ROCKSDB_BLOCK_CACHE_BYTES
        );
        for mutate in [
            |c: &mut DatabaseConfig| c.rocksdb_write_buffer_bytes = c.rocksdb_block_cache_bytes + 1,
            |c: &mut DatabaseConfig| c.rocksdb_write_buffer_bytes = 0,
            |c: &mut DatabaseConfig| c.rocksdb_block_cache_bytes = 0,
            |c: &mut DatabaseConfig| c.rocksdb_flush_threads = 0,
            |c: &mut DatabaseConfig| c.rocksdb_compaction_threads = 0,
        ] {
            let mut cfg = base_cfg;
            mutate(&mut cfg);
            assert!(RocksResourceLimits::from_database(&cfg).is_err());
        }

        let limits = RocksResourceLimits::production();
        let res = RocksResources::new(limits)?;
        let threads = || {
            fs::read_dir("/proc/self/task").ok().map_or(0, |t| {
                t.flatten()
                    .filter(|e| {
                        fs::read_to_string(e.path().join("comm"))
                            .is_ok_and(|c| c.starts_with("rocksdb:"))
                    })
                    .count()
            })
        };
        let t0 = threads();
        let dir = temp_dir("rocks_shared_40");
        let stores: Vec<_> = (0..40)
            .map(|i| {
                RocksSubmoduleStore::open_with_resources(
                    dir.path().join(format!("db-{i}")),
                    Arc::clone(&res),
                )
            })
            .collect::<eyre::Result<_>>()?;
        if cfg!(target_os = "linux") {
            assert!(t0 >= 6 && threads() == t0);
        }
        let mut memtables = 0_u64;
        for s in &stores {
            assert!(s.uses_shared_resources() && Arc::ptr_eq(s.resources.as_ref().unwrap(), &res));
            let cap = s.prop(rocksdb::properties::BLOCK_CACHE_CAPACITY)?;
            assert_eq!(cap, limits.block_cache_bytes);
            assert!(s.prop(rocksdb::properties::BLOCK_CACHE_USAGE)? <= cap);
            memtables =
                memtables.saturating_add(s.prop(rocksdb::properties::CUR_SIZE_ALL_MEM_TABLES)?);
            s.report_metrics();
        }
        assert!(memtables <= limits.write_buffer_bytes);
        assert!(res.write_buffer_usage() <= res.write_buffer_capacity());
        assert!(res.block_cache_usage() <= res.block_cache_capacity());
        assert_eq!(res.write_buffer_capacity(), limits.write_buffer_bytes);

        let rl = RocksResourceLimits {
            block_cache_bytes: 8 * 1024 * 1024,
            write_buffer_bytes: 4 * 1024 * 1024,
            flush_threads: irys_types::DEFAULT_ROCKSDB_FLUSH_THREADS,
            compaction_threads: irys_types::DEFAULT_ROCKSDB_COMPACTION_THREADS,
            rate_limit_bytes_per_sec: 1024 * 1024,
        };
        let rres = RocksResources::new(rl)?;
        for name in ["rate-a", "rate-b"] {
            let s =
                RocksSubmoduleStore::open_with_resources(dir.path().join(name), Arc::clone(&rres))?;
            assert!(s.uses_shared_resources());
            assert_eq!(
                s.prop(rocksdb::properties::BLOCK_CACHE_CAPACITY)?,
                rl.block_cache_bytes
            );
        }
        Ok(())
    }

    #[test]
    fn subspan_presence_delete_chunking_and_crash_reconcile() -> eyre::Result<()> {
        let lim = DELETE_SUBRANGE_OFFSETS;
        let span = (off(0), off(3 * lim - 1));
        let first = (off(0), off(lim - 1));

        // 1. Chunked subspan delete/retain matches one-shot and commits per subspan.
        for retain in [false, true] {
            let (_d1, _, c) = open_tmp("rocks_sub_c")?;
            let (_d2, _, o) = open_tmp("rocks_sub_o")?;
            let (_, nbr) = c.seed_subspans()?;
            o.seed_subspans()?;
            if retain {
                c.put_crcs(&[1, lim + 1])?;
                o.put_crcs(&[1, lim + 1])?;
            }
            let w0 = c.wal_sync_count();
            let (cs, os) = if retain {
                (
                    c.retain_entropy_crc_rows(&[span])?,
                    o.retain_entropy_crc_rows_one(&[span])?,
                )
            } else {
                (
                    c.drop_presence_in_ranges(&[span])?,
                    o.delete_presence_ranges_one(&[span])?,
                )
            };
            assert_eq!((c.wal_sync_count() - w0, cs, cs.data_path_rows), (3, os, 3));
            assert_eq!(c.subspan_proofs()?, vec![nbr]);
            assert_eq!(c.subspan_proofs()?, o.subspan_proofs()?);
            if retain {
                for x in [1, lim + 1] {
                    let (m, om) = (c.meta(x)?.unwrap(), o.meta(x)?.unwrap());
                    assert!(
                        m.proof.is_none()
                            && om.proof.is_none()
                            && m.crc.is_some()
                            && m.crc == om.crc
                    );
                }
            }
            assert_eq!(
                (c.cf_key_count(Cf::Content)?, o.cf_key_count(Cf::Content)?),
                (0, 0)
            );
        }

        // 2. Small disjoint spans share 1 WAL commit; wide disjoint spans split across commits.
        let seed = |s: &RocksSubmoduleStore,
                    spans: &[(PartitionChunkOffset, PartitionChunkOffset)]|
         -> eyre::Result<()> {
            for (i, &(a, b)) in spans.iter().enumerate() {
                s.place(
                    a.0,
                    b.0,
                    H256::repeat_byte((i as u8) + 1),
                    0,
                    1,
                    i as u32,
                    &[a.0],
                )?;
            }
            Ok(())
        };
        let small: Vec<_> = (0..8_u32).map(|i| (off(i * 2), off(i * 2))).collect();
        for retain in [false, true] {
            let (_d, _, s) = open_tmp("rocks_disjoint_s")?;
            seed(&s, &small)?;
            let w0 = s.wal_sync_count();
            if retain {
                s.retain_entropy_crc_rows(&small)?;
            } else {
                s.drop_presence_in_ranges(&small)?;
            }
            assert_eq!(s.wal_sync_count() - w0, 1);
        }
        let wide = [(off(0), off(lim - 1)), (off(lim + 10), off(2 * lim + 9))];
        let (_d, _, s) = open_tmp("rocks_disjoint_w")?;
        seed(&s, &wide)?;
        let w0 = s.wal_sync_count();
        s.drop_presence_in_ranges(&wide)?;
        assert!(s.wal_sync_count() - w0 > 1);

        // 3. Crash after first subspan reconciles cleanly on reopen.
        for retain in [false, true] {
            let (_d, path, s) = open_tmp("rocks_subspan_crash")?;
            let (end, nbr) = s.seed_subspans()?;
            if retain {
                s.put_crcs(&[1])?;
                s.retain_entropy_crc_rows_one(&[first])?;
            } else {
                s.delete_presence_ranges_one(&[first])?;
            }
            drop(s);

            let s = open(&path)?;
            assert_eq!(s.subspan_proofs()?, vec![lim, 2 * lim, nbr]);
            if retain {
                let m = s.meta(1)?.unwrap();
                assert!(m.proof.is_none() && m.crc.is_some());
            } else {
                assert!(s.proof(0)?.is_none());
            }
            assert_eq!(s.cf_key_count(Cf::Content)?, 0);

            let full = (off(0), off(end));
            if retain {
                s.retain_entropy_crc_rows(&[full])?;
                let m = s.meta(1)?.unwrap();
                assert!(m.proof.is_none() && m.crc.is_some());
            } else {
                s.drop_presence_in_ranges(&[full])?;
                assert!(s.proof(lim)?.is_none());
            }
            assert_eq!(s.subspan_proofs()?, vec![nbr]);
            assert_eq!(s.cf_key_count(Cf::Content)?, 0);
        }
        Ok(())
    }

    #[test]
    fn f3_chunk_intervals_authority_and_cf_invariants() -> eyre::Result<()> {
        let create_raw_db = |name: &str,
                             with_ci_cf: bool,
                             set_bit: bool,
                             seed_row: bool|
         -> eyre::Result<(tempfile::TempDir, PathBuf)> {
            let d = temp_dir(name);
            let p = d.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let mut cfs = vec![
                "default",
                "PlacementIntervals",
                "DataRootPlacements",
                "Metadata",
                CHUNK_META_BY_OFFSET_CF,
            ];
            if with_ci_cf {
                cfs.push("ChunkIntervals");
            }
            let fams: Vec<_> = cfs
                .iter()
                .map(|&n| rocksdb::ColumnFamilyDescriptor::new(n, reopen_opts(n)))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &p, fams)?;
            let meta = cf_handle(&db, Cf::Metadata)?;
            db.put_cf(
                meta,
                encode_key(MetadataKey::DBSchemaVersion),
                SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes(),
            )?;
            let flags = encode_feature_flags(&FeatureBits {
                compat: 0,
                ro_compat: 0,
                incompat: if set_bit {
                    ROCKS_V1_INCOMPAT_CHUNK_INTERVALS
                } else {
                    0
                },
            });
            db.put_cf(meta, encode_key(MetadataKey::FeatureFlags), flags)?;
            if seed_row {
                let ci = cf_handle(&db, Cf::ChunkIntervals)?;
                db.put_cf(
                    ci,
                    records::chunk_interval_key(0),
                    records::encode_chunk_interval_value(3, ChunkIntervalType::Entropy),
                )?;
            }
            drop(db);
            write_schema_marker_file(&p, SUBMODULE_SCHEMA_ROCKS_V1)?;
            Ok((d, p))
        };

        // 1. Bit set + CF absent -> refused by both RO and RW.
        {
            let (_d, p) = create_raw_db("f3_bit_set_cf_absent", false, true, false)?;
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["ChunkIntervals", "missing"],
            );
            assert_err(&open(&p).unwrap_err(), &["ChunkIntervals", "missing"]);
        }

        // 2. Bit set + CF present & empty -> allowed by both RO and RW.
        {
            let (_d, p) = create_raw_db("f3_bit_set_cf_empty", true, true, false)?;
            assert_eq!(
                RocksSubmoduleStore::read_only_chunk_labels(&p)?,
                ReadOnlyChunkLabels::Migrated { has_labels: false }
            );
            let s = open(&p)?;
            assert!(s.has_chunk_intervals_authority()?);
            assert!(s.chunk_intervals()?.is_empty());
            assert!(s.audit_index()?.is_empty());
        }

        // 3. Bit clear + CF absent -> allowed by both RO and RW.
        {
            let (_d, p) = create_raw_db("f3_bit_clear_cf_absent", false, false, false)?;
            assert_eq!(
                RocksSubmoduleStore::read_only_chunk_labels(&p)?,
                ReadOnlyChunkLabels::LegacyNotMigrated
            );
            let s = open(&p)?;
            assert!(!s.has_chunk_intervals_authority()?);
            assert!(s.chunk_intervals()?.is_empty());
        }

        // 4. Bit clear + CF populated -> refused by both RO and RW.
        {
            let (_d, p) = create_raw_db("f3_bit_clear_cf_populated", true, false, true)?;
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["ChunkIntervals", "unset"],
            );
            assert_err(&open(&p).unwrap_err(), &["ChunkIntervals", "unset"]);
        }

        // 5. SCHEMA without CURRENT in read_only_chunk_labels -> refused.
        {
            let d = temp_dir("f3_ro_schema_without_current");
            let p = d.path().join("index");
            fs::create_dir_all(&p)?;
            write_schema_marker_file(&p, SUBMODULE_SCHEMA_ROCKS_V1)?;
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["SCHEMA", "CURRENT"],
            );
        }

        Ok(())
    }

    #[test]
    fn f4_missing_schema_row_refuses_live_data_allows_entropy_only() -> eyre::Result<()> {
        let setup = |name: &str,
                     seed: fn(&DB) -> eyre::Result<()>|
         -> eyre::Result<(tempfile::TempDir, PathBuf)> {
            let d = temp_dir(name);
            let p = d.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let cfs = [
                "default",
                "PlacementIntervals",
                "DataRootPlacements",
                "Metadata",
                CHUNK_META_BY_OFFSET_CF,
            ];
            let fams: Vec<_> = cfs
                .iter()
                .map(|&n| rocksdb::ColumnFamilyDescriptor::new(n, reopen_opts(n)))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &p, fams)?;
            seed(&db)?;
            drop(db);
            write_schema_marker_file(&p, SUBMODULE_SCHEMA_ROCKS_V1)?;
            Ok((d, p))
        };

        // Missing DBSchemaVersion + legacy 64-byte placement row -> refused.
        {
            let (_d, p) = setup("f4_missing_schema_placement", |db| {
                let h = cf_handle(db, Cf::Interval)?;
                db.put_cf(h, 0_u32.to_be_bytes(), [0_u8; 64])?;
                Ok(())
            })?;
            assert_err(&open(&p).unwrap_err(), &["DBSchemaVersion", "live data"]);
        }

        // Missing DBSchemaVersion + legacy 16-byte point row -> refused.
        {
            let (_d, p) = setup("f4_missing_schema_point", |db| {
                let h = cf_handle(db, Cf::DataRoots)?;
                db.put_cf(h, [1_u8; 36], [0_u8; 16])?;
                Ok(())
            })?;
            assert_err(&open(&p).unwrap_err(), &["DBSchemaVersion", "live data"]);
        }

        // Missing DBSchemaVersion + proof-bearing offset row -> refused.
        {
            let (_d, p) = setup("f4_missing_schema_proof", |db| {
                let h = cf_handle(db, Cf::OffsetMeta)?;
                let val = records::encode_offset_meta(&OffsetMeta {
                    crc: Some(0x1234),
                    proof: Some(vec![7_u8; 32]),
                })?;
                db.put_cf(h, 0_u32.to_be_bytes(), val)?;
                Ok(())
            })?;
            assert_err(&open(&p).unwrap_err(), &["DBSchemaVersion", "live data"]);
        }

        // Missing DBSchemaVersion + checksum-only entropy offset -> allowed and stamped current.
        {
            let (_d, p) = setup("f4_missing_schema_entropy_only", |db| {
                let h = cf_handle(db, Cf::OffsetMeta)?;
                let val = records::encode_offset_meta(&OffsetMeta {
                    crc: Some(0xdead_beef),
                    proof: None,
                })?;
                db.put_cf(h, 0_u32.to_be_bytes(), val)?;
                Ok(())
            })?;
            let s = open(&p)?;
            assert_eq!(
                s.read_raw_metadata(MetadataKey::DBSchemaVersion)?
                    .as_deref(),
                Some(SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes())
            );
            assert_eq!(s.meta(0)?.and_then(|m| m.crc), Some(0xdead_beef));
            assert!(s.audit_index()?.is_empty());
        }

        Ok(())
    }

    #[test]
    fn f5_legacy_502_with_stale_retired_rows_upgrades_cleanly_without_reset() -> eyre::Result<()> {
        for (label, with_pending, with_content) in [
            ("pending_only", true, false),
            ("content_only", false, true),
            ("both", true, true),
        ] {
            let d = temp_dir(&format!("f5_legacy_502_{label}"));
            let p = d.path().join("index");
            let mut db_opts = Options::default();
            db_opts.create_if_missing(true);
            db_opts.create_missing_column_families(true);
            let legacy_cfs = [
                "default",
                "PlacementIntervals",
                "DataRootPlacements",
                "PendingBodyMigrations",
                "Metadata",
                "ChunkOffsetsByContentHash",
                CHUNK_META_BY_OFFSET_CF,
            ];
            let fams: Vec<_> = legacy_cfs
                .iter()
                .map(|&n| rocksdb::ColumnFamilyDescriptor::new(n, reopen_opts(n)))
                .collect();
            let db = DB::open_cf_descriptors(&db_opts, &p, fams)?;
            // Write the actual legacy 5.0.2 DBSchemaVersion row.
            db.put_cf(
                cf_handle(&db, Cf::Metadata)?,
                encode_key(MetadataKey::DBSchemaVersion),
                SUBMODULE_SCHEMA_ROCKS_V1.as_bytes(),
            )?;
            // Checksum-only entropy offset row (must be preserved).
            db.put_cf(
                cf_handle(&db, Cf::OffsetMeta)?,
                0_u32.to_be_bytes(),
                records::encode_offset_meta(&OffsetMeta {
                    crc: Some(0x1122_3344),
                    proof: None,
                })?,
            )?;
            if with_pending {
                db.put_cf(
                    cf_handle(&db, Cf::Pending)?,
                    0_u32.to_be_bytes(),
                    [0_u8; 56],
                )?;
            }
            if with_content {
                db.put_cf(cf_handle(&db, Cf::Content)?, [9_u8; 36], [])?;
            }
            drop(db);
            write_schema_marker_file(&p, SUBMODULE_SCHEMA_ROCKS_V1)?;

            // Read-only inspection succeeds and does not mutate retired families.
            assert_eq!(
                RocksSubmoduleStore::read_only_chunk_labels(&p)?,
                ReadOnlyChunkLabels::LegacyNotMigrated
            );
            {
                let ro = open_db_read_only(&p)?;
                let snap = ro.snapshot();
                assert_eq!(cf_has_key(&ro, &snap, Cf::Pending)?, with_pending);
                assert_eq!(cf_has_key(&ro, &snap, Cf::Content)?, with_content);
            }

            // Writable open upgrades schema row, clears both retired families, and keeps entropy.
            let store = open(&p)?;
            assert_eq!(
                store
                    .read_raw_metadata(MetadataKey::DBSchemaVersion)?
                    .as_deref(),
                Some(SUBMODULE_SCHEMA_ROCKS_ROW.as_bytes())
            );
            assert_eq!(store.retired_pending_body_migration_count()?, 0);
            assert_eq!(store.cf_key_count(Cf::Content)?, 0);
            assert_eq!(store.meta(0)?.and_then(|m| m.crc), Some(0x1122_3344));
            assert!(store.audit_index()?.is_empty());
        }
        Ok(())
    }

    #[test]
    fn f9_chunk_interval_geometry_rejects_inverted_and_overlapping_rows() -> eyre::Result<()> {
        // Inverted [9, 8]
        {
            let (_d, p, s) = open_tmp("f9_inverted_interval")?;
            s.update(|tx| tx.replace_chunk_intervals(&[]))?;
            s.put_raw(
                Cf::ChunkIntervals,
                &records::chunk_interval_key(9),
                &records::encode_chunk_interval_value(8, ChunkIntervalType::Entropy),
                true,
            )?;
            assert_err(&s.chunk_intervals().unwrap_err(), &["inverted"]);
            assert_err(
                &s.view(|tx| tx.chunk_interval_at(off(9))).unwrap_err(),
                &["inverted"],
            );
            let findings = s.audit_index()?;
            assert!(
                findings.iter().any(|f| f.contains("inverted")),
                "expected inverted finding, got {findings:?}"
            );
            drop(s);
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["inverted"],
            );
        }

        // Overlapping [2, 6] and [5, 9]
        {
            let (_d, p, s) = open_tmp("f9_overlapping_intervals")?;
            s.update(|tx| tx.replace_chunk_intervals(&[ci_row(2, 6, ChunkIntervalType::Entropy)]))?;
            s.put_raw(
                Cf::ChunkIntervals,
                &records::chunk_interval_key(5),
                &records::encode_chunk_interval_value(9, ChunkIntervalType::Data),
                true,
            )?;
            assert_err(&s.chunk_intervals().unwrap_err(), &["overlapping"]);
            let findings = s.audit_index()?;
            assert!(
                findings.iter().any(|f| f.contains("overlapping")),
                "expected overlapping finding, got {findings:?}"
            );
            drop(s);
            assert_err(
                &RocksSubmoduleStore::read_only_chunk_labels(&p).unwrap_err(),
                &["overlapping"],
            );
        }

        Ok(())
    }
}
