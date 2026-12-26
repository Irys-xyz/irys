//! Multi-SM shared-drive benchmark for real `StorageModule` + colocated RocksDB.
//!
//! Compares `--mode per-sm` (N independent `spawn_disk_lane()` threads) against
//! `--mode hdd-shared` (1 shared `spawn_hdd_device_lane()` thread) on real
//! `chunks.dat` files and real colocated RocksDB indexes on a single physical
//! drive.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use eyre::Result;
use irys_domain::{ChunkType, StorageModule, StorageModuleInfo};
use irys_types::partition::{EntropyIdentity, PartitionAssignment};
use irys_types::{
    Config, ConsensusConfig, ConsensusOptions, DataLedger, DatabaseConfig, H256, MediaClass,
    NodeConfig, PartitionChunkOffset, StorageSyncConfig, partition_chunk_offset_ii,
};
use nodit::interval::ii;
use rand::Rng as _;

const CHUNK_SIZE: u64 = 256 * 1024;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Mode {
    /// Legacy: one independent `disk-lane` thread per StorageModule.
    PerSm,
    /// Post-Fission: one shared `hdd-lane` thread per physical HDD.
    HddShared,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Workload {
    /// 5 SMs continuously packing entropy via `write_entropy_chunk`.
    Packing,
    /// 5 SMs packing entropy + 5 SMs issuing 20 MiB `O_DIRECT` recalls on a fixed tick.
    Mixed,
    /// 4 capacity SMs packing entropy + 1 data-ledger SM writing Data chunks.
    DataBurst,
}

#[derive(Parser, Debug)]
#[command(name = "irys-multi-sm-bench")]
struct Args {
    /// Scratch directory on the target drive (will create `sm-0..N-1` inside).
    #[arg(long)]
    dir: PathBuf,
    /// Number of StorageModules sharing the drive.
    #[arg(long, default_value_t = 5)]
    modules: usize,
    /// Chunks per StorageModule (default 16384 = 4 GiB each).
    #[arg(long, default_value_t = 16_384)]
    chunks_per_sm: u32,
    /// Chunks per recall range (80 = 20 MiB Fission recall).
    #[arg(long, default_value_t = 80)]
    recall_chunks: u64,
    /// Lane mode: `per-sm` (baseline) vs `hdd-shared` (new).
    #[arg(long, value_enum)]
    mode: Mode,
    /// Workload to run.
    #[arg(long, value_enum, default_value = "packing")]
    workload: Workload,
    /// Duration of the timed measurement window in seconds.
    #[arg(long, default_value_t = 30)]
    duration_secs: u64,
    /// Recall tick interval in milliseconds (for `--workload mixed`).
    #[arg(long, default_value_t = 1000)]
    recall_interval_ms: u64,
    /// `storage.recall_io_priority` setting.
    #[arg(long, default_value_t = false)]
    recall_io_priority: bool,
    /// `storage.num_writes_before_sync` setting.
    #[arg(long, default_value_t = 200)]
    num_writes_before_sync: u64,
    /// Pre-populate N chunks per SM before `--workload mixed` so recalls hit written extents.
    #[arg(long, default_value_t = 2048)]
    prepop_chunks: u32,
}

fn open_modules(args: &Args) -> Result<Vec<Arc<StorageModule>>> {
    std::fs::create_dir_all(&args.dir)?;
    let media_override = match args.mode {
        Mode::PerSm => Some(MediaClass::Nvme),
        Mode::HddShared => Some(MediaClass::Hdd),
    };

    let mut modules = Vec::with_capacity(args.modules);
    for id in 0..args.modules {
        let sub_name = format!("sm-{id}");
        let sub_dir = args.dir.join(&sub_name);
        std::fs::create_dir_all(&sub_dir)?;

        let mut node = NodeConfig::testing();
        node.base_directory = args.dir.clone();
        node.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: CHUNK_SIZE,
            num_chunks_in_partition: u64::from(args.chunks_per_sm),
            num_chunks_in_recall_range: args.recall_chunks,
            entropy_packing_iterations: 10,
            ..ConsensusConfig::testing()
        });
        node.storage = StorageSyncConfig {
            num_writes_before_sync: args.num_writes_before_sync,
            recall_direct_io: true,
            recall_io_priority: args.recall_io_priority,
            media_class_override: media_override,
            ..StorageSyncConfig::default()
        };
        node.database = DatabaseConfig::default();
        let config = Config::new_with_random_peer_id(node);

        let ledger_id = if id == 0 {
            Some(u32::from(DataLedger::Publish))
        } else {
            None
        };
        let mut hash_bytes = [0xA0_u8; 32];
        hash_bytes[0] = id as u8;
        let info = StorageModuleInfo {
            id,
            partition_assignment: Some(PartitionAssignment {
                partition_hash: H256::from(hash_bytes),
                miner_address: config.node_config.miner_address(),
                ledger_id,
                slot_index: ledger_id.map(|_| 0),
                packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
            }),
            submodules: vec![(
                partition_chunk_offset_ii!(0, args.chunks_per_sm - 1),
                PathBuf::from(&sub_name),
            )],
        };
        let sm = Arc::new(StorageModule::new(&info, &config)?);
        modules.push(sm);
    }
    Ok(modules)
}

fn entropy_identity(sm: &StorageModule) -> EntropyIdentity {
    let pa = sm.partition_assignment().expect("assigned");
    EntropyIdentity {
        partition_hash: pa.partition_hash,
        miner_address: pa.miner_address,
        packing: pa.packing,
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    eyre::ensure!(args.modules > 0, "--modules must be >= 1");
    eyre::ensure!(args.chunks_per_sm > 0, "--chunks-per-sm must be >= 1");
    if matches!(args.workload, Workload::Mixed) {
        eyre::ensure!(
            args.prepop_chunks <= args.chunks_per_sm,
            "--prepop-chunks ({}) must be <= --chunks-per-sm ({})",
            args.prepop_chunks,
            args.chunks_per_sm
        );
        eyre::ensure!(args.recall_chunks > 0, "--recall-chunks must be >= 1");
        eyre::ensure!(
            args.prepop_chunks as u64 >= args.recall_chunks,
            "--prepop-chunks ({}) must be >= --recall-chunks ({}) for mixed workload",
            args.prepop_chunks,
            args.recall_chunks
        );
    }
    let modules = open_modules(&args)?;

    // Start lanes according to `--mode`.
    let mut single_handles = Vec::new();
    let mut hdd_handle = None;
    match args.mode {
        Mode::PerSm => {
            for sm in &modules {
                if let Some(h) = sm.spawn_disk_lane()? {
                    single_handles.push((Arc::clone(sm), h));
                }
            }
        }
        Mode::HddShared => {
            let dev_id = modules[0].io_device_id();
            hdd_handle = StorageModule::spawn_hdd_device_lane(dev_id, modules.clone())?;
        }
    }

    // For `mixed`, prepopulate a written region on each SM so `O_DIRECT` recalls
    // read real written extents rather than unwritten `fallocate` zeros.
    let mut start_offset = 0_u32;
    if matches!(args.workload, Workload::Mixed) && args.prepop_chunks > 0 {
        let prepop_start = Instant::now();
        let pad = vec![0x5A_u8; CHUNK_SIZE as usize];
        for sm in &modules {
            let ident = entropy_identity(sm);
            for off in 0..args.prepop_chunks {
                while !sm.has_pending_room() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                match sm.write_entropy_chunk(PartitionChunkOffset(off), pad.clone(), ident) {
                    irys_domain::EntropyWrite::Queued => {}
                    irys_domain::EntropyWrite::Rejected(reason) => {
                        eyre::bail!(
                            "prepop entropy rejected at offset {off}: {reason:?} (use a fresh --dir)"
                        );
                    }
                }
            }
            sm.force_sync_pending_chunks()?;
        }
        start_offset = args.prepop_chunks;
        eprintln!(
            "prepopulated {} chunks/SM ({:.1} MiB total) in {:.2}s",
            args.prepop_chunks,
            (args.prepop_chunks as f64 * modules.len() as f64 * CHUNK_SIZE as f64)
                / (1024.0 * 1024.0),
            prepop_start.elapsed().as_secs_f64()
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let entropy_written = Arc::new(AtomicU64::new(0));
    let entropy_rejected = Arc::new(AtomicU64::new(0));
    let data_written = Arc::new(AtomicU64::new(0));
    let recall_latencies_us = Arc::new(std::sync::Mutex::new(Vec::<u64>::new()));
    let recall_ticks = Arc::new(AtomicU64::new(0));
    let recall_missed = Arc::new(AtomicU64::new(0));
    let recall_errors = Arc::new(AtomicU64::new(0));

    let started = Instant::now();
    let deadline = started + Duration::from_secs(args.duration_secs);

    std::thread::scope(|scope| {
        // Writer threads (1 per SM).
        for (idx, sm) in modules.iter().enumerate() {
            let stop = Arc::clone(&stop);
            let entropy_written = Arc::clone(&entropy_written);
            let entropy_rejected = Arc::clone(&entropy_rejected);
            let data_written = Arc::clone(&data_written);
            let max_off = args.chunks_per_sm;
            let workload = args.workload;
            scope.spawn(move || {
                let ident = entropy_identity(sm);
                let mut buf = vec![0xA5_u8.wrapping_add(idx as u8); CHUNK_SIZE as usize];
                let mut off = start_offset;
                while !stop.load(Ordering::Relaxed) && off < max_off {
                    while !sm.has_pending_room() && !stop.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    buf[0] = (off & 0xFF) as u8;
                    if matches!(workload, Workload::DataBurst) && idx == 0 {
                        sm.write_chunk(PartitionChunkOffset(off), buf.clone(), ChunkType::Data);
                        data_written.fetch_add(1, Ordering::Relaxed);
                    } else {
                        match sm.write_entropy_chunk(PartitionChunkOffset(off), buf.clone(), ident)
                        {
                            irys_domain::EntropyWrite::Queued => {
                                entropy_written.fetch_add(1, Ordering::Relaxed);
                            }
                            irys_domain::EntropyWrite::Rejected(_) => {
                                entropy_rejected.fetch_add(1, Ordering::Relaxed);
                            }
                        }
                    }
                    off += 1;
                }
            });
        }

        // Recall driver (for `--workload mixed`): fires all N SMs concurrently
        // on every scheduled tick, matching `PartitionMiningService` broadcast.
        if matches!(args.workload, Workload::Mixed)
            && args.prepop_chunks as u64 >= args.recall_chunks
        {
            let stop = Arc::clone(&stop);
            let lats = Arc::clone(&recall_latencies_us);
            let ticks = Arc::clone(&recall_ticks);
            let missed = Arc::clone(&recall_missed);
            let recall_errors = Arc::clone(&recall_errors);
            let recall_modules = modules.clone();
            let interval = Duration::from_millis(args.recall_interval_ms.max(1));
            let prepop = args.prepop_chunks;
            let rchunks = args.recall_chunks as u32;
            scope.spawn(move || {
                let mut rng = rand::thread_rng();
                let mut tick_idx = 1_u32;
                while !stop.load(Ordering::Relaxed) {
                    let target = started + interval * tick_idx;
                    tick_idx += 1;
                    let now = Instant::now();
                    if now < target {
                        std::thread::sleep(target - now);
                    } else if now.duration_since(target) > interval {
                        missed.fetch_add(1, Ordering::Relaxed);
                    }
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    let tick_start = Instant::now();
                    let offsets: Vec<u32> = (0..recall_modules.len())
                        .map(|_| rng.gen_range(0..=(prepop - rchunks)))
                        .collect();
                    std::thread::scope(|rs| {
                        for (sm, off) in recall_modules.iter().zip(offsets) {
                            let recall_errors = Arc::clone(&recall_errors);
                            rs.spawn(move || {
                                let range = partition_chunk_offset_ii!(off, off + rchunks - 1);
                                match sm.read_recall_chunks(range) {
                                    Ok(batch) if batch.chunks.len() == rchunks as usize => {}
                                    Ok(_) | Err(_) => {
                                        recall_errors.fetch_add(1, Ordering::Relaxed);
                                    }
                                }
                            });
                        }
                    });
                    let elapsed_us = tick_start.elapsed().as_micros() as u64;
                    lats.lock().unwrap().push(elapsed_us);
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            });
        }

        let now = Instant::now();
        if now < deadline {
            std::thread::sleep(deadline - now);
        }
        stop.store(true, Ordering::Relaxed);
    });

    let rejected = entropy_rejected.load(Ordering::Relaxed);
    let r_errs = recall_errors.load(Ordering::Relaxed);
    eyre::ensure!(
        rejected == 0,
        "{rejected} entropy writes were rejected (reuse a fresh --dir)"
    );
    eyre::ensure!(
        r_errs == 0,
        "{r_errs} recall reads failed or returned short"
    );

    // Force-sync all SMs so every counted chunk is 100% durable on disk + RocksDB.
    for sm in &modules {
        sm.force_sync_pending_chunks()?;
    }
    let total_elapsed = started.elapsed().as_secs_f64();

    // Stop lanes cleanly.
    for (sm, h) in single_handles {
        sm.stop_disk_lane();
        let _ = h.join();
    }
    if let Some((dev, h)) = hdd_handle {
        dev.request_stop();
        for sm in &modules {
            sm.stop_disk_lane();
        }
        let _ = h.join();
    }

    let ent_chunks = entropy_written.load(Ordering::Relaxed);
    let dat_chunks = data_written.load(Ordering::Relaxed);
    let total_mib = ((ent_chunks + dat_chunks) as f64 * CHUNK_SIZE as f64) / (1024.0 * 1024.0);
    let data_mib = (dat_chunks as f64 * CHUNK_SIZE as f64) / (1024.0 * 1024.0);
    let write_mibs = total_mib / total_elapsed;
    let data_mibs = data_mib / total_elapsed;

    let mut lats = recall_latencies_us.lock().unwrap().clone();
    lats.sort_unstable();
    let pct = |p: f64| -> f64 {
        if lats.is_empty() {
            return 0.0;
        }
        let idx = ((lats.len() as f64 - 1.0) * p).round() as usize;
        lats[idx] as f64 / 1000.0
    };

    println!(
        "RESULT mode={:?} workload={:?} elapsed={:.2}s total_mib={:.1} durable_write_mibs={:.2} data_mib={:.1} data_mibs={:.2} recall_ticks={} missed={} recall_p50_ms={:.1} recall_p95_ms={:.1} recall_p99_ms={:.1} recall_max_ms={:.1}",
        args.mode,
        args.workload,
        total_elapsed,
        total_mib,
        write_mibs,
        data_mib,
        data_mibs,
        recall_ticks.load(Ordering::Relaxed),
        recall_missed.load(Ordering::Relaxed),
        pct(0.50),
        pct(0.95),
        pct(0.99),
        pct(1.00),
    );
    Ok(())
}
